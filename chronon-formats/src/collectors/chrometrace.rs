//! Collector for Chrome Trace Event JSON output.

use std::collections::hash_map::Entry;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::PathBuf;
use std::rc::Rc;

use rustc_hash::{FxHashMap, FxHashSet};

use chronon_unwind::ThreadStatus;
use chronon_unwind::{FrameList, FrameRef};

use std::path::Path;

use super::capture::{CaptureMetadata, ProcessNames};
use super::frame_intern::{FrameInternTable, FrameMetadata, PythonFramePolicy};
use super::utils::{
    write_capture_metadata_json, write_escaped_json, Separator, TemporaryFileGuard, ThreadKey,
};
use super::FrameFilters;
use super::{is_blocked_syscall_frame, Collector, OpcodeLabels, SampleRun};

const OUTPUT_BUF_CAPACITY: usize = 256 * 1024;
const THREAD_IDS_SCRATCH_CAPACITY: usize = 64;

#[derive(Clone, Copy)]
enum FrameKind {
    Python,
    Native,
    State,
}

type FrameMeta = FrameMetadata<FrameKind>;

struct FrameInterner {
    table: FrameInternTable<FrameKind>,
    has_gil_frame_idx: Option<u32>,
    waiting_gil_frame_idx: Option<u32>,
    no_gil_frame_idx: Option<u32>,
    /// Reused scratch storage for each incoming sample's canonicalized stack.
    sample_buf: Vec<u32>,
}

impl FrameInterner {
    fn new() -> Self {
        Self {
            // Chrometrace deliberately keeps synthetic filenames and emits
            // full Python paths regardless of its native full-path setting.
            table: FrameInternTable::new(
                FrameKind::Python,
                FrameKind::Native,
                PythonFramePolicy {
                    drop_synthetic_file: false,
                    full_path: true,
                },
            ),
            has_gil_frame_idx: None,
            waiting_gil_frame_idx: None,
            no_gil_frame_idx: None,
            sample_buf: Vec::with_capacity(64),
        }
    }

    fn frames(&self) -> &[FrameMeta] {
        self.table.frames()
    }

    fn get_or_create_gil_state_frame(&mut self, status: ThreadStatus) -> io::Result<u32> {
        let (frame_idx, name) = if status.contains(ThreadStatus::HAS_GIL) {
            (&mut self.has_gil_frame_idx, "<HAS GIL>")
        } else if status.contains(ThreadStatus::GIL_REQUESTED) {
            (&mut self.waiting_gil_frame_idx, "<WAITING FOR GIL>")
        } else {
            (&mut self.no_gil_frame_idx, "<NO GIL>")
        };
        if let Some(idx) = *frame_idx {
            return Ok(idx);
        }

        let idx = self.table.push_uncached(FrameMeta {
            name: Rc::from(name),
            file: None,
            module: None,
            file_basename_start: 0,
            module_basename_start: 0,
            line: None,
            col: None,
            offset: None,
            kind: FrameKind::State,
        })?;

        *frame_idx = Some(idx);
        Ok(idx)
    }

    fn process_frames<'a>(
        &mut self,
        frames: impl Iterator<Item = FrameRef<'a>>,
        status: ThreadStatus,
        filters: FrameFilters,
    ) -> io::Result<()> {
        self.sample_buf.clear();

        for frame_ref in frames {
            if filters.skip_frame(&frame_ref) {
                continue;
            }
            let idx = self.table.intern_ref(frame_ref)?;
            self.sample_buf.push(idx);
        }

        // Skip the GIL-state push when nothing survived filtering — the
        // caller closes any open stack and advances the timestamp instead.
        if self.sample_buf.is_empty() {
            return Ok(());
        }
        let last_is_syscall = self.sample_buf.last().is_some_and(|index| {
            let frame = &self.table.frames()[*index as usize];
            is_blocked_syscall_frame(&frame.name, frame.file.as_deref())
        });
        let syscall_leaf = if last_is_syscall {
            self.sample_buf.pop()
        } else {
            None
        };
        let gil_state_idx = self.get_or_create_gil_state_frame(status)?;
        self.sample_buf.push(gil_state_idx);
        if let Some(syscall_leaf) = syscall_leaf {
            self.sample_buf.push(syscall_leaf);
        }
        Ok(())
    }
}

