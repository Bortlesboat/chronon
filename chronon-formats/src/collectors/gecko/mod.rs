//! Gecko collector - produces Firefox Profiler compatible JSON.

mod state;
mod strings;
mod thread;
mod write;

use std::fs::File;
use std::io::{self, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

use rustc_hash::FxHashMap;

/// Per-thread buffers: maps tid -> (stack JSON buf, time JSON buf).
type ThreadSampleBufs = FxHashMap<u64, (Vec<u8>, Vec<u8>)>;

use chronon_unwind::native::NativeFrame;
use chronon_unwind::python::stack::ThreadStatus;
use chronon_unwind::types::{FrameInfo, FrameList, FrameRef};

use super::utils::{
    escape_json_string, read_and_validate_magic, read_f64, read_i32, read_u64_opt,
    remove_file_quiet, sidecar_path,
};
use super::{Collector, OpcodeLabels};

pub use state::{PendingMarker, StateTracker};
pub use strings::StringTable;
pub use thread::{MarkerData, ThreadData};
use write::{
    write_bool_array, write_f64_array, write_null_array, write_option_i32_array,
    write_option_u32_array, write_repeated_i32, write_repeated_u32, write_u32_array,
};

const GECKO_FORMAT_VERSION: u32 = 32;
const GECKO_PREPROCESSED_VERSION: u32 = 57;
const GECKO_SPOOL_MAGIC: &[u8] = b"CHGSPOOL1";
const SPOOL_BUF_CAPACITY: usize = 256 * 1024;

/// A single sample record as stored in the gecko spool file.
struct SpoolRecord {
    tid: u64,
    time_ms: f64,
    stack_idx: Option<u32>,
}

const CATEGORY_PYTHON: u32 = 1;
const CATEGORY_NATIVE: u32 = 2;
const CATEGORY_GC: u32 = 3;
const CATEGORY_GIL: u32 = 4;
const CATEGORY_CPU: u32 = 5;
const CATEGORY_CODE_TYPE: u32 = 6;
const CATEGORY_EXCEPTION: u32 = 8;
const DEFAULT_SUBCATEGORY: u32 = 0;
const RESOURCE_TYPE_LIBRARY: u32 = 1;

const CATEGORIES: &[(&str, &str)] = &[
    ("Other", "grey"),
    ("Python", "yellow"),
    ("Native", "blue"),
    ("GC", "orange"),
    ("GIL", "green"),
    ("CPU", "purple"),
    ("Code Type", "red"),
    ("Opcodes", "magenta"),
    ("Exception", "lightblue"),
];

fn platform_info() -> (&'static str, &'static str) {
    #[cfg(target_arch = "x86_64")]
    let arch = "x86_64";
    #[cfg(target_arch = "aarch64")]
    let arch = "aarch64";
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    let arch = "unknown";

    #[cfg(target_os = "linux")]
    let platform = "Linux";
    #[cfg(target_os = "macos")]
    let platform = "Darwin";
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let platform = "Unknown";

    (arch, platform)
}

fn write_categories(writer: &mut impl Write) -> std::io::Result<()> {
    write!(writer, r#""categories":["#)?;
    for (i, (name, color)) in CATEGORIES.iter().enumerate() {
        if i > 0 {
            write!(writer, ",")?;
        }
        write!(
            writer,
            r#"{{"name":"{name}","color":"{color}","subcategories":["Other"]}}"#
        )?;
    }
    write!(writer, r"],")?;
    Ok(())
}

#[derive(Clone, Debug, Default)]
pub struct GeckoOptions {
    pub skip_idle: bool,
}

pub struct GeckoCollector {
    output_path: PathBuf,
    spool_writer: BufWriter<File>,

    strings: StringTable,

    threads: FxHashMap<u64, ThreadData>,
    state_tracker: StateTracker,
    frame_data_buf: Vec<FrameData>,
    marker_buf: Vec<PendingMarker>,

    start_time_ms: f64,
    sample_interval_ms: f64,
    last_sample_time_ms: f64,
    sample_count: u64,
    pid: i32,
    options: GeckoOptions,
    filter_python_runtime: bool,
    opcode_labels: Option<Box<OpcodeLabels>>,
}

impl GeckoCollector {
    pub fn new(
        output: impl Into<PathBuf>,
        pid: i32,
        start_timestamp_us: u64,
        sample_interval_us: u64,
    ) -> io::Result<Self> {
        Self::with_options(
            output,
            pid,
            start_timestamp_us,
            sample_interval_us,
            GeckoOptions::default(),
        )
    }

    /// # Errors
    /// Returns an I/O error if the spool output file cannot be created.
    pub fn with_options(
        output: impl Into<PathBuf>,
        pid: i32,
        start_timestamp_us: u64,
        sample_interval_us: u64,
        options: GeckoOptions,
    ) -> io::Result<Self> {
        let output_path = output.into();
        let file = File::create(&output_path)?;
        let mut spool_writer = BufWriter::with_capacity(SPOOL_BUF_CAPACITY, file);
        spool_writer.write_all(GECKO_SPOOL_MAGIC)?;

        Ok(Self {
            output_path,
            spool_writer,
            strings: StringTable::new(),
            threads: FxHashMap::default(),
            state_tracker: StateTracker::default(),
            frame_data_buf: Vec::with_capacity(32),
            marker_buf: Vec::new(),
            // Microsecond timestamps converted to millisecond f64 for Gecko format
            start_time_ms: start_timestamp_us as f64 / 1000.0,
            sample_interval_ms: sample_interval_us as f64 / 1000.0,
            last_sample_time_ms: 0.0,
            sample_count: 0,
            pid,
            options,
            filter_python_runtime: false,
            opcode_labels: None,
        })
    }

    #[inline]
    fn write_sample_record(
        &mut self,
        tid: u64,
        time_ms: f64,
        stack_idx: Option<u32>,
    ) -> io::Result<()> {
        let stack: i32 = match stack_idx {
            Some(v) => i32::try_from(v).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "stack index exceeds i32::MAX")
            })?,
            None => -1,
        };
        self.spool_writer.write_all(&tid.to_le_bytes())?;
        self.spool_writer.write_all(&time_ms.to_le_bytes())?;
        self.spool_writer.write_all(&stack.to_le_bytes())
    }

    fn for_each_spool_sample<F>(spool_path: &Path, mut f: F) -> io::Result<()>
    where
        F: FnMut(&SpoolRecord) -> io::Result<()>,
    {
        let file = File::open(spool_path)?;
        let mut reader = BufReader::with_capacity(SPOOL_BUF_CAPACITY, file);

        read_and_validate_magic(&mut reader, GECKO_SPOOL_MAGIC, "invalid gecko spool header")?;

        while let Some(tid) = read_u64_opt(&mut reader, "truncated gecko spool record (u64)")? {
            let time_ms = read_f64(&mut reader)?;
            let raw_stack = read_i32(&mut reader)?;
            let stack_idx = u32::try_from(raw_stack).ok();
            f(&SpoolRecord {
                tid,
                time_ms,
                stack_idx,
            })?;
        }
        Ok(())
    }

    /// Set whether to filter Python runtime frames.
    #[must_use]
    pub fn with_filter_python_runtime(mut self, filter: bool) -> Self {
        self.filter_python_runtime = filter;
        self
    }

    /// Enable opcode frame expansion.
    #[must_use]
    pub fn with_opcode_names(mut self, labels: OpcodeLabels) -> Self {
        self.opcode_labels = Some(Box::new(labels));
        self
    }

    fn track_thread_status(&mut self, tid: u64, status: ThreadStatus, current_time: f64) {
        let mut markers = std::mem::take(&mut self.marker_buf);
        self.state_tracker
            .process(tid, status, current_time, &mut markers);
        for m in markers.drain(..) {
            let name_idx = self.strings.intern_str(m.name);
            if let Some(thread) = self.threads.get_mut(&tid) {
                thread.add_marker(
                    name_idx,
                    m.start,
                    m.end,
                    m.category,
                    MarkerData::StateTransition {
                        marker_type: m.marker_type,
                        duration: m.end - m.start,
                        tid,
                    },
                );
            }
        }
        self.marker_buf = markers;
    }

    fn process_and_add_sample<'a>(
        &mut self,
        tid: u64,
        time_ms: f64,
        frames: impl Iterator<Item = FrameRef<'a>>,
        status: ThreadStatus,
    ) -> io::Result<()> {
        self.track_thread_status(tid, status, time_ms);

        if self.should_skip_sample(status) {
            return Ok(());
        }

        let mut frame_data = std::mem::take(&mut self.frame_data_buf);
        self.collect_frame_data_into(frames, &mut frame_data);

        let is_main = self.threads.is_empty();
        let thread = self
            .threads
            .entry(tid)
            .or_insert_with(|| ThreadData::new(tid, is_main));
        let stack_idx = Self::build_stack_idx(thread, &frame_data);

        let write_result = self.write_sample_record(tid, time_ms, stack_idx);
        self.frame_data_buf = frame_data;
        write_result?;

        // The thread was just inserted via entry() above, so this cannot fail.
        self.threads.get_mut(&tid).unwrap().sample_len += 1;
        self.sample_count += 1;
        Ok(())
    }

    #[inline]
    fn should_skip_sample(&self, status: ThreadStatus) -> bool {
        self.options.skip_idle
            && !status.contains(ThreadStatus::HAS_GIL)
            && !status.contains(ThreadStatus::ON_CPU)
    }

    fn build_stack_idx(thread: &mut ThreadData, frame_data: &[FrameData]) -> Option<u32> {
        if frame_data.is_empty() {
            return None;
        }

        let mut prefix: Option<u32> = None;
        for fd in frame_data.iter().rev() {
            prefix = Some(match fd {
                FrameData::Python {
                    name_idx,
                    file_idx,
                    lineno,
                    column,
                    is_python,
                } => {
                    let col = (*column >= 0).then_some(*column);
                    thread.add_frame(*name_idx, *file_idx, Some(*lineno), col, *is_python, prefix)
                }
                FrameData::Native {
                    name_idx,
                    file_idx,
                    line,
                } => thread.add_frame(*name_idx, *file_idx, *line, None, false, prefix),
            });
        }
        // The final prefix is the stack table index for the top-of-stack frame,
        // which identifies the complete call stack via prefix-linked chain.
        prefix
    }

    fn collect_frame_data_into<'a>(
        &mut self,
        frames: impl Iterator<Item = FrameRef<'a>>,
        out: &mut Vec<FrameData>,
    ) {
        out.clear();

        for frame_ref in frames {
            match frame_ref {
                FrameRef::Python(pf) => out.push(self.python_frame_data(pf)),
                FrameRef::Native(nf) => {
                    if self.filter_python_runtime
                        && matches!(nf.symbol.as_ref(), Some(sym) if sym.should_ignore)
                    {
                        continue;
                    }
                    out.push(self.native_frame_data(nf));
                }
            }
        }
    }

    fn python_frame_data(&mut self, frame: &FrameInfo) -> FrameData {
        let is_python = !frame.file_name.starts_with('<')
            || frame.file_name.as_ref() == "<stdin>"
            || frame.file_name.as_ref() == "<string>";

        let name_idx = self.strings.intern(&frame.func_name);
        let file_idx = if is_python {
            let basename = &frame.file_name[frame.basename_start as usize..];
            self.strings.intern_str(basename)
        } else {
            self.strings.intern(&frame.file_name)
        };

        FrameData::Python {
            name_idx,
            file_idx,
            lineno: frame.location.lineno,
            column: frame.location.column,
            is_python,
        }
    }

    fn native_frame_data(&mut self, frame: &NativeFrame) -> FrameData {
        let (name_idx, file_idx, line) = if let Some(ref sym) = frame.symbol {
            let name_idx = self.strings.intern_str(&sym.name);
            let basename_start = super::utils::basename_start_index(&sym.module);
            let basename = &sym.module[basename_start..];
            let file_idx = self.strings.intern_str(basename);
            // Native line numbers (u32 from DWARF/MachO) won't exceed i32::MAX
            let line = sym.line.map(|l| l as i32);
            (name_idx, file_idx, line)
        } else {
            let name = format!("<0x{:x}>", frame.pc);
            let name_idx = self.strings.intern_str(&name);
            let file_idx = self.strings.intern_str("<unknown>");
            (name_idx, file_idx, None)
        };

        FrameData::Native {
            name_idx,
            file_idx,
            line,
        }
    }

    fn finalize_markers(&mut self) {
        let pending = self.state_tracker.finalize(self.last_sample_time_ms);
        for m in pending {
            let name_idx = self.strings.intern_str(m.name);
            if let Some(thread) = self.threads.get_mut(&m.tid) {
                thread.add_marker(
                    name_idx,
                    m.start,
                    m.end,
                    m.category,
                    MarkerData::StateTransition {
                        marker_type: m.marker_type,
                        duration: m.end - m.start,
                        tid: m.tid,
                    },
                );
            }
        }
    }

    fn write_json(&self, writer: &mut impl Write, spool_path: &Path) -> std::io::Result<()> {
        self.write_meta(writer)?;
        write!(writer, r#""libs":[],"#)?;
        self.write_threads(writer, spool_path)?;
        write!(writer, r#""pages":[],"#)?;
        self.write_shared(writer)?;
        write!(writer, r"}}")?;
        Ok(())
    }

    fn write_meta(&self, writer: &mut impl Write) -> std::io::Result<()> {
        let interval = if self.sample_count > 0 && self.last_sample_time_ms > 0.0 {
            // Sample count converted to f64 for interval calculation
            {
                self.last_sample_time_ms / self.sample_count as f64
            }
        } else {
            self.sample_interval_ms
        };

        let (arch, platform) = platform_info();
        let cpu_count = std::thread::available_parallelism()
            .map(std::num::NonZero::get)
            .unwrap_or(1);

        write!(writer, r#"{{"meta":{{"interval":{interval},"#)?;
        write!(writer, r#""startTime":{},"#, self.start_time_ms)?;
        write!(writer, r#""abi":"{arch}","#)?;
        write!(writer, r#""misc":"Python profiler","#)?;
        write!(writer, r#""oscpu":"{arch}","#)?;
        write!(writer, r#""platform":"{platform}","#)?;
        write!(writer, r#""processType":0,"#)?;

        write_categories(writer)?;

        write!(writer, r#""stackwalk":0,"#)?;
        write!(writer, r#""toolkit":"","#)?;
        write!(writer, r#""version":{GECKO_FORMAT_VERSION},"#)?;
        write!(
            writer,
            r#""preprocessedProfileVersion":{GECKO_PREPROCESSED_VERSION},"#
        )?;
        write!(writer, r#""appBuildID":"","#)?;
        write!(writer, r#""physicalCPUs":{cpu_count},"#)?;
        write!(writer, r#""logicalCPUs":{cpu_count},"#)?;
        write!(writer, r#""CPUName":"","#)?;
        write!(writer, r#""product":"Python","#)?;
        write!(writer, r#""symbolicated":true,"#)?;

        Self::write_marker_schema(writer)?;
        write!(writer, r",")?;

        write!(writer, r#""importedFrom":"Chronon Sampling Profiler","#)?;
        write!(
            writer,
            r#""extensions":{{"id":[],"name":[],"baseURL":[],"length":0}}"#
        )?;
        write!(writer, r"}},")?;

        Ok(())
    }

    fn write_threads(&self, writer: &mut impl Write, spool_path: &Path) -> std::io::Result<()> {
        // Build per-thread sample buffers in a single pass over the spool.
        // Previously each thread scanned the entire spool — O(threads × samples).
        let thread_samples = self.build_thread_sample_bufs(spool_path)?;

        write!(writer, r#""threads":["#)?;
        let mut first_thread = true;
        let empty = (Vec::new(), Vec::new());
        for thread in self.threads.values() {
            if !first_thread {
                write!(writer, ",")?;
            }
            first_thread = false;
            let (stack_buf, time_buf) = thread_samples.get(&thread.tid).unwrap_or(&empty);
            self.write_thread(writer, thread, stack_buf, time_buf)?;
        }
        write!(writer, r"],")?;
        Ok(())
    }

    /// Single-pass spool scan that groups sample data by thread ID.
    fn build_thread_sample_bufs(&self, spool_path: &Path) -> std::io::Result<ThreadSampleBufs> {
        let mut bufs: ThreadSampleBufs = FxHashMap::default();
        Self::for_each_spool_sample(spool_path, |record| {
            let (stack_buf, time_buf) = bufs.entry(record.tid).or_default();
            if !stack_buf.is_empty() {
                stack_buf.push(b',');
                time_buf.push(b',');
            }
            match record.stack_idx {
                Some(v) => write!(stack_buf, "{v}")?,
                None => stack_buf.extend_from_slice(b"null"),
            }
            write!(time_buf, "{}", record.time_ms)?;
            Ok(())
        })?;
        Ok(bufs)
    }

    fn write_shared(&self, writer: &mut impl Write) -> std::io::Result<()> {
        write!(writer, r#""shared":{{"stringArray":["#)?;
        for (i, s) in self.strings.strings.iter().enumerate() {
            if i > 0 {
                write!(writer, ",")?;
            }
            write!(writer, r#""{}""#, escape_json_string(s))?;
        }
        write!(writer, r"],")?;
        write!(
            writer,
            r#""sources":{{"length":0,"uuid":[],"filename":[]}}"#
        )?;
        write!(writer, r"}}")?;
        Ok(())
    }

    fn write_marker_schema(writer: &mut impl Write) -> std::io::Result<()> {
        write!(writer, r#""markerSchema":[]"#)?;
        Ok(())
    }

    fn write_thread(
        &self,
        writer: &mut impl Write,
        thread: &ThreadData,
        stack_buf: &[u8],
        time_buf: &[u8],
    ) -> std::io::Result<()> {
        write!(
            writer,
            r#"{{"name":"{}","#,
            escape_json_string(&thread.name)
        )?;
        write!(writer, r#""isMainThread":{},"#, thread.is_main)?;
        write!(writer, r#""processStartupTime":0,"#)?;
        write!(writer, r#""processShutdownTime":null,"#)?;
        write!(writer, r#""registerTime":0,"#)?;
        write!(writer, r#""unregisterTime":null,"#)?;
        write!(writer, r#""pausedRanges":[],"#)?;
        write!(writer, r#""pid":"{}","#, self.pid)?;
        write!(writer, r#""tid":{},"#, thread.tid)?;
        write!(writer, r#""processType":"default","#)?;
        write!(writer, r#""processName":"Python Process","#)?;

        Self::write_samples_table(writer, thread, stack_buf, time_buf)?;
        Self::write_stack_table(writer, thread)?;
        Self::write_frame_table(writer, thread)?;
        Self::write_func_table(writer, thread)?;
        Self::write_resource_table(writer, thread)?;

        write!(
            writer,
            r#""nativeSymbols":{{"libIndex":[],"address":[],"name":[],"functionSize":[],"length":0}},"#
        )?;

        Self::write_markers_table(writer, thread)?;

        Ok(())
    }

    fn write_samples_table(
        writer: &mut impl Write,
        thread: &ThreadData,
        stack_buf: &[u8],
        time_buf: &[u8],
    ) -> std::io::Result<()> {
        write!(writer, r#""samples":{{"stack":["#)?;
        writer.write_all(stack_buf)?;
        write!(writer, r#"],"time":["#)?;
        writer.write_all(time_buf)?;
        write!(writer, r#"],"eventDelay":["#)?;
        write_null_array(writer, thread.sample_len)?;
        write!(
            writer,
            r#"],"weight":null,"weightType":"samples","length":{}}},"#,
            thread.sample_len
        )?;
        Ok(())
    }

    fn write_stack_table(writer: &mut impl Write, thread: &ThreadData) -> std::io::Result<()> {
        write!(writer, r#""stackTable":{{"frame":["#)?;
        write_u32_array(writer, &thread.stack_frames)?;
        write!(writer, r#"],"category":["#)?;
        write_u32_array(writer, &thread.stack_categories)?;
        write!(writer, r#"],"subcategory":["#)?;
        write_repeated_u32(writer, DEFAULT_SUBCATEGORY, thread.stack_frames.len())?;
        write!(writer, r#"],"prefix":["#)?;
        write_option_u32_array(writer, &thread.stack_prefixes)?;
        write!(writer, r#"],"length":{}}},"#, thread.stack_frames.len())?;
        Ok(())
    }

    fn write_frame_table(writer: &mut impl Write, thread: &ThreadData) -> std::io::Result<()> {
        let frame_count = thread.frame_funcs.len();
        write!(writer, r#""frameTable":{{"address":["#)?;
        write_repeated_i32(writer, -1, frame_count)?;
        write!(writer, r#"],"inlineDepth":["#)?;
        write_repeated_u32(writer, 0, frame_count)?;
        write!(writer, r#"],"category":["#)?;
        write_u32_array(writer, &thread.frame_categories)?;
        write!(writer, r#"],"subcategory":["#)?;
        write_repeated_u32(writer, DEFAULT_SUBCATEGORY, frame_count)?;
        write!(writer, r#"],"func":["#)?;
        write_u32_array(writer, &thread.frame_funcs)?;
        write!(writer, r#"],"nativeSymbol":["#)?;
        write_null_array(writer, frame_count)?;
        write!(writer, r#"],"innerWindowID":["#)?;
        write_null_array(writer, frame_count)?;
        write!(writer, r#"],"implementation":["#)?;
        write_null_array(writer, frame_count)?;
        write!(writer, r#"],"line":["#)?;
        write_option_i32_array(writer, &thread.frame_lines)?;
        write!(writer, r#"],"column":["#)?;
        write_option_i32_array(writer, &thread.frame_columns)?;
        write!(writer, r#"],"optimizations":["#)?;
        write_null_array(writer, frame_count)?;
        write!(writer, r#"],"length":{frame_count}}},"#)?;
        Ok(())
    }

    fn write_func_table(writer: &mut impl Write, thread: &ThreadData) -> std::io::Result<()> {
        let func_count = thread.func_names.len();
        write!(writer, r#""funcTable":{{"name":["#)?;
        write_u32_array(writer, &thread.func_names)?;
        write!(writer, r#"],"isJS":["#)?;
        write_bool_array(writer, &thread.func_is_js)?;
        write!(writer, r#"],"relevantForJS":["#)?;
        write_bool_array(writer, &thread.func_is_js)?;
        write!(writer, r#"],"resource":["#)?;
        write_option_u32_array(writer, &thread.func_resources)?;
        write!(writer, r#"],"fileName":["#)?;
        write_option_u32_array(writer, &thread.func_filenames)?;
        write!(writer, r#"],"lineNumber":["#)?;
        write_option_i32_array(writer, &thread.func_line_numbers)?;
        write!(writer, r#"],"columnNumber":["#)?;
        write_null_array(writer, func_count)?;
        write!(writer, r#"],"length":{func_count}}},"#)?;
        Ok(())
    }

    fn write_resource_table(writer: &mut impl Write, thread: &ThreadData) -> std::io::Result<()> {
        let resource_count = thread.resource_names.len();
        write!(writer, r#""resourceTable":{{"lib":["#)?;
        write_null_array(writer, resource_count)?;
        write!(writer, r#"],"name":["#)?;
        write_u32_array(writer, &thread.resource_names)?;
        write!(writer, r#"],"host":["#)?;
        write_null_array(writer, resource_count)?;
        write!(writer, r#"],"type":["#)?;
        write_u32_array(writer, &thread.resource_types)?;
        write!(writer, r#"],"length":{resource_count}}},"#)?;
        Ok(())
    }

    fn write_markers_table(writer: &mut impl Write, thread: &ThreadData) -> std::io::Result<()> {
        write!(writer, r#""markers":{{"name":["#)?;
        write_u32_array(writer, &thread.marker_names)?;
        write!(writer, r#"],"startTime":["#)?;
        write_f64_array(writer, &thread.marker_start_times)?;
        write!(writer, r#"],"endTime":["#)?;
        write_f64_array(writer, &thread.marker_end_times)?;
        write!(writer, r#"],"phase":["#)?;
        write_u32_array(writer, &thread.marker_phases)?;
        write!(writer, r#"],"category":["#)?;
        write_u32_array(writer, &thread.marker_categories)?;
        write!(writer, r#"],"data":["#)?;
        for (i, data) in thread.marker_data.iter().enumerate() {
            if i > 0 {
                write!(writer, ",")?;
            }
            Self::write_marker_data(writer, data)?;
        }
        write!(writer, r#"],"length":{}}}}}"#, thread.marker_names.len())?;
        Ok(())
    }

    fn write_marker_data(writer: &mut impl Write, data: &MarkerData) -> std::io::Result<()> {
        match data {
            MarkerData::StateTransition {
                marker_type,
                duration,
                tid,
            } => {
                write!(
                    writer,
                    r#"{{"type":"{marker_type}","duration":{duration},"tid":{tid}}}"#
                )?;
            }
        }
        Ok(())
    }
}

enum FrameData {
    Python {
        name_idx: u32,
        file_idx: u32,
        lineno: i32,
        column: i32,
        is_python: bool,
    },
    Native {
        name_idx: u32,
        file_idx: u32,
        line: Option<i32>,
    },
}

impl Collector for GeckoCollector {
    fn collect(
        &mut self,
        thread_id: u64,
        timestamp_us: u64,
        frame_list: &FrameList,
        status: ThreadStatus,
    ) -> io::Result<()> {
        // Microsecond timestamp converted to millisecond f64 for Gecko format
        let time_ms = timestamp_us as f64 / 1000.0 - self.start_time_ms;
        self.last_sample_time_ms = time_ms;
        let labels = self.opcode_labels.take();
        let result = if let Some(ref labels) = labels {
            self.process_and_add_sample(
                thread_id,
                time_ms,
                labels.expand_stack(frame_list.iter_all()),
                status,
            )
        } else {
            self.process_and_add_sample(thread_id, time_ms, frame_list.iter_all(), status)
        };
        self.opcode_labels = labels;
        result
    }

    fn snapshot(&mut self, output: &str) -> io::Result<()> {
        if self.threads.is_empty() || self.sample_count == 0 {
            return Ok(());
        }

        self.spool_writer.flush()?;

        let snap_path = PathBuf::from(output);
        let tmp_path = sidecar_path(&snap_path, "snap.tmp");
        remove_file_quiet(&tmp_path);

        let file = File::create(&tmp_path)?;
        let mut writer = BufWriter::with_capacity(SPOOL_BUF_CAPACITY, file);
        self.write_json(&mut writer, &self.output_path)?;
        writer.flush()?;
        drop(writer);

        std::fs::rename(&tmp_path, &snap_path)?;
        Ok(())
    }

    fn finish(self: Box<Self>, output: &str) -> std::io::Result<()> {
        let mut this = *self;
        if this.threads.is_empty() {
            remove_file_quiet(&this.output_path);
            return Ok(());
        }

        this.finalize_markers();
        this.spool_writer.flush()?;

        if this.sample_count == 0 {
            eprintln!("Warning: No samples collected, not writing profile");
            remove_file_quiet(&this.output_path);
            return Ok(());
        }

        let spool_path = sidecar_path(&this.output_path, "spool");
        let final_path = sidecar_path(&this.output_path, "final.tmp");

        remove_file_quiet(&spool_path);
        remove_file_quiet(&final_path);

        std::fs::rename(&this.output_path, &spool_path)?;

        let file = File::create(&final_path)?;
        let mut writer = BufWriter::with_capacity(SPOOL_BUF_CAPACITY, file);
        this.write_json(&mut writer, &spool_path)?;
        writer.flush()?;
        drop(writer);

        // Close the spool fd now that write_json is done reading from it.
        drop(this.spool_writer);
        std::fs::rename(&final_path, &this.output_path)?;
        remove_file_quiet(&spool_path);

        eprintln!("Gecko profile written to {output}");
        eprintln!("Open in Firefox Profiler: https://profiler.firefox.com/");

        Ok(())
    }

    fn sample_count(&self) -> u64 {
        self.sample_count
    }
}
