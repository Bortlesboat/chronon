//! Aggregating collector for local pprof files.
//!
//! The collector interns the visible leaf-to-root frame sequence and stores one
//! aggregate per distinct stack. Process IDs, thread IDs, and status bits are
//! intentionally absent from the pprof samples, so equal stacks from different
//! threads or processes share one aggregate. Sample selection happens upstream;
//! frame filtering happens before interning. [`PprofProfileKind`] names the
//! resulting measurement.
//!
//! Snapshots encode current state without draining it. Both snapshots and final
//! output are gzip-compressed and atomically replace their destination.

use std::io::{self, Write};
use std::num::NonZeroU64;
use std::path::Path;

use flate2::write::GzEncoder;
use flate2::Compression;

use chronon_model::{FrameList, ThreadStatus};

use super::super::PprofProfileKind;
use super::encode::{encode_pprof, ProfileData, ProfileStacks};
use super::frames::FrameInterner;
use super::stacks::{StackId, StackTable};
use super::units::{FrameId, Micros, Nanos};
use crate::collectors::output_fs::write_atomic;
use crate::collectors::prepared_replay::{ReplayBatch, ReplayStrategy};
use crate::collectors::{
    effective_sample_interval_us, Collector, FrameFilters, OpcodeLabels, PreparedStackId,
    ReplaySampleInfo, SampleRun,
};

const IO_BUF_CAPACITY: usize = 256 * 1024;

impl PprofProfileKind {
    fn sample_type(self) -> &'static str {
        match self {
            Self::Cpu => "cpu",
            Self::Wall => "wall",
            Self::Gil => "gil",
            Self::Exception => "exception",
        }
    }
}

/// Aggregated local pprof output written as a gzip-compressed protobuf.
///
/// Collection cost is proportional to stack depth. Repeated samples reuse interned
/// frames and stacks; the collector retains no per-sample history.
pub struct PprofCollector {
    output: String,
    profile_kind: PprofProfileKind,
    interner: FrameInterner,
    stack_buf: Vec<FrameId>,
    stacks: StackTable,
    /// Capture start in microseconds since the Unix epoch.
    start: Micros,
    /// Greatest timestamp accepted from a nonempty stack, in epoch microseconds.
    last_timestamp: Micros,
    sample_interval: Nanos,
    process_intervals_ns: rustc_hash::FxHashMap<i32, f64>,
    /// Exact accepted logical sample count, saturated only at `u64::MAX`.
    sample_count: u64,
    opcode_labels: Option<OpcodeLabels>,
}

impl PprofCollector {
    /// Create a local pprof collector bound to `output`.
    ///
    /// `start_timestamp_us` is microseconds since the Unix epoch. Each accepted
    /// logical sample contributes `sample_interval_us` to its stack weight. A
    /// missing interval uses 1,000 microseconds. Empty or fully filtered stacks
    /// do not contribute to the profile or its sample count.
    #[must_use]
    pub fn new(
        output: &str,
        start_timestamp_us: u64,
        sample_interval_us: Option<NonZeroU64>,
        profile_kind: PprofProfileKind,
    ) -> Self {
        let interval = Micros(effective_sample_interval_us(sample_interval_us)).as_nanos();
        let start = Micros(start_timestamp_us);
        Self {
            output: output.to_owned(),
            profile_kind,
            interner: FrameInterner::new(FrameFilters::default(), false),
            stack_buf: Vec::with_capacity(64),
            stacks: StackTable::new(),
            start,
            last_timestamp: start,
            sample_interval: interval,
            process_intervals_ns: Default::default(),
            sample_count: 0,
            opcode_labels: None,
        }
    }

    /// Set frame filters for subsequently collected stacks.
    #[must_use]
    pub fn with_filters(mut self, filters: FrameFilters) -> Self {
        self.interner.set_filters(filters);
        self
    }

    /// Set the Python opcode table used for subsequently collected stacks.
    #[must_use]
    pub fn with_opcode_labels(mut self, opcode_labels: Option<OpcodeLabels>) -> Self {
        self.opcode_labels = opcode_labels;
        self
    }

    /// Store full paths for frames interned after this call.
    ///
    /// Call this before collection so all cached frames use one filename policy.
    #[must_use]
    pub fn with_full_filenames(mut self, full_filenames: bool) -> Self {
        self.interner.set_full_filenames(full_filenames);
        self
    }

