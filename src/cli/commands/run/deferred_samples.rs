use std::collections::HashMap;

use chronon_formats::collectors::{blocked_syscall_frame, Collector, SampleRun};
use chronon_unwind::{FrameInfo, FrameList, ThreadSample, ThreadStopState};

use crate::cli::syscall::Inspector;

struct DeferredSample {
    stop_id: u64,
    run: SampleRun,
    fallback_frames: FrameList,
    syscall_frame: Option<FrameInfo>,
}

pub(super) struct DeferredSamples {
    by_thread: HashMap<chronon::NativeThreadId, DeferredSample>,
    interval_us: Option<u64>,
    weighted: bool,
}

impl DeferredSamples {
    pub(super) fn new(interval_us: Option<u64>, weighted: bool) -> Self {
        Self {
            by_thread: HashMap::new(),
            interval_us,
            weighted,
        }
    }

    pub(super) fn collect(
        &mut self,
        collector: &mut dyn Collector,
        process_id: i32,
        timestamp_us: u64,
        sample: ThreadSample<'_>,
        inspector: Option<&Inspector>,
    ) -> std::io::Result<()> {
        if let ThreadStopState::Pending(stop_id) = sample.stop_state {
            return self.defer(
                collector,
                process_id,
                timestamp_us,
                sample,
                stop_id,
                inspector,
            );
        }

        if let Some(mut pending) = self.by_thread.remove(&sample.thread_id) {
            let completed = sample.stop_state == ThreadStopState::Completed(pending.stop_id);
            extend(&mut pending, timestamp_us, self.interval_us, completed);
            if completed && pending.syscall_frame.is_none() {
                pending.syscall_frame = syscall_frame(&sample, inspector);
            }
            let recovered_frames = if sample.frames.is_empty() {
                None
            } else {
                pending
                    .syscall_frame
                    .as_ref()
                    .map(|frame| sample.frames.with_leaf_frame(frame.clone()))
            };
            let frames = if completed {
                recovered_frames.as_ref().unwrap_or(sample.frames)
            } else {
                &pending.fallback_frames
            };
            if !frames.is_empty() {
                collector.collect_run(
                    process_id,
                    sample.thread_id.as_u64(),
                    pending.run,
                    frames,
                )?;
            }
            if completed {
                return Ok(());
            }
        }

        if sample.frames.is_empty() {
            return Ok(());
        }
        let extended_frames =
            syscall_frame(&sample, inspector).map(|frame| sample.frames.with_leaf_frame(frame));
        collector.collect(
            process_id,
            sample.thread_id.as_u64(),
            timestamp_us,
            extended_frames.as_ref().unwrap_or(sample.frames),
            sample.status,
        )
    }

    pub(super) fn flush(
        &mut self,
        collector: &mut dyn Collector,
        process_id: i32,
        through_timestamp_us: Option<u64>,
    ) -> std::io::Result<()> {
        let mut first_error = None;
        for (thread_id, mut sample) in self.by_thread.drain() {
            if let Some(timestamp_us) = through_timestamp_us {
                extend(&mut sample, timestamp_us, self.interval_us, false);
            }
            if sample.fallback_frames.is_empty() {
                continue;
            }
            let result = collector.collect_run(
                process_id,
                thread_id.as_u64(),
                sample.run,
                &sample.fallback_frames,
            );
            if first_error.is_none() {
                first_error = result.err();
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    fn defer(
        &mut self,
        collector: &mut dyn Collector,
        process_id: i32,
        timestamp_us: u64,
        sample: ThreadSample<'_>,
        stop_id: u64,
        inspector: Option<&Inspector>,
    ) -> std::io::Result<()> {
        if !self.weighted {
            return Ok(());
        }

        let (pending, is_new) = match self.by_thread.entry(sample.thread_id) {
            std::collections::hash_map::Entry::Vacant(entry) => (
                entry.insert(deferred_sample(&sample, stop_id, timestamp_us, inspector)),
                true,
            ),
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                if entry.get().stop_id == stop_id {
                    (entry.into_mut(), false)
                } else {
                    let previous =
                        entry.insert(deferred_sample(&sample, stop_id, timestamp_us, inspector));
                    if !previous.fallback_frames.is_empty() {
                        collector.collect_run(
                            process_id,
                            sample.thread_id.as_u64(),
                            previous.run,
                            &previous.fallback_frames,
                        )?;
                    }
                    (entry.into_mut(), true)
                }
            }
        };
        if !is_new {
            extend(pending, timestamp_us, self.interval_us, true);
            if pending.syscall_frame.is_none() {
                pending.syscall_frame = syscall_frame(&sample, inspector);
            }
        }
        Ok(())
    }
}

fn syscall_frame(sample: &ThreadSample<'_>, inspector: Option<&Inspector>) -> Option<FrameInfo> {
    let description = match (sample.syscall_description, sample.syscall) {
        (Some(description), _) => description.to_owned(),
        (None, None) => inspector?.describe_blocked_or_warn(sample.thread_id, sample.status)?,
        (None, Some(_)) => return None,
    };
    Some(blocked_syscall_frame(&description))
}

fn deferred_sample(
    sample: &ThreadSample<'_>,
    stop_id: u64,
    timestamp_us: u64,
    inspector: Option<&Inspector>,
) -> DeferredSample {
    let syscall_frame = syscall_frame(sample, inspector);
    let fallback_frames = if sample.frames.is_empty() {
        FrameList::default()
    } else {
        syscall_frame.as_ref().map_or_else(
            || sample.frames.clone(),
            |frame| sample.frames.with_leaf_frame(frame.clone()),
        )
    };
    DeferredSample {
        stop_id,
        run: SampleRun {
            first_timestamp_us: timestamp_us,
            last_timestamp_us: timestamp_us,
            count: 1,
            status: sample.status,
        },
        fallback_frames,
        syscall_frame,
    }
}

fn extend(
    sample: &mut DeferredSample,
    timestamp_us: u64,
    interval_us: Option<u64>,
    include_current: bool,
) {
    let Some(interval_us) = interval_us.filter(|interval| *interval > 0) else {
        if include_current {
            sample.run.count = sample.run.count.saturating_add(1);
            sample.run.last_timestamp_us = timestamp_us;
        }
        return;
    };
    let intervals = timestamp_us.saturating_sub(sample.run.last_timestamp_us) / interval_us;
    let missing = intervals.saturating_sub(1);
    sample.run.count = sample
        .run
        .count
        .saturating_add(missing)
        .saturating_add(u64::from(include_current));
    sample.run.last_timestamp_us = if include_current {
        timestamp_us
    } else {
        sample
            .run
            .last_timestamp_us
            .saturating_add(missing.saturating_mul(interval_us))
    };
}

#[cfg(test)]
mod tests {
    use super::{extend, DeferredSample};
    use chronon_formats::collectors::SampleRun;

    #[test]
    fn gap_reserves_the_current_sampling_tick() {
        let mut sample = DeferredSample {
            stop_id: 1,
            run: SampleRun {
                first_timestamp_us: 1_000,
                last_timestamp_us: 1_000,
                count: 1,
                status: chronon_unwind::ThreadStatus::empty(),
            },
            fallback_frames: chronon_unwind::FrameList::default(),
            syscall_frame: None,
        };

        extend(&mut sample, 251_001, Some(2_500), false);

        assert_eq!(sample.run.count, 100);
        assert_eq!(sample.run.last_timestamp_us, 248_500);
    }
}
