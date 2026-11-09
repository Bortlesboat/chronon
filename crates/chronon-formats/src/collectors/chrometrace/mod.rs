//! Streaming collector for compact Chrometrace protobuf traces.

mod proto;
mod writer;

use std::fs::File;
use std::io;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use chronon_model::ThreadStatus;
use chronon_model::{FrameList, FrameRef};
use lru::LruCache;
use rustc_hash::FxHashMap;

use super::capture::CaptureMetadata;
use super::frame_intern::{FrameInternTable, FrameMetadata, PythonFramePolicy};
use super::output_fs::{write_atomic, TemporaryFileGuard};
use super::prepared_replay::ReplayStrategy;
use super::thread_key::ThreadKey;
use super::{
    is_blocked_syscall_frame, Collector, FrameFilters, OpcodeLabels, PreparedStackId,
    ReplaySampleInfo, SampleRun,
};
use writer::{ThreadTrack, TraceWriter};

const MAX_INTERNED_FRAMES: usize = 4 * 1_024;
const MAX_PROCESS_NAMES: usize = 1_024;
const MAX_TRACKED_THREADS: usize = 1_024;

#[derive(Clone, Copy)]
enum FrameKind {
    Python,
    Native,
    State,
}

type FrameMeta = FrameMetadata<FrameKind>;

struct StackInterner {
    frames: FrameInternTable<FrameKind>,
    has_gil_frame: Option<u32>,
    waiting_for_gil_frame: Option<u32>,
    no_gil_frame: Option<u32>,
    sample: Vec<u32>,
    preprocessor: super::stacks::FramePreprocessor,
}

impl StackInterner {
    fn new() -> Self {
        Self {
            frames: FrameInternTable::new(
                FrameKind::Python,
                FrameKind::Native,
                PythonFramePolicy {
                    drop_synthetic_file: false,
                },
            ),
            has_gil_frame: None,
            waiting_for_gil_frame: None,
            no_gil_frame: None,
            sample: Vec::with_capacity(64),
            preprocessor: super::stacks::FramePreprocessor::default(),
        }
    }

    fn intern<'a>(
        &mut self,
        frames: impl Iterator<Item = FrameRef<'a>>,
        filters: FrameFilters,
    ) -> io::Result<()> {
        self.sample.clear();
        for frame in frames {
            if self.preprocessor.skip_frame(filters, &frame) {
                continue;
            }
            self.sample.push(self.frames.intern_ref(frame)?);
        }
        Ok(())
    }

    fn append_thread_state(&mut self, status: ThreadStatus) -> io::Result<()> {
        if self.sample.is_empty() {
            return Ok(());
        }

        let last_is_syscall = self.sample.last().is_some_and(|index| {
            let frame = &self.frames.frames()[*index as usize];
            is_blocked_syscall_frame(&frame.name, frame.file.as_deref())
        });
        let syscall_leaf = if last_is_syscall {
            self.sample.pop()
        } else {
            None
        };

        // State priority is HAS_GIL, GIL_REQUESTED, then NO_GIL. A blocked
        // syscall frame stays at the leaf after this synthetic state frame.
        let (state_slot, state_name) = if status.contains(ThreadStatus::HAS_GIL) {
            (&mut self.has_gil_frame, "<HAS GIL>")
        } else if status.contains(ThreadStatus::GIL_REQUESTED) {
            (&mut self.waiting_for_gil_frame, "<WAITING FOR GIL>")
        } else {
            (&mut self.no_gil_frame, "<NO GIL>")
        };
        let state_frame = match *state_slot {
            Some(index) => index,
            None => {
                let index = self.frames.push_uncached(FrameMeta {
                    name: Rc::from(state_name),
                    file: None,
                    module: None,
                    file_basename_start: 0,
                    module_basename_start: 0,
                    line: None,
                    col: None,
                    offset: None,
                    kind: FrameKind::State,
                })?;
                *state_slot = Some(index);
                index
            }
        };
        self.sample.push(state_frame);
        if let Some(syscall_leaf) = syscall_leaf {
            self.sample.push(syscall_leaf);
        }
        Ok(())
    }
}

