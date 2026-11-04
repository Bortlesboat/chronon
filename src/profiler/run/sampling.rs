//! Shared sampling-loop data and collector coordination.

use std::io;
use std::time::Duration;

pub use chronon::timing::{advance_sample_deadline, wait_until_deadline};

use chronon_formats::collectors::Collector;

#[cfg(target_os = "linux")]
use crate::profiler::run::DeferredSamples;
use crate::profiler::unwinder::{InitUnwinder, InitializedAnyUnwinder};

use super::control::SessionControl;
use super::native_pipeline::{
    NativePipeline, NativePipelineError, NativePipelineProgress, NativePipelineStats,
};

/// Wall clock, optional duration, and cadence used by a sampling loop.
pub struct SampleTiming {
    pub clock: chronon::timing::SampleClock,
    pub end_duration: Option<Duration>,
    pub sample_interval: Option<Duration>,
}

#[derive(Clone, Copy, Default)]
/// Counters and termination state returned by a completed sampling loop.
pub struct SampleLoopResult {
    /// Sampling errors plus deferred processing failures after finalization.
    pub error_count: u64,
    /// Scheduled collection attempts, including queue-backpressure drops.
    pub total_attempts: u64,
    /// Successful captures. Finalization subtracts deferred processing failures.
    pub successful_attempts: u64,
    /// Capture work plus deferred processing time, in seconds.
    pub total_work_time_secs: f64,
    pub stop_via_control: bool,
    /// The target replaced its Python image; the collected profile is complete.
    pub exec_transition: bool,
    /// Attempts skipped because the deferred processor queue was full.
    pub dropped_iterations: u64,
}

impl SampleLoopResult {
    #[must_use]
    pub fn error_percentage(self) -> f64 {
        if self.total_attempts == 0 {
            0.0
        } else {
            self.error_count as f64 / self.total_attempts as f64 * 100.0
        }
    }
}

#[derive(Clone, Copy)]
/// Point-in-time values sent to a sampling progress frontend.
pub struct SamplingProgress {
    pub elapsed_secs: f64,
    pub sample_count: u64,
    pub attempts: u64,
    pub errors: u64,
    pub dropped_iterations: u64,
    pub pending_processing: u64,
    pub thread_count: u32,
    pub merge_errors: u64,
    pub tick: usize,
}

