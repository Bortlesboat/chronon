//! Streaming collector for compact Chrometrace protobuf traces.

mod writer;

use std::fs::File;
use std::io;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use chronon_unwind::ThreadStatus;
use chronon_unwind::{FrameList, FrameRef};
use lru::LruCache;

use super::capture::CaptureMetadata;
use super::frame_intern::{FrameInternTable, FrameMetadata, PythonFramePolicy};
use super::utils::{write_atomic, TemporaryFileGuard, ThreadKey};
use super::{is_blocked_syscall_frame, Collector, FrameFilters, OpcodeLabels, SampleRun};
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
}

impl StackInterner {
    fn new() -> Self {
        Self {
            frames: FrameInternTable::new(
                FrameKind::Python,
                FrameKind::Native,
                PythonFramePolicy {
                    drop_synthetic_file: false,
                    full_path: false,
                },
            ),
            has_gil_frame: None,
            waiting_for_gil_frame: None,
            no_gil_frame: None,
            sample: Vec::with_capacity(64),
        }
    }

    fn intern<'a>(
        &mut self,
        frames: impl Iterator<Item = FrameRef<'a>>,
        status: ThreadStatus,
        filters: FrameFilters,
    ) -> io::Result<()> {
        self.sample.clear();
        for frame in frames.filter(|frame| !filters.skip_frame(frame)) {
            self.sample.push(self.frames.intern_ref(frame)?);
        }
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
pub struct ChrometraceCollector {
    sample_interval_us: u64,
    sample_count: u64,
    stacks: StackInterner,
    trace: TraceWriter,
    threads: LruCache<ThreadKey, ThreadTrack>,
    filters: FrameFilters,
    opcode_labels: Option<Rc<OpcodeLabels>>,
    process_names: LruCache<i32, String>,
    capture_metadata: CaptureMetadata,
    capture_metadata_written: bool,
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
            stacks: StackInterner::new(),
            trace,
            threads: LruCache::new(thread_capacity),
            filters: FrameFilters::default(),
            opcode_labels: None,
            process_names: LruCache::new(process_name_capacity),
            capture_metadata: CaptureMetadata::default(),
            capture_metadata_written: false,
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

    fn reset_interning_if_full(
        &mut self,
        incoming: ThreadKey,
        timestamp_us: u64,
    ) -> io::Result<()> {
        if self.stacks.frames.frames().len() <= MAX_INTERNED_FRAMES {
            return Ok(());
        }

        for (key, track) in self.threads.iter_mut() {
            let end_timestamp_us = if *key == incoming {
                timestamp_us.max(track.last_sample_us())
            } else {
                track
                    .last_sample_us()
                    .saturating_add(self.sample_interval_us)
            };
            self.trace.reset_track(track, end_timestamp_us)?;
        }
        self.trace.reset_incremental_state()?;
        self.stacks = StackInterner::new();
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
        if frame_list.is_empty() {
            return Ok(());
        }

        if !self.capture_metadata_written {
            self.trace.write_capture_metadata(&self.capture_metadata)?;
            self.capture_metadata_written = true;
        }

        let key = ThreadKey::new(process_id, thread_id);
        self.reset_interning_if_full(key, timestamp_us)?;
        match self.opcode_labels.as_deref() {
            Some(labels) => self.stacks.intern(
                labels.expand_flamegraph(frame_list.iter_all_flamegraph_order()),
                status,
                self.filters,
            )?,
            None => {
                self.stacks
                    .intern(frame_list.iter_all_flamegraph_order(), status, self.filters)?
            }
        }

        if self.stacks.sample.is_empty() {
            if let Some(track) = self.threads.get_mut(&key) {
                if track.has_open_stack() {
                    self.trace.record_stack(
                        self.stacks.frames.frames(),
                        track,
                        timestamp_us,
                        &[],
                        status,
                    )?;
                }
            }
            return Ok(());
        }

        if let Some(track) = self.threads.get_mut(&key) {
            self.trace.record_stack(
                self.stacks.frames.frames(),
                track,
                timestamp_us,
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
            self.trace.close_track(&track, self.sample_interval_us)?;
        }
        let mut track = self.trace.describe_thread(
            process_id,
            thread_id,
            self.process_names.get(&process_id).map(String::as_str),
        )?;
        self.trace.record_stack(
            self.stacks.frames.frames(),
            &mut track,
            timestamp_us,
            &self.stacks.sample,
            status,
        )?;
        self.threads.put(key, track);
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
        let track = self
            .threads
            .get_mut(&ThreadKey::new(process_id, thread_id))
            .ok_or_else(|| io::Error::other("Chrome Trace run has no thread"))?;
        track.advance_last_sample_us(run.last_timestamp_us);
        self.sample_count = self.sample_count.saturating_add(run.count - 1);
        Ok(())
    }

    fn snapshot(&mut self, output: &str) -> io::Result<()> {
        if self.sample_count == 0 {
            return Ok(());
        }

        self.trace.flush()?;
        write_atomic(
            Path::new(output),
            "snap.tmp",
            writer::OUTPUT_BUFFER_SIZE,
            |writer| {
                let mut input = File::open(self.guard.path())?;
                io::copy(&mut input, writer)?;
                self.trace.append_snapshot_end(
                    writer,
                    self.threads.iter().map(|(_, track)| track),
                    self.sample_interval_us,
                )
            },
        )
    }

    fn finish(mut self: Box<Self>, _output: &str) -> io::Result<()> {
        if self.sample_count == 0 {
            return Ok(());
        }

        for (_, track) in self.threads.iter() {
            self.trace.close_track(track, self.sample_interval_us)?;
        }
        self.trace.flush()?;

        let Self { guard, .. } = *self;
        guard.persist()
    }

    fn set_capture_metadata(&mut self, metadata: &CaptureMetadata) {
        self.capture_metadata = metadata.clone();
        self.capture_metadata_written = false;
        self.process_names.clear();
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
        self.opcode_labels = opcode_labels.map(Rc::new);
    }

    fn sample_count(&self) -> u64 {
        self.sample_count
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chronon_unwind::{FrameInfo, LocationInfo};
    use perfetto_protos::trace::Trace;
    use perfetto_protos::trace_packet::trace_packet;
    use perfetto_protos::track_event::track_event::Type;
    use protobuf::Message;
    use std::collections::HashSet;

    fn frame_list(file: &str, name: &str) -> FrameList {
        FrameList::owned(vec![FrameInfo {
            file_name: file.into(),
            location: LocationInfo::default(),
            func_name: name.into(),
            opcode: None,
            is_entry: false,
            basename_start: 0,
        }])
    }

    #[test]
    fn syscall_frame_remains_the_leaf_after_gil_state() {
        // GIVEN
        let stack = FrameList::owned(vec![FrameInfo::synthetic("<module>")])
            .with_leaf_frame(FrameInfo::synthetic("syscall: read(/tmp/input)"));
        let mut interner = StackInterner::new();

        // WHEN
        interner
            .intern(
                stack.iter_all_flamegraph_order(),
                ThreadStatus::empty(),
                FrameFilters::default(),
            )
            .expect("intern stack");

        // THEN
        let names = interner
            .sample
            .iter()
            .map(|index| interner.frames.frames()[*index as usize].name.as_ref())
            .collect::<Vec<_>>();
        assert_eq!(names, ["<module>", "<NO GIL>", "syscall: read(/tmp/input)"]);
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
        Box::new(collector).finish("").unwrap();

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
    fn filtered_thread_churn_does_not_consume_track_slots() {
        // GIVEN
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut collector = ChrometraceCollector::new(file.path(), 0, None)
            .unwrap()
            .with_hide_importlib(true);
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
