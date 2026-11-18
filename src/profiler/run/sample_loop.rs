//! The one sampling loop shared by every frontend (CLI, Python binding).
//!
//! Frontends supply commands, render events and progress, and write
//! snapshots; sinks store what each attempt captured. Pacing, exit detection,
//! failure handling, exec transitions, pause handling and collector health
//! stay here, selected by a [`LoopPolicy`], so every consumer runs the same
//! state machine.

use std::fmt;
use std::time::{Duration, Instant};

use super::control::{SessionCommand, SessionControl};
use super::lifecycle::{ProcessWatch, ProcessWatchError};
use super::native_pipeline::NativePipelineProgress;
use super::sampling::{
    self, ProbeError, SampleCollection, SampleLoopResult, SampleTiming, SamplingCollector,
    SamplingError, SamplingProgress,
};
use crate::profiler::unwinder::{InitUnwinder, InitializedAnyUnwinder};

const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

/// State changes a frontend may want to report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoopEvent {
    Interrupted,
    Resumed,
    Paused,
    StoppedViaControl,
    SnapshotUnsupported,
    SamplingRateLow {
        requested_interval: Duration,
        observed_interval: Duration,
    },
    ExecTransition {
        pid: i32,
        previous: String,
        current: String,
    },
}

/// How the loop spaces capture attempts `timing.sample_interval` apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pacing {
    /// Wait for fixed deadlines; a slow attempt does not delay later ones.
    Deadline,
    /// Sleep one full interval before every attempt after the first.
    SleepAfterSample,
}

/// How the loop detects target exit and treats failed attempts.
#[derive(Clone, Copy)]
pub enum TargetPolicy {
    /// Authoritative exit watching, exec-transition checks, and error-count
    /// based exit confirmation after failed attempts.
    Watch(chronon_process::ProcessAttachOptions),
    /// Probe process liveness before each attempt. Permission failures stop
    /// at once; other failures stop after `max_consecutive_failures` in a row.
    Probe { max_consecutive_failures: u32 },
}

/// When frontend commands are polled relative to pacing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandPoll {
    BeforePacing,
    AfterPacing,
}

/// Loop behavior that differs between frontends.
#[derive(Clone, Copy)]
pub struct LoopPolicy {
    pub pacing: Pacing,
    pub target: TargetPolicy,
    pub commands: CommandPoll,
}

/// Where one capture attempt goes, plus the collector hooks the loop drives.
///
/// Only [`Self::collect_iteration`] and [`Self::sample_count`] are required;
/// the other hooks default to a sink without deferred work or held thread stops.
pub trait CaptureSink {
    type Error: From<SamplingError>;

    /// Capture and store one attempt, reading `timing` for its timestamp.
    fn collect_iteration(
        &mut self,
        unwinder: &mut InitializedAnyUnwinder,
        timing: &SampleTiming,
    ) -> Result<SampleCollection, Self::Error>;

    fn sample_count(&self) -> u64;

    fn set_sample_interval_ns(&mut self, _interval_ns: f64) -> Result<(), Self::Error> {
        Ok(())
    }

    fn before_sample(&mut self) -> Result<bool, Self::Error> {
        Ok(true)
    }

    fn supports_snapshot(&self) -> bool {
        true
    }

    /// Release state that cannot be retained across a snapshot.
    fn prepare_snapshot(
        &mut self,
        _unwinder: &mut InitializedAnyUnwinder,
    ) -> Result<(), Self::Error> {
        Ok(())
    }

    fn pause_collection(&mut self, control: &mut SessionControl) -> bool {
        control.pause()
    }

    fn handle_exec_transition(
        &mut self,
        unwinder: &mut InitializedAnyUnwinder,
    ) -> Result<(), Self::Error> {
        unwinder
            .handle_exec_transition()
            .map_err(SamplingError::ExecReset)?;
        Ok(())
    }

    fn while_paused(&mut self, _unwinder: &mut InitializedAnyUnwinder) -> Result<(), Self::Error> {
        Ok(())
    }

    /// Surface a failed background worker.
    fn check_health(&mut self, _unwinder: &mut InitializedAnyUnwinder) -> Result<(), Self::Error> {
        Ok(())
    }

    fn processing_progress(
        &self,
        _unwinder: &InitializedAnyUnwinder,
        _show_stats: bool,
    ) -> NativePipelineProgress {
        NativePipelineProgress::default()
    }

    /// Clear pending deferred work once sampling ends.
    fn end_sampling(&mut self) {}
}