    fn intern_stack(&mut self, frame_list: &FrameList) -> Option<StackId> {
        if frame_list.is_empty()
            || !self.interner.intern_stack(
                frame_list,
                self.opcode_labels.as_ref(),
                &mut self.stack_buf,
            )
        {
            return None;
        }
        Some(self.stacks.intern(&self.stack_buf))
    }

    #[inline]
    fn record_stack(&mut self, process_id: i32, timestamp_us: u64, stack: StackId, count: u64) {
        if let Some(interval) = self.process_intervals_ns.get(&process_id) {
            self.stacks.record_timed(stack, count, *interval);
        } else {
            self.stacks.record(stack, count);
        }
        self.last_timestamp = self.last_timestamp.max(Micros(timestamp_us));
        self.sample_count = self.sample_count.saturating_add(count);
    }

    /// Return elapsed profile time, with a minimum duration of one microsecond.
    fn duration(&self) -> Micros {
        self.last_timestamp
            .saturating_sub(self.start)
            .max(Micros(1))
    }

    fn encode(&self) -> Vec<u8> {
        encode_pprof(
            ProfileData {
                start: self.start,
                duration: self.duration(),
                sample_interval: self.sample_interval,
                frames: &self.interner.frames,
                stacks: ProfileStacks::Counted(&self.stacks),
            },
            self.profile_kind.sample_type(),
        )
    }

    fn write_encoded(output: &str, raw: &[u8]) -> io::Result<()> {
        write_atomic(Path::new(output), "pprof.tmp", IO_BUF_CAPACITY, |writer| {
            let mut encoder = GzEncoder::new(writer, Compression::fast());
            encoder.write_all(raw)?;
            encoder.try_finish()
        })
    }
}

impl Collector for PprofCollector {
    fn set_capture_metadata(&mut self, metadata: &crate::collectors::capture::CaptureMetadata) {
        self.process_intervals_ns = metadata.process_intervals_ns();
    }

    fn set_sample_interval_ns(&mut self, interval: f64) {
        self.sample_interval = Nanos(interval.round() as i64);
    }

    fn collect(
        &mut self,
        process_id: i32,
        _thread_id: u64,
        timestamp_us: u64,
        frame_list: &FrameList,
        _status: ThreadStatus,
    ) -> io::Result<()> {
        if let Some(stack) = self.intern_stack(frame_list) {
            self.record_stack(process_id, timestamp_us, stack, 1);
        }
        Ok(())
    }

    /// Add a repeated-sample run as one aggregate update.
    ///
    /// A zero count performs no interning. Use the same timestamps as individual
    /// collection, including backward and single-sample runs.
    fn collect_run(
        &mut self,
        process_id: i32,
        _thread_id: u64,
        run: SampleRun,
        frame_list: &FrameList,
    ) -> io::Result<()> {
        if run.count == 0 {
            return Ok(());
        }
        if let Some(stack) = self.intern_stack(frame_list) {
            self.record_stack(
                process_id,
                run.timestamp_at(run.count - 1),
                stack,
                run.count,
            );
        }
        Ok(())
    }

    fn snapshot(&mut self, output: &str) -> io::Result<()> {
        Self::write_encoded(output, &self.encode())
    }

    fn finish(mut self: Box<Self>) -> io::Result<()> {
        let raw = self.encode();
        let output = std::mem::take(&mut self.output);
        // Release the frame and stack tables before gzip allocates its buffers.
        drop(self);
        Self::write_encoded(&output, &raw)
    }

    fn set_opcode_labels(&mut self, opcode_labels: Option<OpcodeLabels>) {
        self.opcode_labels = opcode_labels;
    }

    fn sample_count(&self) -> u64 {
        self.sample_count
    }
}

/// Counts and timestamps suffice for pprof; individual sample statuses are unused.
#[derive(Default)]
pub(in crate::collectors) struct PprofBatch {
    count: usize,
    max_timestamp_us: u64,
}

impl ReplayBatch for PprofBatch {
    fn new() -> Self {
        Self::default()
    }

    fn push(&mut self, sample: ReplaySampleInfo) {
        self.count += 1;
        // Binary profiles can contain backward timestamps within one batch.
        self.max_timestamp_us = self.max_timestamp_us.max(sample.timestamp_us);
    }

    fn len(&self) -> usize {
        self.count
    }

    fn clear(&mut self) {
        *self = Self::default();
    }
}

impl ReplayStrategy for PprofCollector {
    type State = ();
    type Stack = StackId;
    type Batch = PprofBatch;
    type Error = io::Error;

