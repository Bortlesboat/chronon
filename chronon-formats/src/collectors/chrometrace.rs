//! Collector for Chrome Trace Event JSON output.

use std::collections::hash_map::Entry;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::PathBuf;
use std::rc::Rc;

use rustc_hash::{FxHashMap, FxHashSet};

use chronon_unwind::native::NativeFrame;
use chronon_unwind::python::stack::ThreadStatus;
use chronon_unwind::types::{FrameInfo, FrameList, FrameRef};

use super::utils::{process_thread_key, remove_file_quiet, write_escaped_json};
use super::{Collector, OpcodeLabels, DEFAULT_SAMPLE_INTERVAL_US};

const OUTPUT_BUF_CAPACITY: usize = 256 * 1024;
const THREAD_IDS_SCRATCH_CAPACITY: usize = 64;

#[derive(Hash, Eq, PartialEq, Clone, Copy)]
enum FrameKey {
    Python {
        func_ptr: usize,
        file_ptr: usize,
        line: i32,
        col: i32,
    },
    NativeSymbol {
        name_ptr: usize,
        module_ptr: usize,
        file_ptr: usize,
        line: i32,
        col: i32,
        offset: u64,
    },
    NativeAddress {
        pc: u64,
    },
}

#[derive(Clone, Copy)]
enum FrameKind {
    Python,
    Native,
    State,
}

struct FrameMeta {
    name: Rc<str>,
    file: Option<Rc<str>>,
    module: Option<Rc<str>>,
    file_basename_start: u16,
    module_basename_start: u16,
    line: Option<i32>,
    col: Option<i32>,
    offset: Option<u64>,
    kind: FrameKind,
}

struct FrameInterner {
    cache: FxHashMap<FrameKey, u32>,
    frames: Vec<FrameMeta>,
    has_gil_frame_idx: Option<u32>,
    waiting_gil_frame_idx: Option<u32>,
    filter_python_runtime: bool,
    /// Reused scratch storage for each incoming sample's canonicalized stack.
    sample_buf: Vec<u32>,
}

impl FrameInterner {
    fn new() -> Self {
        Self {
            cache: FxHashMap::default(),
            frames: Vec::with_capacity(256),
            has_gil_frame_idx: None,
            waiting_gil_frame_idx: None,
            filter_python_runtime: false,
            sample_buf: Vec::with_capacity(64),
        }
    }

    #[inline]
    fn get_or_create_python_frame(&mut self, frame: &FrameInfo) -> u32 {
        let key = FrameKey::Python {
            func_ptr: frame.func_name.as_ptr() as usize,
            file_ptr: frame.file_name.as_ptr() as usize,
            line: frame.location.lineno,
            col: frame.location.column,
        };

        if let Some(&idx) = self.cache.get(&key) {
            return idx;
        }

        let idx = u32::try_from(self.frames.len()).expect("frame interner overflow");
        self.frames.push(FrameMeta {
            name: frame.func_name.clone(),
            file: Some(frame.file_name.clone()),
            module: None,
            // Python frames in chrometrace emit the full file path regardless
            // of --full-filenames; offset 0 makes the writer's slice a no-op.
            file_basename_start: 0,
            module_basename_start: 0,
            line: Some(frame.location.lineno),
            col: (frame.location.column >= 0).then_some(frame.location.column),
            offset: None,
            kind: FrameKind::Python,
        });
        self.cache.insert(key, idx);
        idx
    }