/// Presentation and transport hooks for [`sample_loop`].
pub trait SamplingFrontend<S = SamplingCollector> {
    /// Whether the run should end before the next attempt (Ctrl-C, cancellation).
    fn interrupted(&self) -> bool;
    /// Whether [`Self::progress`] should be called (every ~100 ms).
    fn wants_progress(&self) -> bool {
        false
    }
    /// Show-stats flag forwarded to native processing progress.
    fn show_stats(&self) -> bool {
        false
    }
    /// Next pending control command, if any.
    fn poll_command(&mut self, now: Instant) -> std::io::Result<Option<SessionCommand>>;
    fn progress(&mut self, _progress: SamplingProgress, _timing: &SampleTiming) {}
    fn event(&mut self, _event: LoopEvent) {}
    /// Write a snapshot of `collector`; the loop already released pending stops.
    fn snapshot(
        &mut self,
        control: &mut SessionControl,
        collector: &mut S,
    ) -> Result<String, String>;
    /// Acknowledge a command to whoever sent it.
    fn respond(
        &mut self,
        _command: SessionCommand,
        _outcome: Result<Option<&str>, &dyn fmt::Display>,
    ) {
    }
}

/// Collect samples until the duration, process lifetime, or control state ends the run.
pub fn sample_loop<S: CaptureSink>(
    unwinder: &mut InitializedAnyUnwinder,
    collector: &mut S,
    timing: &SampleTiming,
    policy: LoopPolicy,
    frontend: &mut dyn SamplingFrontend<S>,
) -> Result<SampleLoopResult, S::Error> {
    let result = run(unwinder, collector, timing, policy, frontend);
    // Clear pending deferred work on both the success and error paths.
    collector.end_sampling();
    result
}

/// Exit detection and failure bookkeeping for one [`TargetPolicy`].
enum TargetState {
    Watch(Box<ProcessWatch>),
    Probe {
        max_consecutive_failures: u32,
        consecutive_failures: u32,
    },
}

impl TargetState {
    fn new(policy: TargetPolicy, unwinder: &InitializedAnyUnwinder) -> Self {
        match policy {
            TargetPolicy::Watch(attach) => Self::Watch(Box::new(ProcessWatch::with_options(
                unwinder.pid(),
                unwinder.allows_exec_transitions(),
                attach,
            ))),
            TargetPolicy::Probe {
                max_consecutive_failures,
            } => Self::Probe {
                max_consecutive_failures,
                consecutive_failures: 0,
            },
        }
    }

    /// Whether the target is known to be gone.
    fn exited(&mut self, pid: i32, tag: &str) -> Result<bool, SamplingError> {
        match self {
            Self::Watch(watch) => {
                if watch.poll_authoritative_exit_due() {
                    tracing::debug!(
                        target: "chronon::session",
                        "sample_loop exit [{tag}]: authoritative watcher confirmed process gone (pid={pid})"
                    );
                    return Ok(true);
                }
                Ok(false)
            }
            Self::Probe { .. } => {
                let liveness =
                    chronon_process::state::process_liveness(chronon_process::Pid::from_raw(pid))
                        .map_err(ProbeError::Liveness)?;
                Ok(liveness == chronon_process::state::ProcessLiveness::Gone)
            }
        }
    }

    /// Whether the loop should stop after an attempt with `sample_result`.
    fn stop_after_attempt(
        &mut self,
        sample_result: crate::Result<()>,
        thread_count: u32,
        error_count: &mut u64,
    ) -> Result<bool, ProbeError> {
        match self {
            Self::Watch(watch) => Ok(watch.should_stop_after_sample_attempt(
                &sample_result,
                thread_count,
                error_count,
            )),
            Self::Probe {
                max_consecutive_failures,
                consecutive_failures,
            } => {
                let Err(error) = sample_result else {
                    *consecutive_failures = 0;
                    return Ok(false);
                };
                let error = crate::api::map_sample_error(error);
                if error.is_permission_denied() {
                    return Err(ProbeError::PermissionDenied(error));
                }
                *consecutive_failures += 1;
                if *consecutive_failures < *max_consecutive_failures {
                    return Ok(false);
                }
                Err(ProbeError::RepeatedFailure {
                    attempts: *max_consecutive_failures,
                    source: error,
                })
            }
        }
    }
}

