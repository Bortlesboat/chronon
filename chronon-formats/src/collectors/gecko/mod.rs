//! Gecko collector - produces Firefox Profiler compatible JSON.

mod state;
mod strings;
mod thread;
mod write;

use std::fs::File;
use std::io::{BufWriter, Write};

use rustc_hash::FxHashMap;

use chronon_unwind::native::NativeFrame;
use chronon_unwind::python::stack::ThreadStatus;
use chronon_unwind::types::{FrameInfo, FrameList, FrameRef};

use super::utils::escape_json_string;
use super::Collector;

pub use state::{PendingMarker, StateTracker};
pub use strings::StringTable;
pub use thread::{MarkerData, ThreadData};
use write::{
    write_bool_array, write_f64_array, write_null_array, write_option_i32_array,
    write_option_u32_array, write_repeated_i32, write_repeated_u32, write_u32_array,
};

const GECKO_FORMAT_VERSION: u32 = 32;
const GECKO_PREPROCESSED_VERSION: u32 = 57;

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
    strings: StringTable,

    threads: FxHashMap<u64, ThreadData>,
    state_tracker: StateTracker,

    start_time_ms: f64,
    sample_interval_ms: f64,
    last_sample_time_ms: f64,
    sample_count: u64,
    pid: i32,
    options: GeckoOptions,
    filter_python_runtime: bool,
}

impl GeckoCollector {
    #[must_use]
    pub fn new(pid: i32, start_timestamp_us: u64, sample_interval_us: u64) -> Self {
        Self::with_options(
            pid,
            start_timestamp_us,
            sample_interval_us,
            GeckoOptions::default(),
        )
    }

    #[must_use]
    pub fn with_options(
        pid: i32,
        start_timestamp_us: u64,
        sample_interval_us: u64,
        options: GeckoOptions,
    ) -> Self {
        Self {
            strings: StringTable::new(),
            threads: FxHashMap::default(),
            state_tracker: StateTracker::default(),
            // Microsecond timestamps converted to millisecond f64 for Gecko format
            start_time_ms: start_timestamp_us as f64 / 1000.0,
            sample_interval_ms: sample_interval_us as f64 / 1000.0,
            last_sample_time_ms: 0.0,
            sample_count: 0,
            pid,
            options,
            filter_python_runtime: false,
        }
    }

    /// Set whether to filter Python runtime frames.
    #[must_use]
    pub fn with_filter_python_runtime(mut self, filter: bool) -> Self {
        self.filter_python_runtime = filter;
        self
    }

    fn track_thread_status(&mut self, tid: u64, status: ThreadStatus, current_time: f64) {
        let pending = self.state_tracker.process(tid, status, current_time);
        for m in pending {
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
    }

    fn process_and_add_sample(
        &mut self,
        tid: u64,
        time_ms: f64,
        frame_list: &FrameList,
        status: ThreadStatus,
    ) {
        self.track_thread_status(tid, status, time_ms);

        if self.options.skip_idle {
            let has_gil = status.contains(ThreadStatus::HAS_GIL);
            let on_cpu = status.contains(ThreadStatus::ON_CPU);
            if !has_gil && !on_cpu {
                return;
            }
        }

        let frame_data = self.collect_frame_data(frame_list);

        let is_main = self.threads.is_empty();
        let thread = self
            .threads
            .entry(tid)
            .or_insert_with(|| ThreadData::new(tid, is_main));

        let stack_idx = if frame_data.is_empty() {
            None
        } else {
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
                        let col = if *column >= 0 { Some(*column) } else { None };
                        thread.add_frame(
                            *name_idx,
                            *file_idx,
                            Some(*lineno),
                            col,
                            *is_python,
                            prefix,
                        )
                    }
                    FrameData::Native {
                        name_idx,
                        file_idx,
                        line,
                    } => thread.add_frame(*name_idx, *file_idx, *line, None, false, prefix),
                });
            }
            prefix
        };

        thread.sample_stacks.push(stack_idx);
        thread.sample_times.push(time_ms);
    }

    fn collect_frame_data(&mut self, frame_list: &FrameList) -> Vec<FrameData> {
        let mut result = Vec::with_capacity(32);

        // Iterate in stack order (top to bottom), which is what we need for
        // building the prefix chain in process_and_add_sample
        for frame_ref in frame_list.iter_all() {
            match frame_ref {
                FrameRef::Python(pf) => result.push(self.python_frame_data(pf)),
                FrameRef::Native(nf) => {
                    if self.filter_python_runtime
                        && matches!(nf.symbol.as_ref(), Some(sym) if sym.should_ignore)
                    {
                        continue;
                    }
                    result.push(self.native_frame_data(nf));
                }
            }
        }

        result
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

    fn write_json(&self, writer: &mut impl Write) -> std::io::Result<()> {
        self.write_meta(writer)?;
        write!(writer, r#""libs":[],"#)?;
        self.write_threads(writer)?;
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

    fn write_threads(&self, writer: &mut impl Write) -> std::io::Result<()> {
        write!(writer, r#""threads":["#)?;
        let mut first_thread = true;
        for thread in self.threads.values() {
            if !first_thread {
                write!(writer, ",")?;
            }
            first_thread = false;
            self.write_thread(writer, thread)?;
        }
        write!(writer, r"],")?;
        Ok(())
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

    fn write_thread(&self, writer: &mut impl Write, thread: &ThreadData) -> std::io::Result<()> {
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

        Self::write_samples_table(writer, thread)?;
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

    fn write_samples_table(writer: &mut impl Write, thread: &ThreadData) -> std::io::Result<()> {
        write!(writer, r#""samples":{{"stack":["#)?;
        write_option_u32_array(writer, &thread.sample_stacks)?;
        write!(writer, r#"],"time":["#)?;
        write_f64_array(writer, &thread.sample_times)?;
        write!(writer, r#"],"eventDelay":["#)?;
        write_null_array(writer, thread.sample_times.len())?;
        write!(
            writer,
            r#"],"weight":null,"weightType":"samples","length":{}}},"#,
            thread.sample_stacks.len()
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
    ) {
        // Microsecond timestamp converted to millisecond f64 for Gecko format
        let time_ms = timestamp_us as f64 / 1000.0 - self.start_time_ms;
        self.last_sample_time_ms = time_ms;
        self.process_and_add_sample(thread_id, time_ms, frame_list, status);
        self.sample_count += 1;
    }

    fn finish(mut self: Box<Self>, output: &str) -> std::io::Result<()> {
        if self.threads.is_empty() {
            return Ok(());
        }

        self.finalize_markers();

        let file = File::create(output)?;
        let mut writer = BufWriter::with_capacity(256 * 1024, file);
        self.write_json(&mut writer)?;
        writer.flush()?;

        eprintln!("Gecko profile written to {output}");
        eprintln!("Open in Firefox Profiler: https://profiler.firefox.com/");

        Ok(())
    }

    fn sample_count(&self) -> u64 {
        self.sample_count
    }
}
