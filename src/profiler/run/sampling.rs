use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use chronon_formats::collectors::Collector;

use crate::profiler::run::control::{ControlTransition, SessionCommand, SessionControl};
#[cfg(target_os = "linux")]
use crate::profiler::run::DeferredSamples;
use crate::profiler::unwinder::{InitUnwinder, InitializedAnyUnwinder};

use super::lifecycle::{ProcessWatch, ProcessWatchError};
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

#[derive(Clone, Copy)]
pub(crate) enum SamplingEvent {
    Interrupted,
    Paused,
    PauseUnchanged,
    Resumed,
    ResumeUnchanged,
    Stopped,
    SnapshotUnsupported,
    SnapshotSequenceExhausted,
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

pub(crate) trait SamplingFrontend {
    fn initialize(&mut self);
    fn wants_progress(&self) -> bool;
    fn poll_command(&mut self) -> io::Result<Option<SessionCommand>>;
    fn snapshot(
        &mut self,
        control: &mut SessionControl,
        collector: &mut SamplingCollector,
    ) -> Result<(), SnapshotFailure>;
    fn event(&mut self, event: SamplingEvent);
    fn progress(&mut self, progress: SamplingProgress, timing: &SampleTiming);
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

    fn collect_iteration(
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
    fn clear_deferred(&mut self, inline: &mut DeferredSamples) {
        match self {
            Self::Inline(_) => inline.clear(),
            Self::Deferred(pipeline) => pipeline.clear_deferred(),
        }
    }

    fn processor_error(&mut self) -> Option<super::native_pipeline::NativePipelineError> {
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

    fn deferred_progress(&self) -> super::native_pipeline::NativePipelineProgress {
        match self {
            Self::Inline(_) => super::native_pipeline::NativePipelineProgress::default(),
            Self::Deferred(pipeline) => pipeline.progress(),
        }
    }
}

pub(crate) struct SampleLoopContext<'a, F> {
    pub(crate) timing: &'a SampleTiming,
    pub(crate) running: &'a AtomicBool,
    pub(crate) show_stats: bool,
    #[cfg(target_os = "linux")]
    pub(crate) defer_weighted_samples: bool,
    pub(crate) attach: chronon_process::ProcessAttachOptions,
    pub(crate) frontend: &'a mut F,
}

fn collect_sample_iteration(
    unwinder: &mut InitializedAnyUnwinder,
    collector: &mut dyn Collector,
    current_timestamp_us: u64,
    #[cfg(target_os = "linux")] deferred: &mut DeferredSamples,
) -> (chronon::Result<()>, u32) {
    #[cfg(not(target_os = "linux"))]
    let process_id = unwinder.pid();
    let mut thread_count = 0;
    let result = unwinder.for_each_thread_sample(|sample| {
        thread_count += 1;
        #[cfg(target_os = "linux")]
        deferred.collect(collector, current_timestamp_us, sample)?;
        #[cfg(not(target_os = "linux"))]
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

fn check_processor(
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

fn current_profile_timestamp(timing: &SampleTiming) -> Result<u64, SamplingError> {
    let elapsed_us = u64::try_from(timing.start_time.elapsed().as_micros())
        .map_err(|_| SamplingError::ElapsedTimeOverflow)?;
    timing
        .start_timestamp_us
        .checked_add(elapsed_us)
        .ok_or(SamplingError::TimestampOverflow)
}

#[inline]
fn wait_until_deadline(deadline: Instant) {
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

#[allow(
    clippy::cognitive_complexity,
    reason = "sampling timing and control form one state machine"
)]
pub(crate) fn sample_loop<F: SamplingFrontend>(
    unwinder: &mut InitializedAnyUnwinder,
    collector: &mut SamplingCollector,
    ctx: SampleLoopContext<'_, F>,
) -> Result<SampleLoopResult, SamplingError> {
    let SampleLoopContext {
        timing,
        running,
        show_stats,
        #[cfg(target_os = "linux")]
        defer_weighted_samples,
        attach,
        frontend,
    } = ctx;
    let mut result = SampleLoopResult::default();
    let mut last_progress_update = Instant::now();
    let mut progress_tick = 0usize;
    let mut last_thread_count = 0u32;
    let mut control = SessionControl::default();
    frontend.initialize();
    let wants_progress = frontend.wants_progress();
    let mut process_watch =
        ProcessWatch::with_options(unwinder.pid(), unwinder.allows_exec_transitions(), attach);
    #[cfg(target_os = "linux")]
    let sample_interval_us = timing
        .sample_interval
        .and_then(|interval| u64::try_from(interval.as_micros()).ok());
    #[cfg(target_os = "linux")]
    let mut deferred =
        DeferredSamples::new(unwinder.pid(), sample_interval_us, defer_weighted_samples);
    let mut next_sample_deadline = timing.sample_interval.map(|_| timing.start_time);

    loop {
        if timing
            .end_duration
            .is_some_and(|duration| timing.start_time.elapsed() >= duration)
        {
            tracing::debug!(target: "chronon::session", "sample_loop exit: duration limit reached");
            break;
        }
        if !running.load(Ordering::SeqCst) {
            tracing::debug!(target: "chronon::session", "sample_loop exit: interrupted");
            frontend.event(SamplingEvent::Interrupted);
            break;
        }

        if let Some(command) = frontend.poll_command().map_err(SamplingError::Control)? {
            match command {
                SessionCommand::Snapshot => {
                    if !collector.supports_snapshot() {
                        frontend.event(SamplingEvent::SnapshotUnsupported);
                    } else {
                        #[cfg(target_os = "linux")]
                        {
                            collector.clear_deferred(&mut deferred);
                            unwinder
                                .release_outstanding_stops()
                                .map_err(SamplingError::ReleaseStop)?;
                        }
                        if let Err(failure) = frontend.snapshot(&mut control, collector) {
                            match failure {
                                SnapshotFailure::RollBack { sequence, .. } => {
                                    control.rollback_snapshot(sequence);
                                }
                                SnapshotFailure::SequenceExhausted => {
                                    frontend.event(SamplingEvent::SnapshotSequenceExhausted);
                                }
                                SnapshotFailure::Preserve(_) => {}
                            }
                        }
                    }
                }
                SessionCommand::Resume => {
                    frontend.event(match control.apply(command) {
                        ControlTransition::Resumed => SamplingEvent::Resumed,
                        ControlTransition::AlreadyRunning => SamplingEvent::ResumeUnchanged,
                        _ => unreachable!("resume command returned a non-resume transition"),
                    });
                }
                SessionCommand::Pause => {
                    #[cfg(target_os = "linux")]
                    if control.collection_enabled() {
                        collector.clear_deferred(&mut deferred);
                    }
                    frontend.event(match control.apply(command) {
                        ControlTransition::Paused => SamplingEvent::Paused,
                        ControlTransition::AlreadyPaused => SamplingEvent::PauseUnchanged,
                        _ => unreachable!("pause command returned a non-pause transition"),
                    });
                }
                SessionCommand::Stop => {
                    let _ = control.apply(command);
                    tracing::debug!(target: "chronon::control", "sample_loop exit: stop via control channel");
                    frontend.event(SamplingEvent::Stopped);
                    result.stop_via_control = true;
                    break;
                }
            }
        }

        let mut check_authoritative_exit = |tag: &str| -> bool {
            if process_watch.poll_authoritative_exit() {
                tracing::debug!(
                    target: "chronon::session",
                    "sample_loop exit [{tag}]: authoritative watcher confirmed process gone (pid={})",
                    unwinder.pid()
                );
                true
            } else {
                false
            }
        };

        if check_authoritative_exit("pre-sleep") {
            break;
        }
        if let (Some(interval), Some(deadline)) = (timing.sample_interval, next_sample_deadline) {
            wait_until_deadline(deadline);
            next_sample_deadline =
                Some(advance_sample_deadline(deadline, Instant::now(), interval));
            if check_authoritative_exit("post-sleep") {
                break;
            }
        }

        if process_watch.check_exec_transition()? {
            unwinder
                .handle_exec_transition()
                .map_err(SamplingError::ExecReset)?;
            #[cfg(target_os = "linux")]
            collector.clear_deferred(&mut deferred);
        }
        check_processor(collector, unwinder)?;
        if !control.collection_enabled() {
            #[cfg(target_os = "linux")]
            unwinder
                .release_outstanding_stops()
                .map_err(SamplingError::ReleaseStop)?;
            if process_watch.should_stop_while_paused() {
                break;
            }
            continue;
        }

        let current_timestamp_us = current_profile_timestamp(timing)?;
        let work_start = Instant::now();
        let collection = collector.collect_iteration(
            unwinder,
            current_timestamp_us,
            #[cfg(target_os = "linux")]
            &mut deferred,
        );
        result.total_work_time_secs += work_start.elapsed().as_secs_f64();
        result.total_attempts += 1;
        let (sample_result, watch_thread_count) = match collection {
            SampleCollection::Captured(sample_result, thread_count) => {
                if sample_result.is_ok() {
                    result.successful_attempts += 1;
                }
                if thread_count > 0 {
                    last_thread_count = thread_count;
                }
                (sample_result, thread_count)
            }
            SampleCollection::Dropped(sample_result) => {
                result.dropped_iterations = result.dropped_iterations.saturating_add(1);
                (sample_result, 1)
            }
        };
        if process_watch.should_stop_after_sample_attempt(
            &sample_result,
            watch_thread_count,
            &mut result.error_count,
        ) {
            break;
        }
        check_processor(collector, unwinder)?;

        if wants_progress && last_progress_update.elapsed() >= Duration::from_millis(100) {
            last_progress_update = Instant::now();
            let deferred_progress = collector.deferred_progress();
            let merge_errors = if show_stats {
                if matches!(collector, SamplingCollector::Inline(_)) {
                    unwinder.get_stats().ok().map_or(0, |stats| {
                        stats
                            .error_stats
                            .get(chronon_unwind::SampleErrorKind::MergeTooManyPythonGroups)
                            + stats
                                .error_stats
                                .get(chronon_unwind::SampleErrorKind::MergeTooFewPythonGroups)
                            + stats
                                .error_stats
                                .get(chronon_unwind::SampleErrorKind::MergeUnmappedEntryFrame)
                    })
                } else {
                    deferred_progress.merge_errors
                }
            } else {
                0
            };
            frontend.progress(
                SamplingProgress {
                    elapsed_secs: timing.start_time.elapsed().as_secs_f64(),
                    sample_count: collector.sample_count(),
                    attempts: result.total_attempts,
                    errors: result
                        .error_count
                        .saturating_add(deferred_progress.failed_iterations),
                    dropped_iterations: result.dropped_iterations,
                    pending_processing: deferred_progress.pending_iterations,
                    thread_count: last_thread_count,
                    merge_errors,
                    tick: progress_tick,
                },
                timing,
            );
            progress_tick = progress_tick.wrapping_add(1);
        }
    }
    Ok(result)
}
