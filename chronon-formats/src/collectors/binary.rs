//! Binary collector - streams samples to binary profile format.

use std::fs::File;
use std::io::BufWriter;

use super::binary_format::{ProfileWriter, StatusFlags, WriteOptions};
use chronon_unwind::types::{FrameList, FrameRef};

use super::Collector;

/// Binary collector - writes samples directly to binary format file.
pub struct BinaryCollector {
    writer: ProfileWriter<BufWriter<File>>,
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
}

impl Collector for BinaryCollector {
    fn collect(
        &mut self,
        thread_id: u64,
        timestamp_us: u64,
        frame_list: &FrameList,
        status: chronon_unwind::python::stack::ThreadStatus,
    ) -> std::io::Result<()> {
        write_frame_list(
            &mut self.writer,
            thread_id,
            timestamp_us,
            frame_list,
            status.into(),
            self.filter_python_runtime,
        );
        self.sample_count += 1;
        Ok(())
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

fn write_frame_list<W: std::io::Write + std::io::Seek>(
    writer: &mut ProfileWriter<W>,
    thread_id: u64,
    timestamp_us: u64,
    frame_list: &FrameList,
    status: StatusFlags,
    filter_python_runtime: bool,
) {
    // We need owned strings for some cases (unsymbolized native frames),
    // so collect them all at once
    enum FrameData<'a> {
        Borrowed(&'a str, &'a str, i32),
        Owned(String, String, i32),
    }

    let frame_refs: Vec<FrameData> = frame_list
        .iter_all_flamegraph_order()
        .filter(|frame_ref| {
            if filter_python_runtime {
                if let FrameRef::Native(nf) = frame_ref {
                    return !matches!(nf.symbol.as_ref(), Some(sym) if sym.should_ignore);
                }
            }
            true
        })
        .map(|frame_ref| match frame_ref {
            FrameRef::Python(pf) => FrameData::Borrowed(
                pf.file_name.as_ref(),
                pf.func_name.as_ref(),
                pf.location.lineno,
            ),
            FrameRef::Native(nf) => {
                if let Some(ref sym) = nf.symbol {
                    FrameData::Borrowed(
                        sym.module.as_ref(),
                        sym.name.as_ref(),
                        // Native line numbers (u32 from DWARF/MachO) won't exceed i32::MAX
                        sym.line.map_or(-1, |l| l as i32),
                    )
                } else {
                    FrameData::Owned("<unknown>".to_string(), format!("<0x{:x}>", nf.pc), -1)
                }
            }
        })
        .collect();

    let tuples: Vec<(&str, &str, i32)> = frame_refs
        .iter()
        .map(|fr| match fr {
            FrameData::Borrowed(file, func, line) => (*file, *func, *line),
            FrameData::Owned(ref file, ref func, line) => (file.as_str(), func.as_str(), *line),
        })
        .collect();

    writer.write_sample(thread_id, 0, timestamp_us, status, &tuples);
}
