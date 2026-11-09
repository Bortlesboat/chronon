use std::collections::hash_map::Entry;
use std::collections::BTreeMap;
use std::io;
use std::num::NonZeroU64;
use std::sync::Arc;
use std::thread;

use rustc_hash::FxHashMap;

use chronon_model::{FrameList, ThreadStatus, TraceContext};

use crate::collectors::prepared_replay::ReplayStrategy;
use crate::collectors::thread_key::ThreadKey;
use crate::collectors::{
    Collector, FrameFilters, OpcodeLabels, PreparedStackId, ReplaySampleInfo, SampleRun,
};

use super::config::PyroscopeConfig;
use super::error::{PyroscopeConfigError, PyroscopeError, Result as PyroscopeResult};
use super::upload::{build_client, uploader_loop, UploadQueue, Uploader};
use super::window::{sample_span_start, WindowAccumulator, MAX_SAMPLE_GAP_INTERVALS};
use crate::collectors::pprof::frames::FrameInterner;
use crate::collectors::pprof::units::{FrameId, Micros, Nanos};

/// A remote-only collector with bounded background uploads.
///
/// Empty and fully filtered stacks are ignored. Thread status and capture
/// metadata are not stored. `snapshot` is unsupported, and prepared replay has
/// no local sample count. Dropping the collector aborts queued uploads; call
/// `finish` to drain them for up to three seconds.
pub struct PyroscopeCollector {
    uploads: Uploader,
    interner: FrameInterner,
    stack_buf: Vec<FrameId>,
    // Windows stay open until every thread of a sampling round has been able to
    // contribute, keyed by aligned window start. A single active window would strand
    // the pre-boundary weight of same-timestamp threads processed after the first
    // thread advanced past the boundary.
    windows: BTreeMap<Micros, WindowAccumulator>,
    late_correction: Option<(WindowAccumulator, Micros)>,
    max_seen: Micros,
    flushed_through: Micros,
    bridge_gaps: bool,
    thread_last_timestamp: FxHashMap<ThreadKey, Micros>,
    sample_interval: Micros,
    measured_interval_ns: Option<f64>,
    upload_interval: Micros,
    sample_count: u64,
    opcode_labels: Option<OpcodeLabels>,
    trace_context: Option<TraceContext>,
}

/// Interned frame ids reused when collecting samples for one prepared stack.
pub(in crate::collectors) struct PreparedPyroscopeStack(Box<[FrameId]>);

impl PyroscopeCollector {
    /// Start a collector and its uploader thread.
    ///
    /// `sample_interval_us` controls sample weight and gap bridging. Filters and
    /// filename policy are fixed in the frame interner. Network requests happen
    /// only on the uploader thread.
    pub fn new(
        config: PyroscopeConfig,
        sample_interval_us: NonZeroU64,
        filters: FrameFilters,
        full_filenames: bool,
        opcode_labels: Option<OpcodeLabels>,
    ) -> PyroscopeResult<Self> {
        let bridge_gaps = config.upload.profile_kind.bridges_gaps();
        let queue = Arc::new(UploadQueue::new(config.queue_size));
        let uploader_queue = queue.clone();
        let upload_interval = u64::try_from(config.upload_interval.as_micros())
            .map_err(|_| PyroscopeConfigError::UploadIntervalTooLarge)?;
        let client = build_client(config.upload.upload_timeout, config.headers)?;
        let upload_config = config.upload;
        let uploader = thread::Builder::new()
            .name("chronon-pyroscope-uploader".to_string())
            .spawn(move || uploader_loop(uploader_queue, upload_config, client))
            .map_err(PyroscopeError::UploaderThread)?;

        Ok(Self {
            uploads: Uploader::new(queue, Some(uploader)),
            interner: FrameInterner::new(filters, full_filenames),
            stack_buf: Vec::with_capacity(64),
            windows: BTreeMap::new(),
            late_correction: None,
            max_seen: Micros::ZERO,
            flushed_through: Micros::ZERO,
            bridge_gaps,
            thread_last_timestamp: FxHashMap::default(),
            sample_interval: Micros(sample_interval_us.get()),
            measured_interval_ns: None,
            upload_interval: Micros(upload_interval),
            sample_count: 0,
            opcode_labels,
            trace_context: None,
        })
    }