/// Collector that streams Chrometrace protobuf packets to disk.
///
/// Packets stream to a temporary sidecar for the whole run; [`finish`](Collector::finish)
/// renames it onto the destination, so a failed or dropped run never leaves a
/// truncated trace at the destination name.
///
/// Thread and process-name caches each retain 1,024 entries. Evicting a thread
/// closes its open stack. After the frame table grows past 4,096 entries, all
/// open tracks are closed and Perfetto incremental interning state is reset.
/// Empty or fully filtered stacks close an existing track but do not create a
/// new one. An empty snapshot or finish leaves its destination unchanged.
pub struct ChrometraceCollector {
    sample_interval_us: u64,
    sample_count: u64,
    process_intervals_us: FxHashMap<i32, u64>,
    stacks: StackInterner,
    trace: TraceWriter,
    threads: LruCache<ThreadKey, ThreadTrack>,
    filters: FrameFilters,
    opcode_labels: Option<OpcodeLabels>,
    process_names: LruCache<i32, String>,
    thread_names: LruCache<ThreadKey, String>,
    capture_metadata: CaptureMetadata,
    capture_metadata_written: bool,
    /// Whether prepared replay interns frames at collection, like `collect`.
    replay_interns_like_collect: bool,
    guard: TemporaryFileGuard,
}

impl ChrometraceCollector {
    /// Create a Chrometrace collector.
    ///
    /// # Errors
    /// Returns an I/O error if the output cannot be created or initialized.
    pub fn new(
        output: impl Into<PathBuf>,
        start_timestamp_us: u64,
        sample_interval_us: super::SampleInterval,
    ) -> io::Result<Self> {
        let (guard, file) = TemporaryFileGuard::create_file(&output.into(), "chrometrace.tmp")?;
        let trace = TraceWriter::new(file, start_timestamp_us)?;
        let thread_capacity = NonZeroUsize::new(MAX_TRACKED_THREADS)
            .ok_or_else(|| io::Error::other("thread cache capacity must be nonzero"))?;
        let process_name_capacity = NonZeroUsize::new(MAX_PROCESS_NAMES)
            .ok_or_else(|| io::Error::other("process name cache capacity must be nonzero"))?;

        Ok(Self {
            sample_interval_us: super::effective_sample_interval_us(sample_interval_us),
            sample_count: 0,
            process_intervals_us: FxHashMap::default(),
            stacks: StackInterner::new(),
            trace,
            threads: LruCache::new(thread_capacity),
            filters: FrameFilters::default(),
            opcode_labels: None,
            process_names: LruCache::new(process_name_capacity),
            thread_names: LruCache::new(thread_capacity),
            capture_metadata: CaptureMetadata::default(),
            capture_metadata_written: false,
            replay_interns_like_collect: false,
            guard,
        })
    }

    super::frame_filter_builders!(opcodes);

    /// Show full file paths instead of basenames.
    #[must_use]
    pub fn with_full_filenames(mut self, enabled: bool) -> Self {
        self.trace.set_full_filenames(enabled);
        self
    }

    /// Make prepared replay produce the same output as [`Collector::collect`].
    ///
    /// Frames are then interned when a stack is first collected, and a full
    /// frame table resets at the same sample as it does through `collect`.
    /// Without this, prepared stacks are interned when prepared and the frame
    /// table never resets.
    #[must_use]
    pub fn with_replay_interning_like_collect(mut self) -> Self {
        self.replay_interns_like_collect = true;
        self
    }

    /// Clear interned frames once the table is full.
    ///
    /// Returns whether previously interned frame IDs were invalidated.
    fn reset_interning_if_full(
        &mut self,
        incoming: ThreadKey,
        timestamp_us: u64,
    ) -> io::Result<bool> {
        if self.stacks.frames.frames().len() <= MAX_INTERNED_FRAMES {
            return Ok(false);
        }

        for (key, track) in self.threads.iter_mut() {
            let end_timestamp_us = if *key == incoming {
                track.sample_end_timestamp(timestamp_us)
            } else {
                track.end_timestamp()
            };
            self.trace.reset_track(track, end_timestamp_us)?;
        }
        self.trace.reset_incremental_state()?;
        self.stacks = StackInterner::new();
        Ok(true)
    }

