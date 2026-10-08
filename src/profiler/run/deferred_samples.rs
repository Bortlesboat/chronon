//! Reconstructs weighted samples while Linux completes delayed thread stops.

use std::collections::HashMap;

use chronon_formats::collectors::{blocked_syscall_frame, Collector, SampleRun};
use chronon_unwind::{FrameInfo, ThreadSample, ThreadStopState};

/// One pending stop and the sampling ticks that elapsed while it was pending.
struct DeferredSample {
    stop_id: u64,
    run: SampleRun,
    syscall_frame: Option<FrameInfo>,
}

/// Pending sample run keyed by native thread ID.
///
/// A run is emitted only when a later sample completes the same stop ID. A new
/// stop ID replaces stale state left by a stop that will never complete.
pub struct DeferredSamples {
    process_id: i32,
    by_thread: HashMap<chronon::NativeThreadId, DeferredSample>,
    interval_us: Option<u64>,
    weighted: bool,
    thread_names: chronon_process::state::ThreadNameCache,
}

impl DeferredSamples {
    pub fn new(process_id: i32, interval_us: Option<u64>, weighted: bool) -> Self {
        Self {
            process_id,
            by_thread: HashMap::new(),
            interval_us,
            weighted,
            thread_names: Default::default(),
        }
    }

    pub fn collect(
        &mut self,
        collector: &mut dyn Collector,
        timestamp_us: u64,
        sample: ThreadSample<'_>,
    ) -> std::io::Result<()> {
        if let Some(name) = self.thread_names.refresh(
            chronon_process::Pid::from_raw(self.process_id),
            sample.thread_id,
        ) {
            collector.set_thread_name(self.process_id, sample.thread_id.as_u64(), name)?;
        }
        if let ThreadStopState::Pending(stop_id) = sample.stop_state {
            self.defer(timestamp_us, sample, stop_id);
            return Ok(());
        }

        if let Some(mut pending) = self.by_thread.remove(&sample.thread_id) {
            let completed = sample.stop_state == ThreadStopState::Completed(pending.stop_id);
            if completed {
                // Count the completion tick before emitting the run. Prefer the
                // syscall read at completion, then the earlier pending read.
                extend(&mut pending, timestamp_us, self.interval_us);
                if sample.frames.is_empty() {
                    return Ok(());
                }
                let recovered_frames = syscall_frame(&sample)
                    .or(pending.syscall_frame)
                    .map(|frame| sample.frames.with_leaf_frame(frame));
                let frames = recovered_frames.as_ref().unwrap_or(sample.frames);
                collector.collect_run(
                    self.process_id,
                    sample.thread_id.as_u64(),
                    pending.run,
                    frames,
                )?;
                return Ok(());
            }
        }

        if sample.frames.is_empty() {
            return Ok(());
        }
        let extended_frames =
            syscall_frame(&sample).map(|frame| sample.frames.with_leaf_frame(frame));
        collector.collect(
            self.process_id,
            sample.thread_id.as_u64(),
            timestamp_us,
            extended_frames.as_ref().unwrap_or(sample.frames),
            sample.status,
        )
    }

    pub fn clear(&mut self) {
        self.by_thread.clear();
    }

    fn defer(&mut self, timestamp_us: u64, sample: ThreadSample<'_>, stop_id: u64) {
        if !self.weighted {
            return;
        }

        match self.by_thread.entry(sample.thread_id) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(deferred_sample(&sample, stop_id, timestamp_us));
            }
            std::collections::hash_map::Entry::Occupied(mut entry)
                if entry.get().stop_id != stop_id =>
            {
                // The prior asynchronous stop did not complete before a new
                // one started. It cannot be paired with a future completion.
                entry.insert(deferred_sample(&sample, stop_id, timestamp_us));
            }
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                let pending = entry.get_mut();
                extend(pending, timestamp_us, self.interval_us);
                if pending.syscall_frame.is_none() {
                    pending.syscall_frame = syscall_frame(&sample);
                }
            }
        }
    }
}

fn syscall_frame(sample: &ThreadSample<'_>) -> Option<FrameInfo> {
    sample.syscall_description.map(blocked_syscall_frame)
}

fn deferred_sample(sample: &ThreadSample<'_>, stop_id: u64, timestamp_us: u64) -> DeferredSample {
    DeferredSample {
        stop_id,
        run: SampleRun {
            first_timestamp_us: timestamp_us,
            last_timestamp_us: timestamp_us,
            count: 1,
            status: sample.status,
        },
        syscall_frame: syscall_frame(sample),
    }
}

fn extend(sample: &mut DeferredSample, timestamp_us: u64, interval_us: Option<u64>) {
    // Recover missed ticks from elapsed profile time. Saturation keeps cleanup
    // deterministic when timestamps regress or the count reaches its limit.
    let count = interval_us
        .filter(|interval| *interval > 0)
        .map_or(1, |interval| {
            (timestamp_us.saturating_sub(sample.run.last_timestamp_us) / interval).max(1)
        });
    sample.run.count = sample.run.count.saturating_add(count);
    sample.run.last_timestamp_us = timestamp_us;
}

#[cfg(test)]
mod tests {
    use super::{extend, DeferredSample, DeferredSamples};
    use chronon_formats::collectors::{Collector, SampleRun};
    use chronon_unwind::{FrameList, ThreadSample, ThreadStatus, ThreadStopState};
    use std::io;

    #[derive(Default)]
    struct CountingCollector(u64);

    impl Collector for CountingCollector {
        fn collect(
            &mut self,
            _process_id: i32,
            _thread_id: u64,
            _timestamp_us: u64,
            _frame_list: &FrameList,
            _status: ThreadStatus,
        ) -> io::Result<()> {
            self.0 += 1;
            Ok(())
        }

        fn snapshot(&mut self, _output: &str) -> io::Result<()> {
            Ok(())
        }

        fn finish(self: Box<Self>) -> io::Result<()> {
            Ok(())
        }

        fn sample_count(&self) -> u64 {
            self.0
        }
    }

    fn sample<'a>(frames: &'a FrameList, stop_state: ThreadStopState) -> ThreadSample<'a> {
        ThreadSample {
            interpreter_id: None,
            thread_id: chronon::NativeThreadId::try_from(1).expect("valid thread id"),
            status: ThreadStatus::empty(),
            frames,
            incomplete_reason: None,
            stop_state,
            syscall_description: Some("read(fd=0)"),
        }
    }

    #[test]
    fn gap_counts_the_current_sampling_tick() {
        let mut sample = DeferredSample {
            stop_id: 1,
            run: SampleRun {
                first_timestamp_us: 1_000,
                last_timestamp_us: 1_000,
                count: 1,
                status: chronon_unwind::ThreadStatus::empty(),
            },
            syscall_frame: None,
        };

        extend(&mut sample, 251_001, Some(2_500));

        assert_eq!(sample.run.count, 101);
        assert_eq!(sample.run.last_timestamp_us, 251_001);
    }

    #[test]
    fn completed_sample_without_stack_is_not_emitted() {
        let frames = FrameList::default();
        let mut deferred = DeferredSamples::new(1, Some(1_000), true);
        let mut collector = CountingCollector::default();

        deferred
            .collect(
                &mut collector,
                1_000,
                sample(&frames, ThreadStopState::Pending(7)),
            )
            .expect("defer sample");
        deferred
            .collect(
                &mut collector,
                2_000,
                sample(&frames, ThreadStopState::Completed(7)),
            )
            .expect("complete sample");

        assert_eq!(collector.0, 0);
    }
}