struct TraceWriter {
    writer: BufWriter<File>,
    events: Separator,
    next_flow_id: u64,
    seen_processes: FxHashSet<i32>,
    full_filenames: bool,
}

impl TraceWriter {
    fn new(writer: BufWriter<File>) -> Self {
        Self {
            writer,
            events: Separator::default(),
            next_flow_id: 1,
            seen_processes: FxHashSet::default(),
            full_filenames: false,
        }
    }

    #[inline]
    fn begin_event(&mut self) -> io::Result<()> {
        self.events.next(&mut self.writer)
    }

    fn ensure_process_metadata(
        &mut self,
        process_id: i32,
        process_names: &ProcessNames,
    ) -> io::Result<()> {
        if !self.seen_processes.insert(process_id) {
            return Ok(());
        }

        self.begin_event()?;
        if let Some(name) = process_names.get(process_id) {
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
        let sort_index = if thread_id == u64::from(process_id as u32) {
            0
        } else {
            thread_id
        };
        write!(
            self.writer,
            r#"{{"name":"thread_sort_index","ph":"M","pid":{},"tid":{},"args":{{"sort_index":{}}}}}"#,
            process_id, thread_id, sort_index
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

        let mut args = Separator::default();

        if let Some(file) = &frame.file {
            args.next(&mut self.writer)?;
            let display = if self.full_filenames {
                file.as_ref()
            } else {
                &file[frame.file_basename_start..]
            };
            write!(self.writer, r#""file":""#)?;
            write_escaped_json(&mut self.writer, display)?;
            write!(self.writer, r#"""#)?;
        }

        if let Some(line) = frame.line {
            args.next(&mut self.writer)?;
            write!(self.writer, r#""line":{line}"#)?;
        }

        if let Some(col) = frame.col {
            args.next(&mut self.writer)?;
            write!(self.writer, r#""col":{col}"#)?;
        }

        if let Some(module) = &frame.module {
            args.next(&mut self.writer)?;
            let display = if self.full_filenames {
                module.as_ref()
            } else {
                &module[frame.module_basename_start..]
            };
            write!(self.writer, r#""module":""#)?;
            write_escaped_json(&mut self.writer, display)?;
            write!(self.writer, r#"""#)?;
        }

        if let Some(offset) = frame.offset {
            args.next(&mut self.writer)?;
            write!(self.writer, r#""offset":{offset}"#)?;
        }

        args.next(&mut self.writer)?;
        write!(
            self.writer,
            r#""has_gil":{},"gil_requested":{},"on_cpu":{},"has_exception":{}"#,
            u8::from(status.contains(ThreadStatus::HAS_GIL)),
            u8::from(status.contains(ThreadStatus::GIL_REQUESTED)),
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
/// Invariant: this collector must never assemble the full trace JSON in memory.
/// It streams events to a temporary sidecar for the whole run and renames that
/// sidecar onto the destination only once [`finish`](Collector::finish)
/// completes, so a failed or dropped run never leaves a truncated file at the
/// destination name.
pub struct ChrometraceCollector {
    sample_interval_us: u64,
    sample_count: u64,

    interner: FrameInterner,
    trace: TraceWriter,
    threads: FxHashMap<ThreadKey, ThreadState>,
    thread_ids_scratch: Vec<ThreadKey>,
    filters: FrameFilters,
    opcode_labels: Option<Rc<OpcodeLabels>>,
    guard: TemporaryFileGuard,
    capture_metadata: CaptureMetadata,
    process_names: ProcessNames,
}

impl ChrometraceCollector {
    /// Create a new streaming Chrome Trace Event collector.
    ///
    /// # Errors
    /// Returns an I/O error if output file creation fails.
    pub fn new(
        output: impl Into<PathBuf>,
        sample_interval_us: super::SampleInterval,
    ) -> io::Result<Self> {
        // Stream to a temporary sidecar; `finish` renames it onto the
        // destination. No in-memory trace assembly.
        let (guard, file) = TemporaryFileGuard::create_file(&output.into(), "chrometrace.tmp")?;
        let mut writer = BufWriter::with_capacity(OUTPUT_BUF_CAPACITY, file);
        writer.write_all(br#"{"traceEvents":["#)?;

        let trace = TraceWriter::new(writer);

        Ok(Self {
            sample_interval_us: super::effective_sample_interval_us(sample_interval_us),
            sample_count: 0,
            interner: FrameInterner::new(),
            trace,
            threads: FxHashMap::default(),
            thread_ids_scratch: Vec::with_capacity(THREAD_IDS_SCRATCH_CAPACITY),
            filters: FrameFilters::default(),
            opcode_labels: None,
            guard,
            capture_metadata: CaptureMetadata::default(),
            process_names: ProcessNames::default(),
        })
    }

    super::frame_filter_builders!(opcodes);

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

    fn write_closing_events(
        threads: &FxHashMap<ThreadKey, ThreadState>,
        thread_ids: &[ThreadKey],
        sample_interval_us: u64,
        capture_metadata: &CaptureMetadata,
        writer: &mut impl Write,
    ) -> io::Result<()> {
        for &thread_key in thread_ids {
            let state = &threads[&thread_key];
            if state.current_stack.is_empty() {
                continue;
            }
            let end_ts = state.last_sample_ts_us.saturating_add(sample_interval_us);
            for _ in (0..state.current_stack.len()).rev() {
                writer.write_all(b",")?;
                write!(
                    writer,
                    r#"{{"ph":"E","pid":{},"tid":{},"ts":{}}}"#,
                    state.process_id, state.thread_id, end_ts
                )?;
            }
        }

        writer.write_all(b"]")?;
        if !capture_metadata.is_empty() {
            writer.write_all(br#","otherData":{"chrononCapture":"#)?;
            write_capture_metadata_json(writer, capture_metadata)?;
            writer.write_all(b"}")?;
        }
        writer.write_all(b"}")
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
                self.filters,
            )?;
        } else {
            self.interner.process_frames(
                frame_list.iter_all_flamegraph_order(),
                status,
                self.filters,
            )?;
        }

        // Create the thread record even when the sample is fully filtered so
        // the thread stays visible in Perfetto's swimlane.
        let thread_key = ThreadKey::new(process_id, thread_id);
        let state = match self.threads.entry(thread_key) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                self.trace
                    .ensure_process_metadata(process_id, &self.process_names)?;
                self.trace.write_thread_metadata(process_id, thread_id)?;
                entry.insert(ThreadState::new(process_id, thread_id))
            }
        };

        // Close any open frames at the gap timestamp so the next surviving
        // sample doesn't draw a flow-pair connector spanning the gap.
        if self.interner.sample_buf.is_empty() {
            if !state.current_stack.is_empty() {
                self.trace.write_stack_transition(
                    self.interner.frames(),
                    state,
                    timestamp_us,
                    &[],
                    status,
                )?;
            }
            state.last_sample_ts_us = timestamp_us;
            return Ok(());
        }

        if !state.current_stack.is_empty() && timestamp_us > state.last_sample_ts_us {
            self.trace.write_flow_pair(
                process_id,
                thread_id,
                state.last_sample_ts_us,
                timestamp_us,
            )?;
        }

        self.trace.write_stack_transition(
            self.interner.frames(),
            state,
            timestamp_us,
            &self.interner.sample_buf,
            status,
        )?;

        state.last_sample_ts_us = timestamp_us;

        self.sample_count = self.sample_count.saturating_add(1);
        Ok(())
    }

    fn collect_run(
        &mut self,
        process_id: i32,
        thread_id: u64,
        run: SampleRun,
        frame_list: &FrameList,
    ) -> io::Result<()> {
        if run.count == 0 {
            return Ok(());
        }
        let previous_count = self.sample_count;
        self.collect(
            process_id,
            thread_id,
            run.first_timestamp_us,
            frame_list,
            run.status,
        )?;
        if run.count == 1 || self.sample_count == previous_count {
            return Ok(());
        }
        let state = self
            .threads
            .get_mut(&ThreadKey::new(process_id, thread_id))
            .ok_or_else(|| io::Error::other("Chrome Trace run has no thread"))?;
        if !state.current_stack.is_empty() && run.last_timestamp_us > run.first_timestamp_us {
            self.trace.write_flow_pair(
                process_id,
                thread_id,
                run.first_timestamp_us,
                run.last_timestamp_us,
            )?;
        }
        state.last_sample_ts_us = run.last_timestamp_us;
        self.sample_count = self.sample_count.saturating_add(run.count - 1);
        Ok(())
    }

    fn snapshot(&mut self, output: &str) -> io::Result<()> {
        if self.sample_count == 0 {
            return Ok(());
        }

        self.trace.writer.flush()?;

        // Build the snapshot in its own sidecar and rename it into place, so a
        // failed snapshot never leaves a partial file at `output`.
        let (snap_guard, mut file) =
            TemporaryFileGuard::create_file(Path::new(output), "chrometrace.snap.tmp")?;

        let mut source = File::open(self.guard.path())?;
        io::copy(&mut source, &mut file)?;

        // Append the closing events to complete the snapshot.
        let mut snap_writer = BufWriter::with_capacity(OUTPUT_BUF_CAPACITY, file);
        self.collect_sorted_thread_ids();
        Self::write_closing_events(
            &self.threads,
            &self.thread_ids_scratch,
            self.sample_interval_us,
            &self.capture_metadata,
            &mut snap_writer,
        )?;
        snap_writer.flush()?;
        drop(snap_writer);

        snap_guard.persist()
    }

    fn finish(mut self: Box<Self>, _output: &str) -> io::Result<()> {
        if self.sample_count == 0 {
            return Ok(());
        }

        self.collect_sorted_thread_ids();
        Self::write_closing_events(
            &self.threads,
            &self.thread_ids_scratch,
            self.sample_interval_us,
            &self.capture_metadata,
            &mut self.trace.writer,
        )?;
        self.trace.writer.flush()?;

        // Move the guard out so `persist` can consume it; the rest of `self`
        // drops here.
        let Self { guard, .. } = *self;
        guard.persist()
    }

    fn set_capture_metadata(&mut self, metadata: &CaptureMetadata) {
        self.process_names = metadata.process_names();
        self.capture_metadata = metadata.clone();
    }

    fn set_opcode_labels(&mut self, opcode_labels: Option<OpcodeLabels>) {
        self.opcode_labels = opcode_labels.map(Rc::new);
    }

    fn sample_count(&self) -> u64 {
        self.sample_count
    }
}
#[cfg(test)]
mod tests {
    use chronon_unwind::{FrameInfo, FrameList};

    use super::{FrameFilters, FrameInterner, ThreadStatus};

    #[test]
    fn syscall_frame_remains_the_leaf_after_gil_state() {
        // GIVEN
        let stack = FrameList::owned(vec![FrameInfo::synthetic("<module>")])
            .with_leaf_frame(FrameInfo::synthetic("syscall: read(/tmp/input)"));
        let mut interner = FrameInterner::new();

        // WHEN
        interner
            .process_frames(
                stack.iter_all_flamegraph_order(),
                ThreadStatus::empty(),
                FrameFilters::default(),
            )
            .expect("intern stack");

        // THEN
        let names = interner
            .sample_buf
            .iter()
            .map(|index| interner.frames()[*index as usize].name.as_ref())
            .collect::<Vec<_>>();
        assert_eq!(names, ["<module>", "<NO GIL>", "syscall: read(/tmp/input)"]);
    }
}