    fn intern_stack(&mut self, frame_list: &FrameList) -> bool {
        self.interner
            .intern_stack(frame_list, self.opcode_labels.as_ref(), &mut self.stack_buf)
    }

    /// Interns `frame_list` and lends the scratch buffer to `f`. Takes the buffer
    /// out of `self` so `f` can still borrow `&mut self`, then restores it.
    fn with_interned_stack(
        &mut self,
        frame_list: &FrameList,
        f: impl FnOnce(&mut Self, &[FrameId]),
    ) {
        if frame_list.is_empty() || !self.intern_stack(frame_list) {
            return;
        }
        let stack = std::mem::take(&mut self.stack_buf);
        f(self, &stack);
        self.stack_buf = stack;
    }

    fn record_interned_stack(
        &mut self,
        process_id: i32,
        thread_id: u64,
        timestamp: Micros,
        stack: &[FrameId],
    ) {
        self.flush_late_correction();
        if self.flushed_through != Micros::ZERO && timestamp <= self.flushed_through {
            // A normal late sample cannot reopen an uploaded time range.
            return;
        }
        if self.measured_interval_ns.is_some() {
            let start = timestamp.align_down(self.upload_interval);
            let window = self
                .windows
                .entry(start)
                .or_insert_with(|| WindowAccumulator::new(start));
            window.stacks.add(stack, self.trace_context, Nanos(1));
            window.sample_count += 1;
            self.sample_count += 1;
            self.max_seen = self.max_seen.max(timestamp);
            self.flush_ready_windows();
            return;
        }
        let thread_key = ThreadKey::new(process_id, thread_id);
        let prev = match self.thread_last_timestamp.entry(thread_key) {
            Entry::Occupied(mut entry) => {
                let prev = *entry.get();
                if timestamp > prev {
                    entry.insert(timestamp);
                }
                Some(prev)
            }
            Entry::Vacant(entry) => {
                entry.insert(timestamp);
                None
            }
        };
        let span_start = if self.bridge_gaps {
            sample_span_start(prev, timestamp, self.sample_interval)
        } else {
            // CPU mode: each on-CPU sample counts exactly one sample interval; the
            // gap back to the previous on-CPU sample is off-CPU time we must not bill.
            timestamp.saturating_sub(self.sample_interval)
        };
        let span_end = timestamp.max(span_start.saturating_add(Micros(1)));
        self.record_stack_span(span_start, span_end, stack);
        self.sample_count += 1;
    }

    fn record_stack_span(&mut self, start: Micros, end: Micros, stack: &[FrameId]) {
        if end <= start {
            return;
        }
        // Never reopen a window that has already been queued for upload.
        let mut cursor = start.max(self.flushed_through);
        if cursor >= end {
            return;
        }
        self.max_seen = self.max_seen.max(end);
        let mut first_segment = true;
        while cursor < end {
            let win_start = cursor.align_down(self.upload_interval);
            let win_end = win_start.saturating_add(self.upload_interval);
            let segment_end = end.min(win_end);
            let weight = segment_end.saturating_sub(cursor).as_nanos();
            let window = self
                .windows
                .entry(win_start)
                .or_insert_with(|| WindowAccumulator::new(win_start));
            window.stacks.add(stack, self.trace_context, weight);
            if first_segment {
                window.sample_count += 1;
                first_segment = false;
            }
            cursor = segment_end;
        }
        self.flush_ready_windows();
    }

    fn record_late_correction(&mut self, run: SampleRun, stack: &[FrameId]) {
        if run.count == 0 {
            return;
        }
        let start = Micros(run.first_timestamp_us).saturating_sub(self.sample_interval);
        let end = Micros(run.last_timestamp_us).max(start.saturating_add(Micros(1)));
        let weight = if self.measured_interval_ns.is_some() {
            Nanos(i64::try_from(run.count).unwrap_or(i64::MAX))
        } else {
            self.sample_interval.scale(run.count).as_nanos()
        };
        let (window, correction_end) = self
            .late_correction
            .get_or_insert_with(|| (WindowAccumulator::new(start), end));
        window.start = window.start.min(start);
        window.stacks.add(stack, self.trace_context, weight);
        window.sample_count = window.sample_count.saturating_add(run.count);
        *correction_end = (*correction_end).max(end);
        self.sample_count = self.sample_count.saturating_add(run.count);
    }