    fn prepare_stack(
        &mut self,
        _state: &mut Self::State,
        frame_list: &FrameList,
    ) -> io::Result<Option<Self::Stack>> {
        Ok(self.intern_stack(frame_list))
    }

    fn collect_stack(
        &mut self,
        _state: &mut Self::State,
        process_id: i32,
        _thread_id: u64,
        _stack_id: PreparedStackId,
        stack: &Self::Stack,
        samples: &Self::Batch,
    ) -> io::Result<()> {
        if samples.count != 0 {
            self.record_stack(
                process_id,
                samples.max_timestamp_us,
                *stack,
                samples.count as u64,
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use flate2::read::GzDecoder;
    use prost::Message as _;

    use chronon_model::{FrameInfo, LocationInfo};

    use super::super::proto::Profile;
    use super::*;
    use crate::collectors::PreparedReplay;

    fn frame(name: &str, line: i32) -> FrameInfo {
        FrameInfo {
            file_name: "/srv/app.py".into(),
            location: LocationInfo {
                lineno: line,
                end_lineno: line,
                column: 0,
                end_column: 0,
            },
            func_name: name.into(),
            opcode: None,
            entry_frame: Default::default(),
            basename_start: 5,
        }
    }

    fn read_profile(path: &Path) -> Profile {
        use std::io::Read as _;

        let gzip = std::fs::File::open(path).unwrap();
        let mut raw = Vec::new();
        GzDecoder::new(gzip).read_to_end(&mut raw).unwrap();
        Profile::decode(raw.as_slice()).unwrap()
    }

    #[test]
    fn writes_gzip_pprof_and_aggregates_repeated_stacks() {
        // GIVEN
        let temp = tempfile::tempdir().unwrap();
        let output = temp.path().join("profile.pb.gz");
        let output_str = output.to_str().unwrap();
        let frames = FrameList::owned(vec![frame("leaf", 7), frame("caller", 3)]);
        let mut collector = PprofCollector::new(
            output_str,
            1_000_000,
            NonZeroU64::new(1_000),
            PprofProfileKind::Cpu,
        );

        let mut metadata = crate::collectors::CaptureMetadata::default();
        for (pid, interval) in [(1, 2_000_000.5), (2, 8_000_000.5)] {
            let mut process = crate::collectors::CaptureMetadata::for_process(
                crate::collectors::ProcessCaptureInfo {
                    pid,
                    ..Default::default()
                },
            );
            process.set_sample_interval_ns(interval);
            metadata.processes.extend(process.processes);
        }
        collector.set_capture_metadata(&metadata);

        // WHEN
        collector
            .collect(1, 2, 1_001_000, &frames, ThreadStatus::ON_CPU)
            .unwrap();
        collector
            .collect_run(
                2,
                2,
                SampleRun {
                    first_timestamp_us: 1_002_000,
                    last_timestamp_us: 1_003_000,
                    count: 2,
                    status: ThreadStatus::ON_CPU,
                },
                &frames,
            )
            .unwrap();
        collector
            .collect(3, 2, 1_003_000, &frames, ThreadStatus::ON_CPU)
            .unwrap();
        Box::new(collector).finish().unwrap();

        let profile = read_profile(&output);

        // THEN
        assert_eq!(profile.sample.len(), 1);
        assert_eq!(profile.sample[0].value, vec![4, 19_000_002]);
        assert_eq!(profile.sample[0].location_id, vec![1, 2]);
        assert_eq!(
            profile.string_table[profile.sample_type[0].r#type as usize],
            "samples"
        );
        assert_eq!(
            profile.string_table[profile.sample_type[0].unit as usize],
            "count"
        );
        assert_eq!(
            profile.string_table[profile.sample_type[1].r#type as usize],
            "cpu"
        );
        assert_eq!(profile.period, 1_000_000);
        assert_eq!(profile.time_nanos, 1_000_000_000);
        assert_eq!(profile.duration_nanos, 3_000_000);
        assert_eq!(profile.function.len(), 2);
        assert_eq!(
            profile.string_table[profile.function[0].filename as usize],
            "app.py"
        );
    }

    #[test]
    fn sample_runs_match_individual_timestamps() {
        let frames = FrameList::owned(vec![frame("work", 7)]);
        for (first, last, timestamps) in [
            (1_000, 3_000, &[1_000, 2_000, 3_000][..]),
            (3_000, 1_000, &[3_000, 3_000, 3_000][..]),
            (1_000, 3_000, &[1_000][..]),
            (3_000, 1_000, &[3_000][..]),
        ] {
            let mut direct = PprofCollector::new("", 0, None, PprofProfileKind::Wall);
            let mut batched = PprofCollector::new("", 0, None, PprofProfileKind::Wall);
            for &timestamp in timestamps {
                direct
                    .collect(1, 1, timestamp, &frames, ThreadStatus::empty())
                    .unwrap();
            }
            batched
                .collect_run(
                    1,
                    1,
                    SampleRun {
                        first_timestamp_us: first,
                        last_timestamp_us: last,
                        count: timestamps.len() as u64,
                        status: ThreadStatus::empty(),
                    },
                    &frames,
                )
                .unwrap();
            assert_eq!(batched.encode(), direct.encode(), "{timestamps:?}");
        }
    }

    #[test]
    fn sample_count_stays_exact_when_sampled_time_saturates() {
        // GIVEN
        let temp = tempfile::tempdir().unwrap();
        let output = temp.path().join("profile.pb.gz");
        let frames = FrameList::owned(vec![frame("work", 7)]);
        let mut collector = PprofCollector::new(
            output.to_str().unwrap(),
            0,
            NonZeroU64::new(u64::MAX),
            PprofProfileKind::Wall,
        );

        // WHEN
        collector
            .collect(1, 1, 1, &frames, ThreadStatus::empty())
            .unwrap();
        collector
            .collect(1, 1, 2, &frames, ThreadStatus::empty())
            .unwrap();
        collector.snapshot(output.to_str().unwrap()).unwrap();
        let profile = read_profile(&output);

        // THEN
        assert_eq!(profile.sample[0].value, vec![2, i64::MAX]);

        collector
            .collect_run(
                1,
                1,
                SampleRun {
                    first_timestamp_us: 3,
                    last_timestamp_us: u64::MAX,
                    count: u64::MAX,
                    status: ThreadStatus::empty(),
                },
                &frames,
            )
            .unwrap();
        collector
            .collect(1, 1, 4, &frames, ThreadStatus::empty())
            .unwrap();
        assert_eq!(collector.sample_count(), u64::MAX);
        Box::new(collector).finish().unwrap();
        assert_eq!(
            read_profile(&output).sample[0].value,
            vec![i64::MAX, i64::MAX]
        );
    }

    #[test]
    fn empty_sample_run_does_not_intern_frames_or_stacks() {
        // GIVEN
        let temp = tempfile::tempdir().unwrap();
        let output = temp.path().join("profile.pb.gz");
        let frames = FrameList::owned(vec![frame("work", 7)]);
        let mut collector = PprofCollector::new(
            output.to_str().unwrap(),
            0,
            NonZeroU64::new(10),
            PprofProfileKind::Wall,
        );

        // WHEN
        collector
            .collect_run(
                1,
                1,
                SampleRun {
                    first_timestamp_us: 0,
                    last_timestamp_us: 0,
                    count: 0,
                    status: ThreadStatus::empty(),
                },
                &frames,
            )
            .unwrap();
        Box::new(collector).finish().unwrap();

        let profile = read_profile(&output);

        // THEN
        assert!(profile.sample.is_empty());
        assert!(profile.location.is_empty());
        assert!(profile.function.is_empty());
    }

    #[test]
    fn snapshot_keeps_collector_usable() {
        // GIVEN
        let temp = tempfile::tempdir().unwrap();
        let output = temp.path().join("final.pb.gz");
        let snapshot = temp.path().join("snapshot.pb.gz");
        let frames = FrameList::owned(vec![frame("work", 7)]);
        let mut collector = PprofCollector::new(
            output.to_str().unwrap(),
            0,
            NonZeroU64::new(10),
            PprofProfileKind::Wall,
        );

        // WHEN
        collector
            .collect(1, 1, 10, &frames, ThreadStatus::empty())
            .unwrap();
        collector.snapshot(snapshot.to_str().unwrap()).unwrap();
        let snapshot_profile = read_profile(&snapshot);
        collector
            .collect(1, 1, 20, &frames, ThreadStatus::empty())
            .unwrap();
        collector.snapshot(snapshot.to_str().unwrap()).unwrap();
        Box::new(collector).finish().unwrap();
        let final_profile = read_profile(&output);

        // THEN
        assert_eq!(snapshot_profile.sample[0].value, vec![1, 10_000]);
        assert_eq!(final_profile.sample[0].value, vec![2, 20_000]);
        assert_eq!(
            std::fs::read(snapshot).unwrap(),
            std::fs::read(output).unwrap()
        );
    }

    #[test]
    fn prepared_replay_flushes_only_collected_samples_at_the_batch_limit() {
        // GIVEN
        let temp = tempfile::tempdir().unwrap();
        let output = temp.path().join("replay.pb.gz");
        let collector = PprofCollector::new(
            output.to_str().unwrap(),
            0,
            NonZeroU64::new(10),
            PprofProfileKind::Wall,
        )
        .with_filters(FrameFilters {
            importlib: true,
            ..FrameFilters::default()
        });
        let mut replay = PreparedReplay::from(collector);
        let frames = FrameList::owned(vec![frame("work", 7)]);
        let stack = replay.prepare_stack(&frames).unwrap().unwrap();

        // WHEN
        // Preparing a token alone must not count it or advance profile duration.
        assert!(replay
            .prepare_sample(1, 1, u64::MAX, ThreadStatus::empty())
            .unwrap()
            .is_some());
        let mut import = frame("import", 1);
        import.file_name = "<frozen importlib._bootstrap>".into();
        for filtered in [FrameList::owned(Vec::new()), FrameList::owned(vec![import])] {
            assert!(replay
                .prepare_sample(1, 1, u64::MAX - 1, ThreadStatus::empty())
                .unwrap()
                .is_some());
            assert!(replay.prepare_stack(&filtered).unwrap().is_none());
        }
        for timestamp in 0..4_096 {
            let sample = replay
                .prepare_sample(1, 1, timestamp, ThreadStatus::empty())
                .unwrap()
                .unwrap();
            replay.collect_sample(stack, sample).unwrap();
            assert_eq!(
                replay.sample_count(),
                if timestamp == 4_095 { 4_096 } else { 0 }
            );
        }
        let sample = replay
            .prepare_sample(1, 1, 1, ThreadStatus::empty())
            .unwrap()
            .unwrap();
        replay.collect_sample(stack, sample).unwrap();

        // THEN
        assert_eq!(replay.sample_count(), 4_096);
        replay.flush().unwrap();
        replay.flush().unwrap();
        assert_eq!(replay.sample_count(), 4_097);
        replay.finish().unwrap();
        let profile = read_profile(&output);
        assert_eq!(profile.duration_nanos, 4_095_000);
        assert_eq!(profile.sample.len(), 1);
        assert_eq!(profile.sample[0].value, vec![4_097, 40_970_000]);
    }

    #[test]
    fn prepared_replay_matches_direct_collection_across_stack_resets() {
        // GIVEN
        let temp = tempfile::tempdir().unwrap();
        let direct_output = temp.path().join("direct.pb.gz");
        let replay_output = temp.path().join("replay.pb.gz");
        let collector = |output: &Path| {
            PprofCollector::new(
                output.to_str().unwrap(),
                0,
                NonZeroU64::new(10),
                PprofProfileKind::Wall,
            )
        };
        let mut direct = collector(&direct_output);
        let mut replay = PreparedReplay::from(collector(&replay_output));

        // WHEN
        for samples in [
            [(1, 1, 80), (1, 1, 10), (2, 1, 20)],
            [(2, 2, 30), (2, 2, 15), (1, 1, 40)],
        ] {
            // Fresh frame allocations model successive replay inputs. Timestamps
            // can regress within a batch, including the batch with the maximum.
            let frames = FrameList::owned(vec![frame("leaf", 7), frame("caller", 3)]);
            let stack = replay.prepare_stack(&frames).unwrap().unwrap();
            for (pid, tid, timestamp) in samples {
                direct
                    .collect(pid, tid, timestamp, &frames, ThreadStatus::empty())
                    .unwrap();
                let sample = replay
                    .prepare_sample(pid, tid, timestamp, ThreadStatus::empty())
                    .unwrap()
                    .unwrap();
                replay.collect_sample(stack, sample).unwrap();
            }
            replay.reset_stacks().unwrap();
        }

        // THEN
        assert_eq!(direct.sample_count(), 6);
        assert_eq!(replay.sample_count(), 6);
        Box::new(direct).finish().unwrap();
        replay.finish().unwrap();
        let profile = read_profile(&direct_output);
        assert_eq!(read_profile(&replay_output), profile);
        assert_eq!(profile.duration_nanos, 80_000);
        assert_eq!(profile.sample.len(), 1);
        assert_eq!(profile.sample[0].value, vec![6, 60_000]);
    }
}