    fn process_frame_list(&mut self, frame_list: &FrameList) -> io::Result<()> {
        match self.opcode_labels.as_ref() {
            Some(labels) => self.stacks.intern(
                labels.expand_flamegraph(frame_list.iter_all_flamegraph_order()),
                self.filters,
            ),
            None => self
                .stacks
                .intern(frame_list.iter_all_flamegraph_order(), self.filters),
        }
    }

    /// Emit one filtered sample and update its thread-state intervals.
    fn record_processed_sample(
        &mut self,
        process_id: i32,
        thread_id: u64,
        timestamp_us: u64,
        status: ThreadStatus,
    ) -> io::Result<()> {
        if !self.capture_metadata_written {
            self.trace.write_capture_metadata(&self.capture_metadata)?;
            self.capture_metadata_written = true;
        }

        let key = ThreadKey::new(process_id, thread_id);
        let sample_interval_us = self
            .process_intervals_us
            .get(&process_id)
            .copied()
            .unwrap_or(self.sample_interval_us);
        if self.stacks.sample.is_empty() {
            // A filtered sample still ends the visible stack. This keeps the
            // gap from being charged to the previous stack.
            if let Some(track) = self.threads.get_mut(&key) {
                if track.has_open_stack() {
                    self.trace.record_stack(
                        self.stacks.frames.frames(),
                        track,
                        timestamp_us,
                        sample_interval_us,
                        &[],
                        status,
                    )?;
                }
            }
            return Ok(());
        }

        if let Some(track) = self.threads.get_mut(&key) {
            let _ = self.thread_names.get(&key);
            self.trace.record_stack(
                self.stacks.frames.frames(),
                track,
                timestamp_us,
                sample_interval_us,
                &self.stacks.sample,
                status,
            )?;
            self.sample_count = self.sample_count.saturating_add(1);
            return Ok(());
        }

        if self.threads.len() == MAX_TRACKED_THREADS {
            let Some((_, track)) = self.threads.pop_lru() else {
                return Err(io::Error::other("full thread cache is empty"));
            };
            // Emit the end events before the LRU track is discarded.
            self.trace.close_track(&track)?;
        }
        let mut track = self.trace.describe_thread(
            process_id,
            thread_id,
            self.process_names.get(&process_id).map(String::as_str),
            timestamp_us,
            self.thread_names
                .get(&key)
                .map(String::as_str)
                .or_else(|| self.capture_metadata.thread_name(process_id, thread_id))
                .filter(|name| !name.is_empty()),
        )?;
        self.trace.record_stack(
            self.stacks.frames.frames(),
            &mut track,
            timestamp_us,
            sample_interval_us,
            &self.stacks.sample,
            status,
        )?;
        self.threads.put(key, track);
        self.sample_count = self.sample_count.saturating_add(1);
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct PreparedChrometraceState {
    /// Interned frame IDs for each stack since the last interning reset.
    ///
    /// Used only when prepared replay interns like `collect`.
    interned: FxHashMap<PreparedStackId, Box<[u32]>>,
    sample_key: Option<(PreparedStackId, ThreadStatus)>,
}

/// A stack prepared for Chrometrace replay.
pub(super) enum PreparedChrometraceStack {
    /// Frame IDs interned when the stack was prepared.
    Interned(Box<[u32]>),
    /// Frames interned when first collected after each interning reset.
    Frames(FrameList),
}

impl ReplayStrategy for ChrometraceCollector {
    type State = PreparedChrometraceState;
    type Stack = PreparedChrometraceStack;
    type Batch = Vec<ReplaySampleInfo>;
    type Error = io::Error;

    fn prepare_stack(
        &mut self,
        state: &mut Self::State,
        frame_list: &FrameList,
    ) -> io::Result<Option<Self::Stack>> {
        if self.replay_interns_like_collect {
            return Ok(Some(PreparedChrometraceStack::Frames(frame_list.clone())));
        }
        // Perf replay interns eagerly and never resets the frame table, so
        // the table grows without bound in long perf sessions. This is kept
        // as-is so perf output is unchanged.
        self.process_frame_list(frame_list)?;
        state.sample_key = None;
        Ok(Some(PreparedChrometraceStack::Interned(
            self.stacks.sample.clone().into_boxed_slice(),
        )))
    }

    fn collect_stack(
        &mut self,
        state: &mut Self::State,
        process_id: i32,
        thread_id: u64,
        stack_id: PreparedStackId,
        stack: &Self::Stack,
        samples: &Self::Batch,
    ) -> io::Result<()> {
        let key = ThreadKey::new(process_id, thread_id);
        for sample in samples {
            if matches!(stack, PreparedChrometraceStack::Frames(_))
                && self.reset_interning_if_full(key, sample.timestamp_us)?
            {
                state.interned.clear();
                state.sample_key = None;
            }
            let sample_key = (stack_id, sample.status);
            if state.sample_key != Some(sample_key) {
                match stack {
                    PreparedChrometraceStack::Interned(interned) => {
                        self.stacks.sample.clear();
                        self.stacks.sample.extend_from_slice(interned);
                    }
                    PreparedChrometraceStack::Frames(frames) => {
                        if let Some(interned) = state.interned.get(&stack_id) {
                            self.stacks.sample.clear();
                            self.stacks.sample.extend_from_slice(interned);
                        } else {
                            self.process_frame_list(frames)?;
                            state
                                .interned
                                .insert(stack_id, self.stacks.sample.clone().into_boxed_slice());
                        }
                    }
                }
                self.stacks.append_thread_state(sample.status)?;
                state.sample_key = Some(sample_key);
            }
            self.record_processed_sample(
                process_id,
                thread_id,
                sample.timestamp_us,
                sample.status,
            )?;
        }
        Ok(())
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
        let key = ThreadKey::new(process_id, thread_id);
        self.reset_interning_if_full(key, timestamp_us)?;
        self.process_frame_list(frame_list)?;
        self.stacks.append_thread_state(status)?;
        self.record_processed_sample(process_id, thread_id, timestamp_us, status)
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
        let interval = self
            .process_intervals_us
            .get(&process_id)
            .copied()
            .unwrap_or(self.sample_interval_us);
        if run
            .last_timestamp_us
            .saturating_sub(run.first_timestamp_us)
            .div_ceil(run.count - 1)
            > interval.saturating_mul(2)
        {
            for index in 1..run.count {
                self.record_processed_sample(
                    process_id,
                    thread_id,
                    run.timestamp_at(index),
                    run.status,
                )?;
            }
            return Ok(());
        }
        let track = self
            .threads
            .get_mut(&ThreadKey::new(process_id, thread_id))
            .ok_or_else(|| io::Error::other("Chrome Trace run has no thread"))?;
        track.advance_to(run.timestamp_at(run.count - 1));
        self.sample_count = self.sample_count.saturating_add(run.count - 1);
        Ok(())
    }

    fn snapshot(&mut self, output: &str) -> io::Result<()> {
        if self.sample_count == 0 {
            return Ok(());
        }

        // Add synthetic end events to the copy only. The live track stacks stay
        // open so later samples can continue them.
        self.trace.flush()?;
        write_atomic(
            Path::new(output),
            "snap.tmp",
            writer::OUTPUT_BUFFER_SIZE,
            |writer| {
                let mut input = File::open(self.guard.path())?;
                io::copy(&mut input, writer)?;
                self.trace
                    .append_snapshot_end(writer, self.threads.iter().map(|(_, track)| track))
            },
        )
    }

    fn finish(mut self: Box<Self>) -> io::Result<()> {
        if self.sample_count == 0 {
            return Ok(());
        }

        for (_, track) in self.threads.iter() {
            self.trace.close_track(track)?;
        }
        self.trace.flush()?;

        let Self { guard, .. } = *self;
        guard.persist()
    }

    fn set_sample_interval_ns(&mut self, interval: f64) {
        if interval.is_finite() && interval > 0.0 {
            self.sample_interval_us = (interval / 1_000.0).round().max(1.0) as u64;
        }
    }

    fn set_capture_metadata(&mut self, metadata: &CaptureMetadata) {
        self.process_intervals_us = metadata
            .process_intervals_ns()
            .into_iter()
            .map(|(pid, interval)| (pid, (interval / 1_000.0).round().max(1.0) as u64))
            .collect();
        self.capture_metadata = metadata.clone();
        self.capture_metadata_written = false;
        self.process_names.clear();
        self.thread_names.clear();
        for process in &metadata.processes {
            let Ok(process_id) = i32::try_from(process.pid) else {
                continue;
            };
            let Some(process_name) = process.name.as_deref().map(str::trim) else {
                continue;
            };
            if !process_name.is_empty() {
                self.process_names.put(process_id, process_name.to_owned());
            }
        }
    }

    fn set_opcode_labels(&mut self, opcode_labels: Option<OpcodeLabels>) {
        self.opcode_labels = opcode_labels;
    }

    fn set_thread_name(&mut self, pid: i32, tid: u64, name: &str) -> io::Result<()> {
        let key = ThreadKey::new(pid, tid);
        if self.thread_names.peek(&key).map(String::as_str) == Some(name) {
            return Ok(());
        }
        if let Some(track) = self.threads.peek(&key) {
            self.trace.write_thread_descriptor(
                pid,
                tid,
                track,
                (!name.is_empty()).then_some(name),
            )?;
        }
        self.thread_names.put(key, name.to_owned());
        Ok(())
    }

    fn sample_count(&self) -> u64 {
        self.sample_count
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collectors::PreparedReplay;
    use chronon_model::{
        FrameInfo, HybridFrame, LocationInfo, NativeFrame, NativeFrameResolution, NativeSymbol,
        SourceLocation,
    };
    use perfetto_protos::trace::Trace;
    use perfetto_protos::trace_packet::trace_packet;
    use perfetto_protos::track_event::track_event::Type;
    use protobuf::Message;
    use std::collections::HashSet;
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;

    fn frame_list(file: &str, name: &str) -> FrameList {
        FrameList::owned(vec![FrameInfo {
            file_name: file.into(),
            location: LocationInfo::default(),
            func_name: name.into(),
            opcode: None,
            entry_frame: Default::default(),
            basename_start: 0,
        }])
    }

    #[test]
    fn measured_intervals_preserve_timestamps_in_snapshots_and_final_output() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("final.pftrace");
        let snapshot = dir.path().join("snapshot.pftrace");
        let mut collector = ChrometraceCollector::new(&output, 1_000_000, None).unwrap();
        #[cfg(unix)]
        let inode = std::fs::metadata(collector.guard.path()).unwrap().ino();
        let frames = frame_list("test.py", "work");
        for (index, interval) in [2_500.0, 5_000.0].into_iter().enumerate() {
            collector.set_sample_interval_ns(interval);
            let timestamp = 2_000_000 + index as u64 * 1_000_000;
            collector
                .collect(1, 1, timestamp, &frames, ThreadStatus::empty())
                .unwrap();
            collector.snapshot(snapshot.to_str().unwrap()).unwrap();
            let trace = Trace::parse_from_bytes(&std::fs::read(&snapshot).unwrap()).unwrap();
            let mut clocks = trace
                .packet
                .iter()
                .filter(|packet| packet.has_clock_snapshot());
            let clock = clocks.next().unwrap().clock_snapshot();
            assert!(clocks.next().is_none());
            assert_eq!(clock.clocks[0].unit_multiplier_ns(), 0);
            assert_eq!(clock.clocks[1].timestamp(), 1_000_000_000);
            let starts: Vec<_> = trace
                .packet
                .iter()
                .filter(|packet| {
                    packet.has_track_event()
                        && packet.track_event().type_()
                            == perfetto_protos::track_event::track_event::Type::TYPE_SLICE_BEGIN
                })
                .map(|packet| packet.timestamp())
                .collect();
            assert!(starts.contains(&((timestamp - 1_000_000) * 1_000)));
            assert_eq!(
                trace.packet.iter().map(|packet| packet.timestamp()).max(),
                Some((timestamp - 1_000_000 + (interval / 1_000.0).round() as u64) * 1_000)
            );
        }
        Box::new(collector).finish().unwrap();
        #[cfg(unix)]
        assert_eq!(std::fs::metadata(&output).unwrap().ino(), inode);
        assert_eq!(
            std::fs::read(output).unwrap(),
            std::fs::read(snapshot).unwrap()
        );
    }

    #[test]
    fn compact_runs_preserve_dense_and_sparse_sample_timestamps() {
        let dir = tempfile::tempdir().unwrap();
        let frames = frame_list("test.py", "work");
        for last_timestamp_us in [120, 301] {
            let run = SampleRun {
                first_timestamp_us: 100,
                last_timestamp_us,
                count: 3,
                status: ThreadStatus::HAS_GIL,
            };
            let mut outputs = Vec::new();
            for compact in [false, true] {
                let output = dir
                    .path()
                    .join(format!("{last_timestamp_us}-{compact}.pftrace"));
                let mut collector = ChrometraceCollector::new(&output, 0, None).unwrap();
                collector.set_sample_interval_ns(10_000.0);
                if compact {
                    collector.collect_run(1, 1, run, &frames).unwrap();
                } else {
                    for index in 0..run.count {
                        collector
                            .collect(1, 1, run.timestamp_at(index), &frames, run.status)
                            .unwrap();
                    }
                }
                Box::new(collector).finish().unwrap();
                outputs.push(std::fs::read(output).unwrap());
            }
            assert_eq!(outputs[0], outputs[1]);
        }
    }

    fn native_stack(name: &str, is_python_runtime: bool) -> FrameList {
        let frame = NativeFrame {
            pc: 0x1234,
            resolution: NativeFrameResolution::Symbol(
                NativeSymbol::new(name, SourceLocation::default(), "libexample.so", 0).into(),
            ),
            is_python_runtime,
            kind: Default::default(),
        };
        FrameList::from_hybrid(vec![HybridFrame::Native(frame)])
    }

    fn render_trace(path: &Path, prepared: bool) -> Vec<u8> {
        let user_stack = native_stack("work", false)
            .with_leaf_frame(FrameInfo::synthetic("syscall: read(/tmp/input)"));
        let filtered_stack = native_stack("runtime", true);
        let empty = FrameList::default();
        let samples = [
            (
                100,
                &user_stack,
                ThreadStatus::ON_CPU | ThreadStatus::HAS_GIL,
            ),
            (200, &filtered_stack, ThreadStatus::ON_CPU),
            (300, &user_stack, ThreadStatus::ON_CPU),
            (400, &empty, ThreadStatus::ON_CPU),
            (500, &user_stack, ThreadStatus::ON_CPU),
        ];
        let mut collector = ChrometraceCollector::new(path, 0, std::num::NonZeroU64::new(100))
            .unwrap()
            .with_filters(FrameFilters {
                python_runtime: true,
                ..Default::default()
            });

        if prepared {
            let mut replay = PreparedReplay::from(collector);
            let user = replay.prepare_stack(&user_stack).unwrap().unwrap();
            let first = replay
                .prepare_sample(1, 2, samples[0].0, samples[0].2)
                .unwrap()
                .unwrap();
            replay.collect_sample(user, first).unwrap();
            replay.flush().unwrap();

            let filtered = replay.prepare_stack(&filtered_stack).unwrap().unwrap();
            let second = replay
                .prepare_sample(1, 2, samples[1].0, samples[1].2)
                .unwrap()
                .unwrap();
            replay.collect_sample(filtered, second).unwrap();
            replay.flush().unwrap();

            let third = replay
                .prepare_sample(1, 2, samples[2].0, samples[2].2)
                .unwrap()
                .unwrap();
            replay.collect_sample(user, third).unwrap();
            replay.flush().unwrap();
            let empty = replay.prepare_stack(&empty).unwrap().unwrap();
            for (timestamp, stack) in [(400, empty), (500, user)] {
                let sample = replay
                    .prepare_sample(1, 2, timestamp, ThreadStatus::ON_CPU)
                    .unwrap()
                    .unwrap();
                replay.collect_sample(stack, sample).unwrap();
                replay.flush().unwrap();
            }
            replay.finish().unwrap();
        } else {
            for (timestamp, frames, status) in samples {
                collector.collect(1, 2, timestamp, frames, status).unwrap();
            }
            Box::new(collector).finish().unwrap();
        }

        std::fs::read(path).unwrap()
    }

    #[test]
    fn syscall_frame_remains_the_leaf_after_gil_state() {
        // GIVEN
        let stack = FrameList::owned(vec![FrameInfo::synthetic("<module>")])
            .with_leaf_frame(FrameInfo::synthetic("syscall: read(/tmp/input)"));
        let mut interner = StackInterner::new();

        // WHEN
        interner
            .intern(stack.iter_all_flamegraph_order(), FrameFilters::default())
            .expect("intern stack");
        interner
            .append_thread_state(ThreadStatus::empty())
            .expect("append thread state");

        // THEN
        let names = interner
            .sample
            .iter()
            .map(|index| interner.frames.frames()[*index as usize].name.as_ref())
            .collect::<Vec<_>>();
        assert_eq!(names, ["<module>", "<NO GIL>", "syscall: read(/tmp/input)"]);
    }

    #[test]
    fn prepared_replay_preserves_gil_state_and_filtered_gaps() {
        let temp = tempfile::tempdir().unwrap();
        let normal = render_trace(&temp.path().join("normal.pftrace"), false);
        let prepared = render_trace(&temp.path().join("prepared.pftrace"), true);

        assert_eq!(normal, prepared);
        let trace = Trace::parse_from_bytes(&prepared).unwrap();
        let names = trace
            .packet
            .iter()
            .filter_map(|packet| packet.interned_data.as_ref())
            .flat_map(|data| &data.event_names)
            .filter_map(|event| event.name.as_deref())
            .collect::<HashSet<_>>();
        assert!(names.contains("<HAS GIL>"));
        assert!(names.contains("<NO GIL>"));
    }

    #[test]
    fn chrometrace_emits_the_syscall_frame_name() {
        let temp = tempfile::tempdir().unwrap();
        let trace =
            Trace::parse_from_bytes(&render_trace(&temp.path().join("syscall.pftrace"), false))
                .unwrap();
        let syscall_names = trace
            .packet
            .iter()
            .filter_map(|packet| packet.interned_data.as_ref())
            .flat_map(|data| &data.event_names)
            .filter(|event| event.name.as_deref() == Some("syscall: read(/tmp/input)"))
            .count();

        assert_eq!(syscall_names, 1);
    }

    #[test]
    fn thread_state_is_capped_under_churn() {
        // GIVEN
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut collector = ChrometraceCollector::new(file.path(), 0, None).unwrap();
        let frames = frame_list("f.py", "f");

        // WHEN
        for thread_id in 1..=(MAX_TRACKED_THREADS as u64 + 32) {
            collector
                .collect(1, thread_id, thread_id, &frames, ThreadStatus::empty())
                .unwrap();
            assert!(collector.threads.len() <= MAX_TRACKED_THREADS);
        }

        // THEN
        assert_eq!(collector.threads.len(), MAX_TRACKED_THREADS);
    }

    #[test]
    fn unique_frame_state_is_reclaimed() {
        // GIVEN
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut collector = ChrometraceCollector::new(file.path(), 0, None).unwrap();

        // WHEN
        for index in 0..10_000 {
            let name = format!("f{index}");
            collector
                .collect(
                    1,
                    1,
                    index,
                    &frame_list("f.py", &name),
                    ThreadStatus::empty(),
                )
                .unwrap();
        }
        let resident_frame_count = collector.stacks.frames.frames().len();
        Box::new(collector).finish().unwrap();

        // THEN
        assert!(resident_frame_count <= MAX_INTERNED_FRAMES);
        let mut output = File::open(file.path()).unwrap();
        let trace = Trace::parse_from_reader(&mut output).unwrap();
        let interned_names: HashSet<_> = trace
            .packet
            .iter()
            .filter_map(|packet| packet.interned_data.as_ref())
            .flat_map(|data| &data.event_names)
            .filter_map(|name| name.iid)
            .collect();
        let begin_events: Vec<_> = trace
            .packet
            .iter()
            .filter_map(|packet| match &packet.data {
                Some(trace_packet::Data::TrackEvent(event))
                    if event.type_() == Type::TYPE_SLICE_BEGIN =>
                {
                    Some(event)
                }
                _ => None,
            })
            .collect();

        assert!(!begin_events.is_empty());
        assert!(begin_events
            .iter()
            .all(|event| { event.has_name_iid() && interned_names.contains(&event.name_iid()) }));
    }

    #[test]
    fn prepared_replay_resets_full_frame_state_like_collect() {
        // GIVEN
        let temp = tempfile::tempdir().unwrap();
        let stacks: Vec<_> = (0..MAX_INTERNED_FRAMES + 100)
            .map(|index| frame_list("f.py", &format!("f{index}")))
            .collect();
        let render = |path: &Path, prepared: bool| {
            let collector = ChrometraceCollector::new(path, 0, None).unwrap();
            if prepared {
                let mut replay =
                    PreparedReplay::from(collector.with_replay_interning_like_collect());
                let ids: Vec<_> = stacks
                    .iter()
                    .map(|stack| replay.prepare_stack(stack).unwrap().unwrap())
                    .collect();
                for (timestamp, id) in ids.iter().chain(&ids).enumerate() {
                    let sample = replay
                        .prepare_sample(1, 1, timestamp as u64, ThreadStatus::empty())
                        .unwrap()
                        .unwrap();
                    replay.collect_sample(*id, sample).unwrap();
                }
                replay.finish().unwrap();
            } else {
                let mut collector = collector;
                for (timestamp, stack) in stacks.iter().chain(&stacks).enumerate() {
                    collector
                        .collect(1, 1, timestamp as u64, stack, ThreadStatus::empty())
                        .unwrap();
                }
                Box::new(collector).finish().unwrap();
            }
            std::fs::read(path).unwrap()
        };

        // WHEN
        let collected = render(&temp.path().join("collected.pftrace"), false);
        let prepared = render(&temp.path().join("prepared.pftrace"), true);

        // THEN
        assert!(collected == prepared);
    }

    #[test]
    fn filtered_thread_churn_does_not_consume_track_slots() {
        // GIVEN
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut collector = ChrometraceCollector::new(file.path(), 0, None)
            .unwrap()
            .with_filters(FrameFilters {
                importlib: true,
                ..Default::default()
            });
        collector
            .collect(
                1,
                1,
                1,
                &frame_list("user.py", "user"),
                ThreadStatus::empty(),
            )
            .unwrap();

        let filtered = frame_list("<frozen importlib._bootstrap>", "_find_and_load");

        // WHEN
        for thread_id in 2..=(MAX_TRACKED_THREADS as u64 + 32) {
            collector
                .collect(1, thread_id, thread_id, &filtered, ThreadStatus::empty())
                .unwrap();
        }

        // THEN
        assert_eq!(collector.threads.len(), 1);
        assert!(collector.threads.contains(&ThreadKey::new(1, 1)));
    }

    #[test]
    fn process_name_state_evicts_least_recently_used_entries() {
        // GIVEN
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut collector = ChrometraceCollector::new(file.path(), 0, None).unwrap();

        // WHEN
        let metadata = CaptureMetadata {
            processes: (0..=MAX_PROCESS_NAMES as u32)
                .map(|process_id| super::super::capture::ProcessCaptureInfo {
                    pid: process_id,
                    name: Some(format!("process-{process_id}")),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        collector.set_capture_metadata(&metadata);

        // THEN
        assert_eq!(collector.process_names.len(), MAX_PROCESS_NAMES);
        assert!(!collector.process_names.contains(&0));
        assert!(collector
            .process_names
            .contains(&(MAX_PROCESS_NAMES as i32)));
    }
}
