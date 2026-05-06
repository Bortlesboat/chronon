//! Binary collector for Chronon's binary sample format (`.chronon` or `.bin`).

use std::fs::File;
use std::io::BufWriter;

use super::binary_format::{ProfileFramePosition, ProfileWriter, StatusFlags, WriteOptions};
use super::utils::write_unknown_pc_name;
use chronon_unwind::types::{FrameList, FrameRef};

use super::Collector;

/// Binary collector that writes stack samples to the binary format.
pub struct BinaryCollector {
    writer: ProfileWriter<BufWriter<File>>,
    frame_indices: Vec<u32>,
    unknown_pc_scratch: String,
    sample_count: u64,
    filter_python_runtime: bool,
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
            filter_python_runtime: false,
        })
    }

    /// Set whether to filter Python runtime frames.
    #[must_use]
    pub fn with_filter_python_runtime(mut self, filter: bool) -> Self {
        self.filter_python_runtime = filter;
        self
    }

    fn write_frame_list(
        &mut self,
        process_id: i32,
        thread_id: u64,
        timestamp_us: u64,
        frame_list: &FrameList,
        status: StatusFlags,
    ) {
        self.frame_indices.clear();

        for frame_ref in frame_list.iter_all_flamegraph_order() {
            if self.filter_python_runtime {
                if let FrameRef::Native(nf) = frame_ref {
                    if matches!(nf.symbol.as_ref(), Some(sym) if sym.should_ignore) {
                        continue;
                    }
                }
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

        self.writer.write_sample_raw(
            thread_id,
            process_id as u32,
            timestamp_us,
            status,
            &self.frame_indices,
        );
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
        self.write_frame_list(
            process_id,
            thread_id,
            timestamp_us,
            frame_list,
            status.into(),
        );
        self.sample_count += 1;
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