    #[inline]
    fn get_or_create_native_frame(&mut self, frame: &NativeFrame) -> u32 {
        if let Some(ref sym) = frame.symbol {
            let key = FrameKey::NativeSymbol {
                name_ptr: sym.name.as_ptr() as usize,
                module_ptr: sym.module.as_ptr() as usize,
                file_ptr: sym.file.as_ref().map_or(0, |file| file.as_ptr() as usize),
                line: sym.line.map_or(-1, |line| line as i32),
                col: sym.column.map_or(-1, |col| col as i32),
                offset: sym.offset,
            };
            if let Some(&idx) = self.cache.get(&key) {
                return idx;
            }

            let idx = u32::try_from(self.frames.len()).expect("frame interner overflow");
            let module = sym.module.clone();
            let (file, file_basename_start) = if let Some(ref file) = sym.file {
                (Some(file.clone()), sym.file_basename_start)
            } else {
                (Some(Rc::clone(&module)), sym.module_basename_start)
            };
            self.frames.push(FrameMeta {
                name: sym.name.clone(),
                file,
                module: Some(module),
                file_basename_start,
                module_basename_start: sym.module_basename_start,
                line: sym.line.map(|line| line as i32),
                col: sym.column.map(|col| col as i32),
                offset: Some(sym.offset),
                kind: FrameKind::Native,
            });
            self.cache.insert(key, idx);
            idx
        } else {
            let key = FrameKey::NativeAddress { pc: frame.pc };
            if let Some(&idx) = self.cache.get(&key) {
                return idx;
            }

            let idx = u32::try_from(self.frames.len()).expect("frame interner overflow");
            self.frames.push(FrameMeta {
                name: Rc::from(format!("<0x{:x}>", frame.pc)),
                file: None,
                module: None,
                file_basename_start: 0,
                module_basename_start: 0,
                line: None,
                col: None,
                offset: None,
                kind: FrameKind::Native,
            });
            self.cache.insert(key, idx);
            idx
        }
    }

    fn get_or_create_gil_state_frame(&mut self, has_gil: bool) -> u32 {
        if has_gil {
            if let Some(idx) = self.has_gil_frame_idx {
                return idx;
            }
            let idx = u32::try_from(self.frames.len()).expect("frame interner overflow");
            self.frames.push(FrameMeta {
                name: Rc::from("<HAS GIL>"),
                file: None,
                module: None,
                file_basename_start: 0,
                module_basename_start: 0,
                line: None,
                col: None,
                offset: None,
                kind: FrameKind::State,
            });
            self.has_gil_frame_idx = Some(idx);
            idx
        } else {
            if let Some(idx) = self.waiting_gil_frame_idx {
                return idx;
            }
            let idx = u32::try_from(self.frames.len()).expect("frame interner overflow");
            self.frames.push(FrameMeta {
                name: Rc::from("<WAITING FOR GIL>"),
                file: None,
                module: None,
                file_basename_start: 0,
                module_basename_start: 0,
                line: None,
                col: None,
                offset: None,
                kind: FrameKind::State,
            });
            self.waiting_gil_frame_idx = Some(idx);
            idx
        }
    }

    fn process_frames<'a>(
        &mut self,
        frames: impl Iterator<Item = FrameRef<'a>>,
        status: ThreadStatus,
    ) {
        self.sample_buf.clear();

        for frame_ref in frames {
            let idx = match frame_ref {
                FrameRef::Python(pf) => self.get_or_create_python_frame(pf),
                FrameRef::Native(nf) => {
                    if self.filter_python_runtime
                        && matches!(nf.symbol.as_ref(), Some(sym) if sym.should_ignore)
                    {
                        continue;
                    }
                    self.get_or_create_native_frame(nf)
                }
            };
            self.sample_buf.push(idx);
        }

        // Append explicit state frame as innermost frame so it renders at the
        // visual bottom of the stack in Perfetto flame-style views.
        let gil_state_idx =
            self.get_or_create_gil_state_frame(status.contains(ThreadStatus::HAS_GIL));
        self.sample_buf.push(gil_state_idx);
    }
}

struct TraceWriter {
    writer: BufWriter<File>,
    wrote_event: bool,
    next_flow_id: u64,
    seen_processes: FxHashSet<i32>,
    full_filenames: bool,
}

impl TraceWriter {
    fn new(writer: BufWriter<File>) -> Self {
        Self {
            writer,
            wrote_event: false,
            next_flow_id: 1,
            seen_processes: FxHashSet::default(),
            full_filenames: false,
        }
    }

    #[inline]
    fn begin_event(&mut self) -> io::Result<()> {
        if self.wrote_event {
            self.writer.write_all(b",")?;
        } else {
            self.wrote_event = true;
        }
        Ok(())
    }

