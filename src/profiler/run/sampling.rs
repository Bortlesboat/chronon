use std::io;
use std::time::{Duration, Instant};

use chronon_formats::collectors::Collector;

#[cfg(target_os = "linux")]
use crate::profiler::run::DeferredSamples;
use crate::profiler::unwinder::{InitUnwinder, InitializedAnyUnwinder};

use super::lifecycle::ProcessWatchError;
use super::native_pipeline::NativePipeline;
pub(crate) use super::snapshot::{SnapshotError, SnapshotFailure};

const NANOS_PER_SECOND: u64 = 1_000_000_000;

pub(crate) struct SampleTiming {
    pub(crate) start_time: Instant,
    pub(crate) start_timestamp_us: u64,
    pub(crate) end_duration: Option<Duration>,
    pub(crate) sample_interval: Option<Duration>,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct SampleLoopResult {
    pub(crate) error_count: u64,
    pub(crate) total_attempts: u64,
    pub(crate) successful_attempts: u64,
    pub(crate) total_work_time_secs: f64,
    pub(crate) stop_via_control: bool,
    pub(crate) dropped_iterations: u64,
}

impl SampleLoopResult {
    #[must_use]
    pub(crate) fn error_percentage(self) -> f64 {
        if self.total_attempts == 0 {
            0.0
        } else {
            self.error_count as f64 / self.total_attempts as f64 * 100.0
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct SamplingProgress {
    pub(crate) elapsed_secs: f64,
    pub(crate) sample_count: u64,
    pub(crate) attempts: u64,
    pub(crate) errors: u64,
    pub(crate) dropped_iterations: u64,
    pub(crate) pending_processing: u64,
    pub(crate) thread_count: u32,
    pub(crate) merge_errors: u64,
    pub(crate) tick: usize,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum SamplingError {
    #[error("profiling control failed: {0}")]
    Control(#[source] io::Error),
    #[error("the profiling elapsed time exceeded the supported range")]
    ElapsedTimeOverflow,
    #[error("the profiling timestamp exceeded the supported range")]
    TimestampOverflow,
    #[error(transparent)]
    ProcessWatch(#[from] ProcessWatchError),
    #[error("could not reset native state after the target exec'd: {0}")]
    ExecReset(#[source] chronon::Error),
    #[error("native sample processing failed: {0}")]
    NativeProcessor(#[source] super::native_pipeline::NativePipelineError),
    #[cfg(target_os = "linux")]
    #[error("could not release a delayed thread stop: {0}")]
    ReleaseStop(#[source] chronon::Error),
}

pub(crate) enum SamplingCollector {
    Inline(Box<dyn Collector>),
    Deferred(NativePipeline),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum SamplingFinishError {
    #[error(transparent)]
    Inline(#[from] io::Error),
    #[error(transparent)]
    Deferred(#[from] super::native_pipeline::NativePipelineError),
}

pub(crate) enum SampleCollection {
    Captured(chronon::Result<()>, u32),
    Dropped(chronon::Result<()>),
}

impl SamplingCollector {
    pub(crate) fn snapshot(&mut self, output: &str) -> io::Result<()> {
        match self {
            Self::Inline(collector) => collector.snapshot(output),
            Self::Deferred(pipeline) => pipeline.snapshot(output),
        }
    }

    pub(crate) fn supports_snapshot(&self) -> bool {
        match self {
            Self::Inline(collector) => collector.supports_snapshot(),
            Self::Deferred(pipeline) => pipeline.supports_snapshot(),
        }
    }

    pub(crate) fn finish(
        self,
        output: &str,
        has_samples: bool,
    ) -> Result<super::session::OutputFinalization, SamplingFinishError> {
        match self {
            Self::Inline(collector) => collector.finish(output)?,
            Self::Deferred(pipeline) => pipeline.finish(output)?,
        }
        Ok(if has_samples {
            super::session::OutputFinalization::Written
        } else {
            super::session::OutputFinalization::Empty
        })
    }

    pub(crate) fn collect_iteration(
        &mut self,
        unwinder: &mut InitializedAnyUnwinder,
        current_timestamp_us: u64,
        #[cfg(target_os = "linux")] deferred: &mut DeferredSamples,
    ) -> SampleCollection {
        match self {
            Self::Inline(collector) => {
                let (result, thread_count) = collect_sample_iteration(
                    unwinder,
                    collector.as_mut(),
                    current_timestamp_us,
                    #[cfg(target_os = "linux")]
                    deferred,
                );
                SampleCollection::Captured(result, thread_count)
            }
            Self::Deferred(pipeline) => pipeline.collect_iteration(unwinder, current_timestamp_us),
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn clear_deferred(&mut self, inline: &mut DeferredSamples) {
        match self {
            Self::Inline(_) => inline.clear(),
            Self::Deferred(pipeline) => pipeline.clear_deferred(),
        }
    }

    pub(crate) fn processor_error(
        &mut self,
    ) -> Option<super::native_pipeline::NativePipelineError> {
        match self {
            Self::Inline(_) => None,
            Self::Deferred(pipeline) => pipeline.take_error(),
        }
    }

    pub(crate) fn sample_count(&self) -> u64 {
        match self {
            Self::Inline(collector) => collector.sample_count(),
            Self::Deferred(pipeline) => pipeline.sample_count(),
        }
    }

    pub(crate) fn deferred_progress(&self) -> super::native_pipeline::NativePipelineProgress {
        match self {
            Self::Inline(_) => super::native_pipeline::NativePipelineProgress::default(),
            Self::Deferred(pipeline) => pipeline.progress(),
        }
    }
}

fn collect_sample_iteration(
    unwinder: &mut InitializedAnyUnwinder,
    collector: &mut dyn Collector,
    current_timestamp_us: u64,
    #[cfg(target_os = "linux")] deferred: &mut DeferredSamples,
) -> (chronon::Result<()>, u32) {
    #[cfg(target_os = "macos")]
    let process_id = unwinder.pid();
    let mut thread_count = 0;
    let result = unwinder.for_each_thread_sample(|sample| {
        thread_count += 1;
        #[cfg(target_os = "linux")]
        deferred.collect(collector, current_timestamp_us, sample)?;
        #[cfg(target_os = "macos")]
        collector.collect(
            process_id,
            sample.thread_id.as_u64(),
            current_timestamp_us,
            sample.frames,
            sample.status,
        )?;
        Ok(())
    });
    (result, thread_count)
}

pub(crate) fn check_processor(
    collector: &mut SamplingCollector,
    _unwinder: &mut InitializedAnyUnwinder,
) -> Result<(), SamplingError> {
    let Some(error) = collector.processor_error() else {
        return Ok(());
    };
    #[cfg(target_os = "linux")]
    _unwinder
        .release_outstanding_stops()
        .map_err(SamplingError::ReleaseStop)?;
    Err(SamplingError::NativeProcessor(error))
}

pub(crate) fn current_profile_timestamp(timing: &SampleTiming) -> Result<u64, SamplingError> {
    let elapsed_us = u64::try_from(timing.start_time.elapsed().as_micros())
        .map_err(|_| SamplingError::ElapsedTimeOverflow)?;
    timing
        .start_timestamp_us
        .checked_add(elapsed_us)
        .ok_or(SamplingError::TimestampOverflow)
}

#[inline]
pub(crate) fn wait_until_deadline(deadline: Instant) {
    let sleep_for = deadline.saturating_duration_since(Instant::now());
    if !sleep_for.is_zero() {
        std::thread::sleep(sleep_for);
    }
}

#[inline]
pub(crate) fn advance_sample_deadline(
    deadline: Instant,
    now: Instant,
    interval: Duration,
) -> Instant {
    if interval.is_zero() {
        return now;
    }
    let elapsed_nanos = now.saturating_duration_since(deadline).as_nanos();
    let interval_nanos = interval.as_nanos();
    let skip_count = elapsed_nanos / interval_nanos;
    let Some(skip_nanos) = skip_count
        .checked_add(1)
        .and_then(|count| count.checked_mul(interval_nanos))
    else {
        return now;
    };
    let seconds = skip_nanos / u128::from(NANOS_PER_SECOND);
    let nanos = skip_nanos % u128::from(NANOS_PER_SECOND);
    let Some(skipped) = u64::try_from(seconds)
        .ok()
        .zip(u32::try_from(nanos).ok())
        .map(|(seconds, nanos)| Duration::new(seconds, nanos))
    else {
        return now;
    };
    deadline.checked_add(skipped).unwrap_or(now)
}
