//! Binary collector for Chronon's binary sample format (`.chronon` or `.bin`).
//!
//! `--hide-importlib` and runtime filtering are applied at write time. The
//! binary frame record does not carry `is_python_runtime`, so the runtime filter
//! can't be reapplied on replay — applying it here keeps capture and replay
//! in agreement.

use std::fs::File;
use std::io::BufWriter;
use std::path::Path;

use chronon_unwind::{FrameList, FrameRef};

use super::binary_format::{
    Error as BinaryError, ProfileFramePosition, ProfileProcessId, ProfileWriter,
    Result as BinaryResult, StatusFlags, WriteOptions,
};
use super::capture::CaptureMetadata;
use super::stacks::{FrameFilters, ImportlibFrameCache};
use super::utils::{unknown_pc_name, TemporaryFileGuard};

use super::{Collector, SampleInterval};

/// Binary collector that writes stack samples to the binary format.
///
/// Samples stream to a temporary sidecar for the whole run; `finish` finalizes
/// that sidecar and renames it onto the destination, so a failed or dropped run
/// never leaves a file with an unpatched placeholder header at the destination
/// name.
pub struct BinaryCollector {
    writer: ProfileWriter<BufWriter<File>>,
    frame_indices: Vec<u32>,
    sample_count: u64,
    filters: FrameFilters,
    positions: bool,
    importlib_cache: ImportlibFrameCache,
    guard: TemporaryFileGuard,
}

impl BinaryCollector {
    /// Create a new binary collector.
    ///
    /// # Errors
    /// Returns an I/O error if the output file cannot be created.
    pub fn new(
        output: impl AsRef<Path>,
        python_version: (u8, u8, u8),
        start_timestamp_us: u64,
        sample_interval_us: SampleInterval,
        compression: bool,
    ) -> std::io::Result<Self> {
        let write_options = if compression {
            WriteOptions::zstd()
        } else {
            WriteOptions::no_compression()
        };

        let (guard, file) = TemporaryFileGuard::create_file(output.as_ref(), "chronon.tmp")?;
        let mut writer = ProfileWriter::from_file(file, write_options)?;

        writer.set_python_version(python_version.0, python_version.1, python_version.2);
        writer.set_start_timestamp(start_timestamp_us);
        writer.set_sample_interval(sample_interval_us);

        Ok(Self {
            writer,
            frame_indices: Vec::with_capacity(128),
            sample_count: 0,
            filters: FrameFilters::default(),
            positions: false,
            importlib_cache: ImportlibFrameCache::default(),
            guard,
        })
    }

    super::frame_filter_builders!();

    /// Preserve complete Python source ranges in the frame table.
    #[must_use]
    pub fn with_positions(mut self, positions: bool) -> Self {
        self.positions = positions;
        self
    }

    /// Write a snapshot to a filesystem path while keeping the collector open.
    ///
    /// The snapshot is finalized in a sidecar and renamed into place, so a
    /// failed snapshot never leaves a partial file at `output`.
    pub fn snapshot_path(&mut self, output: &Path) -> std::io::Result<()> {
        let (snap_guard, file) = TemporaryFileGuard::create_file(output, "chronon.snap.tmp")?;
        self.writer.snapshot_to_file(file)?;
        snap_guard.persist()
    }

    /// Record one sample, dropping empty or fully filtered stacks.
    pub fn record_sample(
        &mut self,
        process_id: i32,
        thread_id: u64,
        timestamp_us: u64,
        frame_list: &FrameList,
        status: chronon_unwind::python::stack::ThreadStatus,
    ) -> BinaryResult<()> {
        if self.write_frame_list(
            process_id,
            thread_id,
            timestamp_us,
            frame_list,
            status.into(),
        )? {
            self.sample_count = self
                .sample_count
                .checked_add(1)
                .ok_or(BinaryError::IntegerOverflow("collector sample count"))?;
        }
        Ok(())
    }

    /// Returns true if a sample was actually written; empty (or fully filtered)
    /// stacks are dropped to keep the spool free of zero-frame entries.
    fn write_frame_list(
        &mut self,
        process_id: i32,
        thread_id: u64,
        timestamp_us: u64,
        frame_list: &FrameList,
        status: StatusFlags,
    ) -> BinaryResult<bool> {
        self.frame_indices.clear();

        for frame_ref in frame_list.iter_all_flamegraph_order() {
            if self.importlib_cache.skip_frame(self.filters, &frame_ref) {
                continue;
            }
            let frame_idx = match frame_ref {
                FrameRef::Python(pf) => {
                    if self.positions {
                        self.writer.intern_frame_with_position(
                            pf.file_name.as_ref(),
                            pf.func_name.as_ref(),
                            ProfileFramePosition {
                                lineno: pf.location.lineno,
                                end_lineno: pf.location.end_lineno,
                                column: pf.location.column,
                                end_column: pf.location.end_column,
                                opcode: pf.opcode,
                            },
                        )?
                    } else {
                        self.writer.intern_frame_with_opcode(
                            pf.file_name.as_ref(),
                            pf.func_name.as_ref(),
                            pf.location.lineno,
                            pf.opcode,
                        )?
                    }
                }
                FrameRef::Native(nf) => {
                    if let Some(ref sym) = nf.symbol {
                        self.writer.intern_native_frame_with_position(
                            sym.file.as_deref().unwrap_or(sym.module.as_ref()),
                            sym.name.as_ref(),
                            ProfileFramePosition {
                                column: sym
                                    .column
                                    .map(i32::try_from)
                                    .transpose()
                                    .map_err(|_| BinaryError::IntegerOverflow("frame column"))?
                                    .unwrap_or(-1),
                                ..ProfileFramePosition::line_only(
                                    sym.line
                                        .map(i32::try_from)
                                        .transpose()
                                        .map_err(|_| BinaryError::IntegerOverflow("frame line"))?
                                        .unwrap_or(-1),
                                )
                            },
                        )?
                    } else {
                        let unknown_pc = unknown_pc_name(nf.pc);
                        self.writer.intern_native_frame_with_position(
                            "<unknown>",
                            &unknown_pc,
                            ProfileFramePosition::line_only(-1),
                        )?
                    }
                }
            };
            self.frame_indices.push(frame_idx);
        }

        if self.frame_indices.is_empty() {
            return Ok(false);
        }

        let thread_id = chronon_unwind::NativeThreadId::try_from(thread_id)
            .map_err(|_| BinaryError::InvalidThreadId { value: thread_id })?;
        let process_id = ProfileProcessId::try_from(process_id)?;
        self.writer.write_sample_raw(
            thread_id,
            process_id,
            timestamp_us,
            status,
            &self.frame_indices,
        )?;
        Ok(true)
    }
}

impl Collector for BinaryCollector {
    fn collect(
        &mut self,
        process_id: i32,
        thread_id: u64,
        timestamp_us: u64,
        frame_list: &FrameList,
        status: chronon_unwind::python::stack::ThreadStatus,
    ) -> std::io::Result<()> {
        self.record_sample(process_id, thread_id, timestamp_us, frame_list, status)?;
        Ok(())
    }

    fn snapshot(&mut self, output: &str) -> std::io::Result<()> {
        self.snapshot_path(Path::new(output))
    }

    fn set_capture_metadata(&mut self, metadata: &CaptureMetadata) {
        self.writer.set_capture_metadata(metadata.clone());
    }

    fn finish(self: Box<Self>, _output: &str) -> std::io::Result<()> {
        let Self { writer, guard, .. } = *self;
        writer.finish()?;
        guard.persist()
    }

    fn sample_count(&self) -> u64 {
        self.sample_count
    }
}