    fn ensure_process_metadata(
        &mut self,
        process_id: i32,
        process_names: &FxHashMap<i32, String>,
    ) -> io::Result<()> {
        if !self.seen_processes.insert(process_id) {
            return Ok(());
        }

        self.begin_event()?;
        if let Some(name) = process_names.get(&process_id) {
            write!(
                self.writer,
                r#"{{"name":"process_name","ph":"M","pid":{},"args":{{"name":""#,
                process_id
            )?;
            write_escaped_json(&mut self.writer, name)?;
            self.writer.write_all(br#""}}"#)
        } else {
            write!(
                self.writer,
                r#"{{"name":"process_name","ph":"M","pid":{},"args":{{"name":"Process {}"}}}}"#,
                process_id, process_id
            )
        }
    }

    fn write_thread_metadata(&mut self, process_id: i32, thread_id: u64) -> io::Result<()> {
        self.begin_event()?;
        write!(
            self.writer,
            r#"{{"name":"thread_name","ph":"M","pid":{},"tid":{},"args":{{"name":"Thread-{}"}}}}"#,
            process_id, thread_id, thread_id
        )?;

        self.begin_event()?;
        write!(
            self.writer,
            r#"{{"name":"thread_sort_index","ph":"M","pid":{},"tid":{},"args":{{"sort_index":{}}}}}"#,
            process_id, thread_id, thread_id
        )
    }

    fn write_flow_pair(
        &mut self,
        process_id: i32,
        thread_id: u64,
        start_us: u64,
        end_us: u64,
    ) -> io::Result<()> {
        let flow_id = self.next_flow_id;
        self.next_flow_id = self.next_flow_id.wrapping_add(1);

        self.begin_event()?;
        write!(
            self.writer,
            r#"{{"name":"sample_flow","cat":"chronon.flow","ph":"s","pid":{},"tid":{},"ts":{},"id":{}}}"#,
            process_id, thread_id, start_us, flow_id
        )?;

        self.begin_event()?;
        write!(
            self.writer,
            r#"{{"name":"sample_flow","cat":"chronon.flow","ph":"f","pid":{},"tid":{},"ts":{},"id":{}}}"#,
            process_id, thread_id, end_us, flow_id
        )
    }

    fn write_frame_begin(
        &mut self,
        frames: &[FrameMeta],
        process_id: i32,
        thread_id: u64,
        ts_us: u64,
        frame_idx: u32,
        status: ThreadStatus,
    ) -> io::Result<()> {
        self.begin_event()?;
        let frame = &frames[frame_idx as usize];
        write!(self.writer, r#"{{"name":""#,)?;
        write_escaped_json(&mut self.writer, &frame.name)?;
        write!(
            self.writer,
            r#"","cat":"{}","ph":"B","pid":{},"tid":{},"ts":{},"args":{{"#,
            match frame.kind {
                FrameKind::Native => "native",
                FrameKind::Python => "python",
                FrameKind::State => "thread_state",
            },
            process_id,
            thread_id,
            ts_us
        )?;

        let mut wrote_arg = false;

        if let Some(file) = &frame.file {
            let display = if self.full_filenames {
                file.as_ref()
            } else {
                &file[frame.file_basename_start as usize..]
            };
            write!(self.writer, r#""file":""#)?;
            write_escaped_json(&mut self.writer, display)?;
            write!(self.writer, r#"""#)?;
            wrote_arg = true;
        }

        if let Some(line) = frame.line {
            if wrote_arg {
                self.writer.write_all(b",")?;
            }
            write!(self.writer, r#""line":{line}"#)?;
            wrote_arg = true;
        }

        if let Some(col) = frame.col {
            if wrote_arg {
                self.writer.write_all(b",")?;
            }
            write!(self.writer, r#""col":{col}"#)?;
            wrote_arg = true;
        }

        if let Some(module) = &frame.module {
            if wrote_arg {
                self.writer.write_all(b",")?;
            }
            let display = if self.full_filenames {
                module.as_ref()
            } else {
                &module[frame.module_basename_start as usize..]
            };
            write!(self.writer, r#""module":""#)?;
            write_escaped_json(&mut self.writer, display)?;
            write!(self.writer, r#"""#)?;
            wrote_arg = true;
        }

        if let Some(offset) = frame.offset {
            if wrote_arg {
                self.writer.write_all(b",")?;
            }
            write!(self.writer, r#""offset":{offset}"#)?;
            wrote_arg = true;
        }

        if wrote_arg {
            self.writer.write_all(b",")?;
        }
        write!(
            self.writer,
            r#""has_gil":{},"on_cpu":{},"has_exception":{}"#,
            u8::from(status.contains(ThreadStatus::HAS_GIL)),
            u8::from(status.contains(ThreadStatus::ON_CPU)),
            u8::from(status.contains(ThreadStatus::HAS_EXCEPTION)),
        )?;

        self.writer.write_all(b"}}")
    }

    fn write_frame_end(&mut self, process_id: i32, thread_id: u64, ts_us: u64) -> io::Result<()> {
        self.begin_event()?;
        write!(
            self.writer,
            r#"{{"ph":"E","pid":{},"tid":{},"ts":{}}}"#,
            process_id, thread_id, ts_us
        )
    }

    fn write_stack_transition(
        &mut self,
        frames: &[FrameMeta],
        state: &mut ThreadState,
        ts_us: u64,
        new_stack: &[u32],
        status: ThreadStatus,
    ) -> io::Result<()> {
        let process_id = state.process_id;
        let thread_id = state.thread_id;
        let current_stack = &mut state.current_stack;
        let mut common = 0usize;
        let min_len = current_stack.len().min(new_stack.len());
        while common < min_len && current_stack[common] == new_stack[common] {
            common += 1;
        }

        for _ in (common..current_stack.len()).rev() {
            self.write_frame_end(process_id, thread_id, ts_us)?;
        }
        current_stack.truncate(common);

        for &frame_idx in &new_stack[common..] {
            self.write_frame_begin(frames, process_id, thread_id, ts_us, frame_idx, status)?;
        }
        current_stack.extend_from_slice(&new_stack[common..]);

        Ok(())
    }
}

struct ThreadState {
    process_id: i32,
    thread_id: u64,
    last_sample_ts_us: u64,
    current_stack: Vec<u32>,
}

impl ThreadState {
    fn new(process_id: i32, thread_id: u64) -> Self {
        Self {
            process_id,
            thread_id,
            last_sample_ts_us: 0,
            current_stack: Vec::new(),
        }
    }
}

/// Collector that streams stack samples to Chrome Trace Event JSON.
///
/// Invariant: this collector writes directly to the destination file and must
/// never assemble the full trace JSON in memory.
pub struct ChrometraceCollector {
    output_path: PathBuf,
    sample_interval_us: u64,
    sample_count: u64,

    interner: FrameInterner,
    trace: TraceWriter,
    threads: FxHashMap<u128, ThreadState>,
    thread_ids_scratch: Vec<u128>,
    opcode_labels: Option<OpcodeLabels>,
    process_names: FxHashMap<i32, String>,
}

impl ChrometraceCollector {
    /// Create a new streaming Chrome Trace Event collector.
    ///
    /// # Errors
    /// Returns an I/O error if output file creation fails.
    pub fn new(
        output: impl Into<PathBuf>,
        _start_timestamp_us: u64,
        sample_interval_us: u64,
    ) -> io::Result<Self> {
        let output_path = output.into();
        let file = File::create(&output_path)?;
        // Stream directly to the final output file; no in-memory trace assembly.
        let mut writer = BufWriter::with_capacity(OUTPUT_BUF_CAPACITY, file);
        writer.write_all(br#"{"traceEvents":["#)?;

        let trace = TraceWriter::new(writer);

        Ok(Self {
            output_path,
            sample_interval_us: if sample_interval_us == 0 {
                DEFAULT_SAMPLE_INTERVAL_US
            } else {
                sample_interval_us
            },
            sample_count: 0,
            interner: FrameInterner::new(),
            trace,
            threads: FxHashMap::default(),
            thread_ids_scratch: Vec::with_capacity(THREAD_IDS_SCRATCH_CAPACITY),
            opcode_labels: None,
            process_names: FxHashMap::default(),
        })
    }

    /// Set whether to filter Python runtime native frames.
    #[must_use]
    pub fn with_filter_python_runtime(mut self, filter: bool) -> Self {
        self.interner.filter_python_runtime = filter;
        self
    }

    /// Enable opcode frame expansion.
    #[must_use]
    pub fn with_opcode_names(mut self, labels: OpcodeLabels) -> Self {
        self.opcode_labels = Some(labels);
        self
    }

    /// Show full file paths instead of basenames.
    #[must_use]
    pub fn with_full_filenames(mut self, full_filenames: bool) -> Self {
        self.trace.full_filenames = full_filenames;
        self
    }
}

impl ChrometraceCollector {
    fn collect_sorted_thread_ids(&mut self) {
        self.thread_ids_scratch.clear();
        self.thread_ids_scratch.extend(self.threads.keys().copied());
        self.thread_ids_scratch.sort_unstable();
    }

    /// Write closing E events for all open stacks, then `]}`.
    fn write_closing_events(&mut self, writer: &mut impl Write) -> io::Result<()> {
        self.collect_sorted_thread_ids();
        for &thread_key in &self.thread_ids_scratch {
            let state = &self.threads[&thread_key];
            if state.current_stack.is_empty() {
                continue;
            }
            let end_ts = state
                .last_sample_ts_us
                .saturating_add(self.sample_interval_us);
            for _ in (0..state.current_stack.len()).rev() {
                writer.write_all(b",")?;
                write!(
                    writer,
                    r#"{{"ph":"E","pid":{},"tid":{},"ts":{}}}"#,
                    state.process_id, state.thread_id, end_ts
                )?;
            }
        }

        writer.write_all(b"]}")
    }
}

impl Collector for ChrometraceCollector {
    fn collect(
        &mut self,
        process_id: i32,
        thread_id: u64,
        timestamp_us: u64,
        frame_list: &FrameList,
        status: ThreadStatus,
    ) -> io::Result<()> {
        if frame_list.is_empty() {
            return Ok(());
        }

        if let Some(ref labels) = self.opcode_labels {
            self.interner.process_frames(
                labels.expand_flamegraph(frame_list.iter_all_flamegraph_order()),
                status,
            );
        } else {
            self.interner
                .process_frames(frame_list.iter_all_flamegraph_order(), status);
        }

        if self.interner.sample_buf.is_empty() {
            return Ok(());
        }

        let thread_key = process_thread_key(process_id, thread_id);
        let state = match self.threads.entry(thread_key) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                self.trace
                    .ensure_process_metadata(process_id, &self.process_names)?;
                self.trace.write_thread_metadata(process_id, thread_id)?;
                entry.insert(ThreadState::new(process_id, thread_id))
            }
        };

        if !state.current_stack.is_empty() && timestamp_us > state.last_sample_ts_us {
            self.trace.write_flow_pair(
                process_id,
                thread_id,
                state.last_sample_ts_us,
                timestamp_us,
            )?;
        }

        self.trace.write_stack_transition(
            &self.interner.frames,
            state,
            timestamp_us,
            &self.interner.sample_buf,
            status,
        )?;

        state.last_sample_ts_us = timestamp_us;

        self.sample_count = self.sample_count.saturating_add(1);
        Ok(())
    }

    fn snapshot(&mut self, output: &str) -> io::Result<()> {
        if self.sample_count == 0 {
            return Ok(());
        }

        self.trace.writer.flush()?;
        std::fs::copy(&self.output_path, output)?;

        let mut file = std::fs::OpenOptions::new().append(true).open(output)?;
        self.write_closing_events(&mut file)?;
        file.flush()
    }

    fn finish(mut self: Box<Self>, output: &str) -> io::Result<()> {
        if self.sample_count == 0 {
            remove_file_quiet(&self.output_path);
            return Ok(());
        }

        self.collect_sorted_thread_ids();

        // Close all open B events with matching E events so Perfetto
        // doesn't show broken unclosed spans.
        for &thread_key in &self.thread_ids_scratch {
            let state = &self.threads[&thread_key];
            if state.current_stack.is_empty() {
                continue;
            }
            let end_ts = state
                .last_sample_ts_us
                .saturating_add(self.sample_interval_us);
            for _ in (0..state.current_stack.len()).rev() {
                self.trace
                    .write_frame_end(state.process_id, state.thread_id, end_ts)?;
            }
        }

        self.trace.writer.write_all(b"]}")?;
        self.trace.writer.flush()?;

        eprintln!("Chrome trace profile written to {output}");
        eprintln!("Open at: https://ui.perfetto.dev/");

        Ok(())
    }

    fn set_process_name(&mut self, process_id: i32, process_name: &str) {
        super::utils::insert_process_name(&mut self.process_names, process_id, process_name);
    }

    fn set_opcode_labels(&mut self, opcode_labels: Option<OpcodeLabels>) {
        self.opcode_labels = opcode_labels;
    }

    fn sample_count(&self) -> u64 {
        self.sample_count
    }
}