    fn flush_late_correction(&mut self) {
        let Some((mut window, end)) = self.late_correction.take() else {
            return;
        };
        let sample_interval = self.normalize_window(&mut window);
        let duration = end.saturating_sub(window.start).max(Micros(1));
        self.uploads.enqueue_preserving(window.into_snapshot(
            &self.interner.frames,
            duration,
            sample_interval,
        ));
    }

    /// Flushes windows old enough that no still-arriving sample could bridge back into
    /// them. Inter-sample bridging reaches back at most [`MAX_SAMPLE_GAP_INTERVALS`]
    /// sample intervals, so that is the grace period past a window's end.
    fn flush_ready_windows(&mut self) {
        let grace_intervals = if self.bridge_gaps {
            MAX_SAMPLE_GAP_INTERVALS
        } else {
            1
        };
        let grace = self.sample_interval.scale(grace_intervals);
        let cutoff = self.max_seen.saturating_sub(grace);
        let mut flushed = false;
        while self
            .windows
            .first_key_value()
            .is_some_and(|(start, _)| start.saturating_add(self.upload_interval) <= cutoff)
        {
            let Some((_, window)) = self.windows.pop_first() else {
                break;
            };
            self.emit_window(window);
            flushed = true;
        }
        if flushed {
            self.thread_last_timestamp
                .retain(|_, timestamp| *timestamp >= self.flushed_through);
        }
    }

    fn flush_all_windows(&mut self) {
        while let Some((_, window)) = self.windows.pop_first() {
            self.emit_window(window);
        }
    }

    fn normalize_window(&self, window: &mut WindowAccumulator) -> Nanos {
        let Some(interval) = self.measured_interval_ns else {
            return self.sample_interval.as_nanos();
        };
        // Counts use the latest capture mean when queued. Uploaded windows stay fixed.
        for weight in window.stacks.weights_mut() {
            *weight = Nanos((weight.get() as f64 * interval).round() as i64);
        }
        Nanos(interval.round() as i64)
    }

    fn emit_window(&mut self, mut window: WindowAccumulator) {
        self.flushed_through = self
            .flushed_through
            .max(window.start.saturating_add(self.upload_interval));
        if window.stacks.is_empty() {
            return;
        }
        let sample_interval = self.normalize_window(&mut window);
        self.uploads.enqueue(window.into_snapshot(
            &self.interner.frames,
            self.upload_interval,
            sample_interval,
        ));
    }

    fn finish_uploads(mut self) -> io::Result<()> {
        self.flush_all_windows();
        self.flush_late_correction();
        self.uploads.finish()
    }
}

impl ReplayStrategy for PyroscopeCollector {
    type State = ();
    type Stack = PreparedPyroscopeStack;
    type Batch = Vec<ReplaySampleInfo>;
    type Error = io::Error;

    fn local_sample_count(&self) -> Option<u64> {
        None
    }

    fn prepare_stack(
        &mut self,
        _state: &mut Self::State,
        frame_list: &FrameList,
    ) -> io::Result<Option<Self::Stack>> {
        Ok((!frame_list.is_empty() && self.intern_stack(frame_list))
            .then(|| PreparedPyroscopeStack(self.stack_buf.clone().into_boxed_slice())))
    }

    fn collect_stack(
        &mut self,
        _state: &mut Self::State,
        process_id: i32,
        thread_id: u64,
        _stack_id: PreparedStackId,
        stack: &Self::Stack,
        samples: &Self::Batch,
    ) -> io::Result<()> {
        for sample in samples {
            self.record_interned_stack(
                process_id,
                thread_id,
                Micros(sample.timestamp_us),
                &stack.0,
            );
        }
        Ok(())
    }
}