#[allow(
    clippy::cognitive_complexity,
    reason = "sampling timing and control form one state machine"
)]
fn run<S: CaptureSink>(
    unwinder: &mut InitializedAnyUnwinder,
    collector: &mut S,
    timing: &SampleTiming,
    policy: LoopPolicy,
    frontend: &mut dyn SamplingFrontend<S>,
) -> Result<SampleLoopResult, S::Error> {
    let mut result = SampleLoopResult::default();
    let mut last_progress_update = Instant::now();
    let mut progress_tick = 0usize;
    let mut last_thread_count = 0u32;
    let mut session_control = SessionControl::default();
    let wants_progress = frontend.wants_progress();
    let show_stats = frontend.show_stats();
    let pid = unwinder.pid();
    let mut target = TargetState::new(policy.target, unwinder);
    let mut next_sample_deadline = timing.sample_interval.map(|_| timing.clock.started_at);
    let mut needs_sleep = false;
    let mut previous_capture: Option<Instant> = None;
    let (mut elapsed_ns, mut intervals) = (0.0, 0_u64);
    let mut interval_ns = timing
        .sample_interval
        .map_or(1_000.0, |d| d.as_nanos() as f64);

    loop {
        if timing.clock.expired(timing.end_duration) {
            tracing::debug!(target: "chronon::session", "sample_loop exit: duration limit reached");
            break;
        }
        if frontend.interrupted() {
            tracing::debug!(target: "chronon::session", "sample_loop exit: interrupted");
            frontend.event(LoopEvent::Interrupted);
            break;
        }

        // Apply pause, resume, snapshot, and stop before waiting for the
        // next capture deadline, unless the policy polls after pacing.
        if policy.commands == CommandPoll::BeforePacing
            && handle_command(
                unwinder,
                collector,
                &mut session_control,
                &mut result,
                &mut previous_capture,
                frontend,
            )?
        {
            break;
        }

        if target.exited(pid, "pre-sleep")? {
            break;
        }
        match policy.pacing {
            Pacing::Deadline => {
                if let (Some(interval), Some(deadline)) =
                    (timing.sample_interval, next_sample_deadline)
                {
                    sampling::wait_until_deadline(deadline);
                    next_sample_deadline = Some(sampling::advance_sample_deadline(
                        deadline,
                        Instant::now(),
                        interval,
                    ));
                    if target.exited(pid, "post-sleep")? {
                        break;
                    }
                }
            }
            Pacing::SleepAfterSample => {
                if let Some(interval) = timing.sample_interval.filter(|_| needs_sleep) {
                    std::thread::park_timeout(interval);
                    if frontend.interrupted() {
                        break;
                    }
                }
                needs_sleep = true;
            }
        }

        if policy.commands == CommandPoll::AfterPacing
            && handle_command(
                unwinder,
                collector,
                &mut session_control,
                &mut result,
                &mut previous_capture,
                frontend,
            )?
        {
            break;
        }

        if let TargetState::Watch(watch) = &mut target {
            match watch.check_exec_transition() {
                Ok(true) => collector.handle_exec_transition(unwinder)?,
                Ok(false) => {}
                Err(ProcessWatchError::ExecTransition {
                    pid,
                    previous,
                    current,
                }) => {
                    frontend.event(LoopEvent::ExecTransition {
                        pid,
                        previous,
                        current,
                    });
                    result.exec_transition = true;
                    break;
                }
            }
        }
        collector.check_health(unwinder)?;
        if !session_control.collection_enabled() {
            previous_capture = None;
            // Deferred collectors can still hold stopped threads. Let the
            // collector release them while normal capture is paused.
            collector.while_paused(unwinder)?;
            if let TargetState::Watch(watch) = &mut target {
                if watch.should_stop_while_paused() {
                    break;
                }
            }
            continue;
        }

        if !collector.before_sample()? {
            break;
        }
        let work_start = Instant::now();
        if let Some(previous) = previous_capture.replace(work_start) {
            elapsed_ns += work_start.duration_since(previous).as_nanos() as f64;
            intervals += 1;
            interval_ns = elapsed_ns / intervals as f64;
        }
        collector.set_sample_interval_ns(interval_ns)?;
        let collection = collector.collect_iteration(unwinder, timing)?;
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
                // A dropped iteration did not inspect the target's thread
                // list. Keep the count nonzero so it cannot confirm exit.
                (sample_result, 1)
            }
            SampleCollection::Finished => {
                result.successful_attempts += 1;
                break;
            }
        };
        if matches!(&sample_result, Err(chronon::Error::ExecTransition)) {
            collector.handle_exec_transition(unwinder)?;
            tracing::debug!(target: "chronon::session", pid = unwinder.pid(),
                "continuing after exec transition observed by ptrace");
            if let TargetState::Watch(watch) = &mut target {
                watch.acknowledge_exec_transition();
            }
            previous_capture = None;
            continue;
        }
        if target
            .stop_after_attempt(sample_result, watch_thread_count, &mut result.error_count)
            .map_err(SamplingError::from)?
        {
            break;
        }
        collector.check_health(unwinder)?;

        if wants_progress && last_progress_update.elapsed() >= PROGRESS_INTERVAL {
            last_progress_update = Instant::now();
            let processing = collector.processing_progress(unwinder, show_stats);
            frontend.progress(
                SamplingProgress {
                    elapsed_secs: timing.clock.started_at.elapsed().as_secs_f64(),
                    sample_count: collector.sample_count(),
                    attempts: result.total_attempts,
                    errors: result
                        .error_count
                        .saturating_add(processing.failed_iterations),
                    dropped_iterations: result.dropped_iterations,
                    pending_processing: processing.pending_iterations,
                    thread_count: last_thread_count,
                    merge_errors: processing.merge_errors,
                    tick: progress_tick,
                },
                timing,
            );
            progress_tick = progress_tick.wrapping_add(1);
        }
    }
    if let Some(requested) = timing.sample_interval {
        if elapsed_ns >= 1e9 && intervals >= 10 && requested.as_nanos() as f64 / interval_ns < 0.8 {
            frontend.event(LoopEvent::SamplingRateLow {
                requested_interval: requested,
                observed_interval: Duration::from_secs_f64(interval_ns / 1e9),
            });
        }
    }
    Ok(result)
}

