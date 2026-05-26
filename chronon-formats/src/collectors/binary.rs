//! Binary collector for Chronon's binary sample format (`.chronon` or `.bin`).
//!
//! `--hide-importlib` and runtime filtering are applied at write time. The
//! binary frame record does not carry `should_ignore`, so the runtime filter
//! can't be reapplied on replay — applying it here keeps capture and replay
//! in agreement.

use std::fs::File;
use std::io::BufWriter;

use super::binary_format::{ProfileFramePosition, ProfileWriter, StatusFlags, WriteOptions};
use super::stacks::FrameFilters;
use super::utils::write_unknown_pc_name;
use chronon_unwind::types::{FrameList, FrameRef};

use super::Collector;

/// Binary collector that writes stack samples to the binary format.
pub struct BinaryCollector {
    writer: ProfileWriter<BufWriter<File>>,
    frame_indices: Vec<u32>,
    unknown_pc_scratch: String,
    sample_count: u64,
    filters: FrameFilters,
}

impl BinaryCollector {
    /// Create a new binary collector.
    ///
    /// # Errors
    /// Returns an I/O error if the output file cannot be created.
    pub fn new(
        output: &str,
        python_version: (u8, u8, u8),
        start_timestamp_us: u64,
        sample_interval_us: u64,
        compression: bool,
    ) -> std::io::Result<Self> {
        #[cfg(feature = "compression")]
        let write_options = if compression {
            WriteOptions::zstd()
        } else {
            WriteOptions::no_compression()
        };

        #[cfg(not(feature = "compression"))]
        let write_options = {
            if compression {
                return Err(std::io::Error::other(
                    "binary compression requested, but compression feature is not enabled",
                ));
            }
            WriteOptions::no_compression()
        };

        let mut writer = ProfileWriter::create(output, write_options)
            .map_err(|e| std::io::Error::other(e.to_string()))?;

        writer.set_python_version(python_version.0, python_version.1, python_version.2);
        writer.set_start_timestamp(start_timestamp_us);
        writer.set_sample_interval(sample_interval_us);

        Ok(Self {
            writer,
            frame_indices: Vec::with_capacity(128),
            unknown_pc_scratch: String::with_capacity(32),
            sample_count: 0,
            filters: FrameFilters::default(),
        })
    }

    /// Drop native frames marked as Python runtime internals.
    #[must_use]
    pub fn with_filter_python_runtime(mut self, filter: bool) -> Self {
        self.filters.python_runtime = filter;
        self
    }

    /// Drop importlib bootstrap frames from collected stacks.
    #[must_use]
    pub fn with_hide_importlib(mut self, hide: bool) -> Self {
        self.filters.importlib = hide;
        self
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
    ) -> bool {
        self.frame_indices.clear();

        for frame_ref in frame_list.iter_all_flamegraph_order() {
            if self.filters.skip_frame(&frame_ref) {
                continue;
            }
            let frame_idx = match frame_ref {
                FrameRef::Python(pf) => self.writer.intern_frame_with_opcode(
                    pf.file_name.as_ref(),
                    pf.func_name.as_ref(),
                    pf.location.lineno,
                    pf.opcode,
                ),
                FrameRef::Native(nf) => {
                    if let Some(ref sym) = nf.symbol {
                        self.writer.intern_native_frame_with_position(
                            sym.file.as_deref().unwrap_or(sym.module.as_ref()),
                            sym.name.as_ref(),
                            ProfileFramePosition {
                                column: sym.column.map_or(-1, |c| c as i32),
                                ..ProfileFramePosition::line_only(
                                    // Native line numbers (u32 from DWARF/MachO) won't exceed i32::MAX.
                                    sym.line.map_or(-1, |l| l as i32),
                                )
                            },
                        )
                    } else {
                        self.unknown_pc_scratch.clear();
                        let _ = write_unknown_pc_name(&mut self.unknown_pc_scratch, nf.pc);
                        self.writer.intern_native_frame_with_position(
                            "<unknown>",
                            &self.unknown_pc_scratch,
                            ProfileFramePosition::line_only(-1),
                        )
                    }
                }
            };
            self.frame_indices.push(frame_idx);
        }

        if self.frame_indices.is_empty() {
            return false;
        }

        self.writer.write_sample_raw(
            thread_id,
            process_id as u32,
            timestamp_us,
            status,
            &self.frame_indices,
        );
        true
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
        if self.write_frame_list(
            process_id,
            thread_id,
            timestamp_us,
            frame_list,
            status.into(),
        ) {
            self.sample_count += 1;
        }
        Ok(())
    }

    fn snapshot(&mut self, output: &str) -> std::io::Result<()> {
        self.writer
            .snapshot(output)
            .map_err(|e| std::io::Error::other(e.to_string()))
    }

    fn finish(self: Box<Self>, _output: &str) -> std::io::Result<()> {
        self.writer
            .finish()
            .map_err(|e| std::io::Error::other(e.to_string()))
    }

    fn sample_count(&self) -> u64 {
        self.sample_count
    }
}