impl Collector for PyroscopeCollector {
    fn set_sample_interval_ns(&mut self, interval: f64) {
        self.measured_interval_ns = Some(interval);
    }

    fn collect(
        &mut self,
        process_id: i32,
        thread_id: u64,
        timestamp_us: u64,
        frame_list: &FrameList,
        _status: ThreadStatus,
    ) -> io::Result<()> {
        self.with_interned_stack(frame_list, |collector, stack| {
            collector.record_interned_stack(process_id, thread_id, Micros(timestamp_us), stack);
        });
        Ok(())
    }

    fn snapshot(&mut self, _output: &str) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Pyroscope streaming does not create local snapshot files",
        ))
    }

    fn supports_snapshot(&self) -> bool {
        false
    }

    fn finish(self: Box<Self>) -> io::Result<()> {
        (*self).finish_uploads()
    }

    fn set_trace_context(&mut self, context: Option<TraceContext>) {
        self.trace_context = context;
    }

    fn set_opcode_labels(&mut self, opcode_labels: Option<OpcodeLabels>) {
        self.opcode_labels = opcode_labels;
    }

    fn sample_count(&self) -> u64 {
        self.sample_count
    }

    fn collect_run(
        &mut self,
        process_id: i32,
        thread_id: u64,
        run: SampleRun,
        frame_list: &FrameList,
    ) -> io::Result<()> {
        // Aggregated runs can describe time that predates flushed windows. Send
        // that weight as one protected correction instead of reopening windows.
        self.with_interned_stack(frame_list, |collector, stack| {
            collector.record_late_correction(run, stack);
            let timestamp = Micros(run.last_timestamp_us);
            collector
                .thread_last_timestamp
                .entry(ThreadKey::new(process_id, thread_id))
                .and_modify(|last| *last = (*last).max(timestamp))
                .or_insert(timestamp);
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::super::config::PyroscopeProfileKind;
    use super::*;
    use crate::collectors::pprof::frames::ProfileFrame;
    use crate::collectors::pprof::units::Nanos;

    fn test_collector(
        kind: PyroscopeProfileKind,
        sample_interval_us: u64,
        upload_interval_us: u64,
    ) -> PyroscopeCollector {
        let mut interner = FrameInterner::new(FrameFilters::default(), false);
        interner.frames.push(ProfileFrame {
            name: Arc::from("f"),
            file: Arc::from("f.py"),
            line: 1,
            start_line: 0,
        });
        PyroscopeCollector {
            uploads: Uploader::new(Arc::new(UploadQueue::new(64)), None),
            interner,
            stack_buf: Vec::with_capacity(64),
            windows: BTreeMap::new(),
            late_correction: None,
            max_seen: Micros::ZERO,
            flushed_through: Micros::ZERO,
            bridge_gaps: kind.bridges_gaps(),
            thread_last_timestamp: FxHashMap::default(),
            sample_interval: Micros(sample_interval_us),
            measured_interval_ns: None,
            upload_interval: Micros(upload_interval_us),
            sample_count: 0,
            opcode_labels: None,
            trace_context: None,
        }
    }

    fn recorded_weight_ns(collector: &PyroscopeCollector) -> i64 {
        let open: Nanos = collector
            .windows
            .values()
            .flat_map(|window| window.stacks.weights())
            .sum();
        open.get() + collector.uploads.queued_weight().get()
    }

    #[test]
    fn measured_mean_weights_samples_and_deferred_runs_at_enqueue() {
        for context in [
            None,
            Some(TraceContext {
                trace_id: [1; 16],
                span_id: [2; 8],
            }),
        ] {
            let mut collector = test_collector(PyroscopeProfileKind::Wall, 10, 100);
            collector.set_trace_context(context);
            let stack = [FrameId(0)];
            for (timestamp, interval) in [(10, 1_000.0), (20, 4_000.0)] {
                collector.set_sample_interval_ns(interval);
                collector.record_interned_stack(1, 1, Micros(timestamp), &stack);
            }
            collector.record_late_correction(
                SampleRun {
                    first_timestamp_us: 30,
                    last_timestamp_us: 50,
                    count: 3,
                    status: ThreadStatus::empty(),
                },
                &stack,
            );
            collector.flush_all_windows();
            collector.flush_late_correction();
            assert_eq!(recorded_weight_ns(&collector), 5 * 4_000);
            assert_eq!(collector.sample_count(), 5);
        }
    }

    #[test]
    fn cpu_mode_does_not_bridge_off_cpu_gaps() {
        let mut collector = test_collector(PyroscopeProfileKind::ProcessCpu, 10_000, 1_000_000);
        let stack = vec![FrameId(0)];
        for ts in [10_000_u64, 20_000, 5_000_000] {
            collector.record_interned_stack(1, 1, Micros(ts), &stack);
        }
        assert_eq!(recorded_weight_ns(&collector), 3 * 10_000 * 1_000);
    }

    #[test]
    fn boundary_crossing_threads_keep_pre_boundary_weight() {
        let mut collector = test_collector(PyroscopeProfileKind::Wall, 100_000, 1_000_000);
        let stack = vec![FrameId(0)];
        collector.record_interned_stack(1, 1, Micros(950_000), &stack);
        collector.record_interned_stack(1, 2, Micros(950_000), &stack);
        collector.record_interned_stack(1, 1, Micros(1_050_000), &stack);
        collector.record_interned_stack(1, 2, Micros(1_050_000), &stack);
        let w0: Nanos = collector.windows[&Micros(0)].stacks.weights().sum();
        assert_eq!(w0.get(), 2 * 150_000 * 1_000);
    }

    #[test]
    fn drops_stale_thread_timestamps_and_ignores_late_samples() {
        let mut collector = test_collector(PyroscopeProfileKind::Wall, 10_000, 100_000);
        let stack = vec![FrameId(0)];
        collector.record_interned_stack(1, 1, Micros(10_000), &stack);
        collector.record_interned_stack(1, 2, Micros(500_000), &stack);

        assert!(!collector
            .thread_last_timestamp
            .contains_key(&ThreadKey::new(1, 1)));
        assert!(collector
            .thread_last_timestamp
            .contains_key(&ThreadKey::new(1, 2)));

        collector.record_interned_stack(1, 3, Micros(10_000), &stack);
        collector.record_interned_stack(1, 2, Micros(450_000), &stack);
        assert!(!collector
            .thread_last_timestamp
            .contains_key(&ThreadKey::new(1, 3)));
        assert_eq!(
            collector.thread_last_timestamp[&ThreadKey::new(1, 2)],
            Micros(500_000)
        );
    }

    #[test]
    fn deferred_replay_emits_late_correction_windows() {
        let mut collector = test_collector(PyroscopeProfileKind::Wall, 10_000, 100_000);
        let frames = FrameList::owned(vec![chronon_model::FrameInfo::synthetic("blocked")]);
        collector
            .collect_run(
                1,
                2,
                SampleRun {
                    first_timestamp_us: 10_000,
                    last_timestamp_us: 30_000,
                    count: 3,
                    status: ThreadStatus::empty(),
                },
                &frames,
            )
            .unwrap();
        collector.flush_late_correction();

        assert_eq!(recorded_weight_ns(&collector), 3 * 10_000 * 1_000);
    }

    #[test]
    fn sample_after_deferred_run_does_not_bridge_over_the_correction() {
        let mut collector = test_collector(PyroscopeProfileKind::Wall, 10_000, 100_000);
        let frames = FrameList::owned(vec![chronon_model::FrameInfo::synthetic("blocked")]);
        collector
            .collect(1, 2, 10_000, &frames, ThreadStatus::empty())
            .unwrap();
        collector
            .collect_run(
                1,
                2,
                SampleRun {
                    first_timestamp_us: 20_000,
                    last_timestamp_us: 40_000,
                    count: 3,
                    status: ThreadStatus::empty(),
                },
                &frames,
            )
            .unwrap();
        collector
            .collect(1, 2, 50_000, &frames, ThreadStatus::empty())
            .unwrap();

        assert_eq!(recorded_weight_ns(&collector), 5 * 10_000 * 1_000);
    }
}