#[derive(Debug, thiserror::Error)]
/// Fatal failure in sampling-loop coordination.
pub enum SamplingError {
    #[error("profiling control failed: {0}")]
    Control(#[source] io::Error),
    #[error(transparent)]
    Probe(Box<ProbeError>),
    #[error("the profiling elapsed time exceeded the supported range")]
    ElapsedTimeOverflow,
    #[error("the profiling timestamp exceeded the supported range")]
    TimestampOverflow,
    #[error("could not reset native state after the target exec'd: {0}")]
    ExecReset(#[source] chronon::Error),
    #[error("native sample processing failed: {0}")]
    NativeProcessor(#[source] super::native_pipeline::NativePipelineError),
    #[cfg(target_os = "linux")]
    #[error("could not release a delayed thread stop: {0}")]
    ReleaseStop(#[source] chronon::Error),
}

impl From<ProbeError> for SamplingError {
    fn from(error: ProbeError) -> Self {
        Self::Probe(Box::new(error))
    }
}

#[derive(Debug, thiserror::Error)]
/// Failure under [`TargetPolicy::Probe`](super::sample_loop::TargetPolicy::Probe).
pub enum ProbeError {
    #[error("could not check whether the target process is alive: {0}")]
    Liveness(#[source] chronon_process::Error),
    #[error(transparent)]
    PermissionDenied(crate::SamplerError),
    #[error("sampling failed {attempts} consecutive times: {source}")]
    RepeatedFailure {
        attempts: u32,
        #[source]
        source: crate::SamplerError,
    },
}

/// Collector running on the sampling thread or on a native processor thread.
pub enum SamplingCollector {
    Inline {
        collector: Box<dyn Collector>,
        #[cfg(target_os = "linux")]
        deferred: DeferredSamples,
    },
    Deferred(NativePipeline),
}

#[derive(Debug, thiserror::Error)]
/// Failure while finalizing either collector mode.
pub enum SamplingFinishError {
    #[error(transparent)]
    Inline(#[from] io::Error),
    #[error(transparent)]
    Deferred(#[from] super::native_pipeline::NativePipelineError),
}

/// Result of one capture attempt, including queue-backpressure drops.
pub enum SampleCollection {
    /// Capture result and the number of target threads observed.
    Captured(chronon::Result<()>, u32),
    /// Queue drop. The result reports whether pending target stops were released.
    Dropped(chronon::Result<()>),
    Finished,
}

impl SamplingCollector {
    pub fn drain(
        &mut self,
        on_wait: impl FnMut(),
    ) -> Result<Option<NativePipelineStats>, NativePipelineError> {
        match self {
            Self::Inline { .. } => Ok(None),
            Self::Deferred(pipeline) => pipeline.drain(on_wait).map(Some),
        }
    }

    pub fn end_sampling(&mut self) {
        #[cfg(target_os = "linux")]
        if let Self::Inline { deferred, .. } = self {
            deferred.clear();
        }
    }

    /// Release state that cannot be retained across a collector snapshot.
    pub fn prepare_snapshot(
        &mut self,
        _unwinder: &mut InitializedAnyUnwinder,
    ) -> Result<(), SamplingError> {
        #[cfg(target_os = "linux")]
        {
            // A pending stop cannot be matched after snapshot work delays the
            // loop. Release it and discard its accumulated sample run together.
            self.clear_deferred();
            _unwinder
                .drain_and_release_outstanding_stops()
                .map_err(SamplingError::ReleaseStop)?;
        }
        Ok(())
    }

    pub fn pause_collection(&mut self, control: &mut SessionControl) -> bool {
        #[cfg(target_os = "linux")]
        if control.collection_enabled() {
            self.clear_deferred();
        }
        control.pause()
    }

    pub fn handle_exec_transition(
        &mut self,
        unwinder: &mut InitializedAnyUnwinder,
    ) -> Result<(), SamplingError> {
        unwinder
            .handle_exec_transition()
            .map_err(SamplingError::ExecReset)?;
        #[cfg(target_os = "linux")]
        self.clear_deferred();
        Ok(())
    }

    pub fn while_paused(
        &mut self,
        _unwinder: &mut InitializedAnyUnwinder,
    ) -> Result<(), SamplingError> {
        #[cfg(target_os = "linux")]
        _unwinder
            .drain_and_release_outstanding_stops()
            .map_err(SamplingError::ReleaseStop)?;
        Ok(())
    }

    pub fn snapshot(&mut self, output: &str) -> io::Result<()> {
        match self {
            Self::Inline { collector, .. } => collector.snapshot(output),
            Self::Deferred(pipeline) => pipeline.snapshot(output),
        }
    }

    pub fn supports_snapshot(&self) -> bool {
        match self {
            Self::Inline { collector, .. } => collector.supports_snapshot(),
            Self::Deferred(pipeline) => pipeline.supports_snapshot(),
        }
    }

    pub fn finish(self) -> Result<(), SamplingFinishError> {
        match self {
            Self::Inline { collector, .. } => collector.finish()?,
            Self::Deferred(pipeline) => pipeline.finish()?,
        }
        Ok(())
    }

    pub fn collect_iteration(
        &mut self,
        unwinder: &mut InitializedAnyUnwinder,
        current_timestamp_us: u64,
    ) -> SampleCollection {
        match self {
            Self::Inline {
                collector,
                #[cfg(target_os = "linux")]
                deferred,
            } => {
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
    fn clear_deferred(&mut self) {
        match self {
            Self::Inline { deferred, .. } => deferred.clear(),
            Self::Deferred(pipeline) => pipeline.clear_deferred(),
        }
    }

    /// Surface a stopped worker and release any target threads it left stopped.
    pub fn check_health(
        &mut self,
        _unwinder: &mut InitializedAnyUnwinder,
    ) -> Result<(), SamplingError> {
        let error = match self {
            Self::Inline { .. } => None,
            Self::Deferred(pipeline) => pipeline.take_error(),
        };
        let Some(error) = error else {
            return Ok(());
        };
        #[cfg(target_os = "linux")]
        _unwinder
            .drain_and_release_outstanding_stops()
            .map_err(SamplingError::ReleaseStop)?;
        Err(SamplingError::NativeProcessor(error))
    }

    pub fn sample_count(&self) -> u64 {
        match self {
            Self::Inline { collector, .. } => collector.sample_count(),
            Self::Deferred(pipeline) => pipeline.sample_count(),
        }
    }

    pub fn processing_progress(
        &self,
        unwinder: &InitializedAnyUnwinder,
        show_stats: bool,
    ) -> NativePipelineProgress {
        match self {
            Self::Inline { .. } => NativePipelineProgress {
                merge_errors: if show_stats {
                    unwinder.get_stats().ok().map_or(0, |stats| {
                        stats
                            .error_stats
                            .get(chronon_unwind::SampleErrorKind::MergeMissingEntryFrame)
                            + stats
                                .error_stats
                                .get(chronon_unwind::SampleErrorKind::MergeUnmappedEntryFrame)
                    })
                } else {
                    0
                },
                ..NativePipelineProgress::default()
            },
            Self::Deferred(pipeline) => {
                let mut progress = pipeline.progress();
                if !show_stats {
                    progress.merge_errors = 0;
                }
                progress
            }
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

/// Return elapsed profile time added to the session's epoch timestamp.
pub fn current_profile_timestamp(timing: &SampleTiming) -> Result<u64, SamplingError> {
    timing.clock.timestamp().map_err(|error| match error {
        chronon::timing::TimestampOverflow::Elapsed => SamplingError::ElapsedTimeOverflow,
        chronon::timing::TimestampOverflow::Timestamp => SamplingError::TimestampOverflow,
    })
}

impl super::sample_loop::CaptureSink for SamplingCollector {
    type Error = SamplingError;
    fn set_sample_interval_ns(&mut self, interval_ns: f64) -> Result<(), SamplingError> {
        match self {
            Self::Inline { collector, .. } => collector.set_sample_interval_ns(interval_ns),
            Self::Deferred(pipeline) => pipeline.set_sample_interval_ns(interval_ns),
        }
        Ok(())
    }
    fn collect_iteration(
        &mut self,
        u: &mut InitializedAnyUnwinder,
        t: &SampleTiming,
    ) -> Result<SampleCollection, SamplingError> {
        let timestamp = current_profile_timestamp(t)?;
        Ok(SamplingCollector::collect_iteration(self, u, timestamp))
    }
    fn sample_count(&self) -> u64 {
        self.sample_count()
    }
    fn supports_snapshot(&self) -> bool {
        self.supports_snapshot()
    }
    fn prepare_snapshot(&mut self, u: &mut InitializedAnyUnwinder) -> Result<(), SamplingError> {
        self.prepare_snapshot(u)
    }
    fn pause_collection(&mut self, c: &mut SessionControl) -> bool {
        self.pause_collection(c)
    }
    fn handle_exec_transition(
        &mut self,
        u: &mut InitializedAnyUnwinder,
    ) -> Result<(), SamplingError> {
        self.handle_exec_transition(u)
    }
    fn while_paused(&mut self, u: &mut InitializedAnyUnwinder) -> Result<(), SamplingError> {
        self.while_paused(u)
    }
    fn check_health(&mut self, u: &mut InitializedAnyUnwinder) -> Result<(), SamplingError> {
        self.check_health(u)
    }
    fn processing_progress(
        &self,
        u: &InitializedAnyUnwinder,
        stats: bool,
    ) -> NativePipelineProgress {
        self.processing_progress(u, stats)
    }
    fn end_sampling(&mut self) {
        self.end_sampling();
    }
}