/// Apply one pending frontend command. Returns `true` when the loop must stop.
fn handle_command<S: CaptureSink>(
    unwinder: &mut InitializedAnyUnwinder,
    collector: &mut S,
    session_control: &mut SessionControl,
    result: &mut SampleLoopResult,
    previous_capture: &mut Option<Instant>,
    frontend: &mut dyn SamplingFrontend<S>,
) -> Result<bool, S::Error> {
    let Some(command) = frontend
        .poll_command(Instant::now())
        .map_err(SamplingError::Control)?
    else {
        return Ok(false);
    };
    match command {
        SessionCommand::Snapshot => {
            *previous_capture = None;
            let outcome = if collector.supports_snapshot() {
                collector.prepare_snapshot(unwinder)?;
                frontend.snapshot(session_control, collector)
            } else {
                frontend.event(LoopEvent::SnapshotUnsupported);
                Err("local snapshots are unavailable for Pyroscope streaming".to_owned())
            };
            match &outcome {
                Ok(detail) => frontend.respond(command, Ok(Some(detail))),
                Err(error) => frontend.respond(command, Err(error)),
            }
        }
        SessionCommand::Resume => {
            if session_control.resume() {
                frontend.event(LoopEvent::Resumed);
            }
            frontend.respond(command, Ok(None));
        }
        SessionCommand::Pause => {
            if collector.pause_collection(session_control) {
                frontend.event(LoopEvent::Paused);
            }
            // The reply may wait for worker profilers. Release target threads
            // before the frontend can block on those workers.
            collector.while_paused(unwinder)?;
            frontend.respond(command, Ok(None));
        }
        SessionCommand::Stop => {
            tracing::debug!(target: "chronon::control", "sample_loop exit: stop via control channel");
            frontend.event(LoopEvent::StoppedViaControl);
            result.stop_via_control = true;
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_failure_limit_counts_consecutive_failures_and_resets_after_success() {
        let mut target = TargetState::Probe {
            max_consecutive_failures: 100,
            consecutive_failures: 0,
        };
        let mut errors = 0;
        for _ in 0..99 {
            assert!(!target
                .stop_after_attempt(Err(crate::Error::NativeUnwinderUnavailable), 0, &mut errors)
                .unwrap());
        }
        assert!(!target.stop_after_attempt(Ok(()), 1, &mut errors).unwrap());
        for _ in 0..99 {
            assert!(!target
                .stop_after_attempt(Err(crate::Error::NativeUnwinderUnavailable), 0, &mut errors)
                .unwrap());
        }
        let error = target
            .stop_after_attempt(Err(crate::Error::NativeUnwinderUnavailable), 0, &mut errors)
            .unwrap_err();
        assert!(matches!(
            error,
            ProbeError::RepeatedFailure { attempts: 100, .. }
        ));
        assert_eq!(error.to_string(), "sampling failed 100 consecutive times: failed to collect sample: native unwinder is unavailable");
    }

    #[test]
    fn python_permission_failure_stops_on_the_first_attempt() {
        let mut target = TargetState::Probe {
            max_consecutive_failures: 100,
            consecutive_failures: 0,
        };
        let error = chronon_process::Error::permission_denied("ptrace denied").into();
        assert!(matches!(
            target.stop_after_attempt(Err(error), 0, &mut 0),
            Err(ProbeError::PermissionDenied(_))
        ));
    }
}
