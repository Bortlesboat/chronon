//! Core startup probe loop and the helpers it composes.
//!
//! The loop runs after we spawn and trace a target process, before steady-
//! state sampling starts. The goal is to decide "is Python unwindable yet?"
//! quickly and reliably, then hand off to the normal sampling path.

use std::time::{Duration, Instant};

use chronon::Error as ChrononError;
use chronon_suspend::spawn_tracing::{SpawnTraceConfig, SpawnTraceError};

use super::discovery::{
    process_has_loaded_libpython, python_child_pids, try_create_direct_child_target,
    DirectChildProbe,
};
use super::error::StartupError;
use super::event::{StartupEvent, StartupEventSource};
use super::types::{
    ForkedChildPolicy, StartupProbeContext, StartupProbeDeadline, StartupProbeFailure,
    StartupResult, StartupTarget,
};

/// Interval between unwinder-creation attempts during startup probing.
const STARTUP_PROBE_RETRY_INTERVAL: Duration = Duration::from_millis(1);
/// Minimum interval between repeated debug progress updates while startup is
/// still waiting for Python readiness.
const STARTUP_DEBUG_PROGRESS_INTERVAL: Duration = Duration::from_millis(250);
/// How long to wait for a ptrace-stop when forcing one during detach cleanup.
pub(super) const STARTUP_DETACH_STOP_TIMEOUT: Duration = Duration::from_millis(250);

/// Throttle interval for forked-child probing inside the startup loop.
///
/// `python_child_pids` reads `/proc/<root>/task/<root>/children` and then,
/// for every candidate, reads `/proc/<pid>/exe` and `/proc/<pid>/maps` to
/// classify it. Calling this every 1 ms (the startup-probe interval) burns
/// roughly an order of magnitude more syscalls than needed during the typical
/// ~100-200 ms wrapper-fork window.
const CHILD_PROBE_INTERVAL: Duration = Duration::from_millis(10);

/// Number of consecutive child probes that must observe the same Python
/// candidate set before the startup loop acts on it.
///
/// A wrapper that forks N Python children does so back-to-back, but each
/// child's `execve` completes a few milliseconds apart. The first probe
/// after the earliest `execve` sees just one Python child even though more
/// are about to appear; committing on that probe attaches to one of N
/// siblings and the multi-fork rejection at
/// [`super::error::multiple_python_children_error`] never fires. Requiring
/// the set to repeat across `STABILITY_PROBES * CHILD_PROBE_INTERVAL`
/// (~30 ms) gives late siblings time to show up, at the cost of an extra
/// probe of startup latency on the legitimate single-Python-child path.
const PYTHON_CHILDREN_STABILITY_PROBES: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartupReadinessReason {
    NotPython,
    PermissionDenied,
    ProcessGone,
    InvalidData,
    RuntimeError,
    OsError,
    MemoryRead,
    MemoryWrite,
    BufferBounds,
    MergeAlignment,
    Io,
}

impl StartupReadinessReason {
    fn classify(err: &ChrononError) -> Self {
        fn root_cause(err: &ChrononError) -> &ChrononError {
            match err {
                ChrononError::WithContext { source, .. } => root_cause(source.as_ref()),
                other => other,
            }
        }

        match root_cause(err) {
            ChrononError::NotPython(_) => Self::NotPython,
            ChrononError::PermissionDenied(_) => Self::PermissionDenied,
            ChrononError::ProcessNotFound(_) => Self::ProcessGone,
            ChrononError::InvalidData(_) => Self::InvalidData,
            ChrononError::RuntimeError(_) => Self::RuntimeError,
            ChrononError::OsError(_) => Self::OsError,
            ChrononError::MemoryRead { .. } => Self::MemoryRead,
            ChrononError::MemoryWrite { .. } => Self::MemoryWrite,
            ChrononError::BufferBoundsError { .. } => Self::BufferBounds,
            ChrononError::NativePythonMergeAlignmentFailed { .. } => Self::MergeAlignment,
            ChrononError::Io(_) => {
                if err.is_process_gone() {
                    Self::ProcessGone
                } else if err.is_permission_denied() {
                    Self::PermissionDenied
                } else {
                    Self::Io
                }
            }
            ChrononError::WithContext { .. } => unreachable!("root_cause removes context"),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::NotPython => "not_python",
            Self::PermissionDenied => "permission_denied",
            Self::ProcessGone => "process_gone",
            Self::InvalidData => "invalid_data",
            Self::RuntimeError => "runtime_error",
            Self::OsError => "os_error",
            Self::MemoryRead => "memory_read",
            Self::MemoryWrite => "memory_write",
            Self::BufferBounds => "buffer_bounds",
            Self::MergeAlignment => "merge_alignment",
            Self::Io => "io",
        }
    }
}

#[derive(Debug)]
struct StartupDebugProgress {
    started_at: Instant,
    last_reported_at: Option<Instant>,
    last_reason: Option<StartupReadinessReason>,
}

impl StartupDebugProgress {
    fn new() -> Self {
        Self {
            started_at: Instant::now(),
            last_reported_at: None,
            last_reason: None,
        }
    }

    fn record_not_ready(&mut self, pid: i32, attempt: usize, err: &ChrononError) {
        let now = Instant::now();
        let reason = StartupReadinessReason::classify(err);
        let should_report = attempt == 1
            || self.last_reason != Some(reason)
            || self
                .last_reported_at
                .is_none_or(|last| now.duration_since(last) >= STARTUP_DEBUG_PROGRESS_INTERVAL);

        if should_report {
            tracing::debug!(
                target: "chronon::startup::probe",
                pid,
                attempt,
                elapsed_ms = now.duration_since(self.started_at).as_millis(),
                reason = reason.as_str(),
                error = %err,
                "startup still waiting for Python readiness"
            );
            self.last_reported_at = Some(now);
            self.last_reason = Some(reason);
        }
    }
}

/// Outcome of the startup loop state machine.
#[derive(Debug, PartialEq, Eq)]
enum StartupLoopOutcome {
    /// Python detected and `try_create` returned `true`.
    Created,
    /// Hard deadline expired without creating an unwinder.
    TimedOut,
}

#[derive(Debug, PartialEq, Eq)]
enum StartupLoopAction {
    RetryNow,
    SleepUntilNextSample,
    Fail(StartupError),
}

pub(super) struct StartupProbeResult {
    outcome: StartupLoopOutcome,
    target: Option<StartupTarget>,
    last_python_err: Option<String>,
    last_permission_err: Option<String>,
}

/// Accumulates the most recent unwinder-creation failure seen during probing,
/// keeping the first permission-denied error sticky so the timeout fallback can
/// classify it correctly. Shared between the root-pid and forked-child paths
/// so both produce identically-shaped diagnostics.
#[derive(Default)]
struct ProbeErrors {
    last_python: Option<String>,
    last_permission: Option<String>,
}

impl ProbeErrors {
    fn record(&mut self, err: &ChrononError) {
        let rendered = err.to_string();
        if err.is_permission_denied() && self.last_permission.is_none() {
            self.last_permission = Some(rendered.clone());
        }
        self.last_python = Some(rendered);
    }
}

/// Records consecutive observations of identical Python-child candidate
/// sets so the startup loop only commits to a child after the wrapper's
/// fork+execve window has settled.
struct CandidateStability {
    last_set: Vec<i32>,
    consecutive_runs: usize,
    required_runs: usize,
}

impl CandidateStability {
    fn new(required_runs: usize) -> Self {
        Self {
            last_set: Vec::new(),
            consecutive_runs: 0,
            required_runs,
        }
    }

    /// Record `candidates` and return true once the same set has been
    /// observed `required_runs` times in a row.
    fn observe(&mut self, candidates: &[i32]) -> bool {
        if self.last_set.as_slice() == candidates {
            self.consecutive_runs = self.consecutive_runs.saturating_add(1);
        } else {
            self.last_set.clear();
            self.last_set.extend_from_slice(candidates);
            self.consecutive_runs = 1;
        }
        self.consecutive_runs >= self.required_runs
    }
}

fn transition_for_event(event: StartupEvent) -> StartupLoopAction {
    match event {
        StartupEvent::Exec => StartupLoopAction::RetryNow,
        StartupEvent::Idle => StartupLoopAction::SleepUntilNextSample,
        StartupEvent::ProcessGone(err) => StartupLoopAction::Fail(err),
    }
}

fn log_startup_exec_observation(pid: i32, attempt: usize) {
    let detected_kind = super::discovery::classify_process_executable(pid);
    match chronon_process::state::process_image_identity(pid) {
        Some(image) => tracing::debug!(
            target: "chronon::startup::probe",
            pid,
            attempt,
            current_image = %image,
            detected_kind = ?detected_kind,
            "startup observed exec; retrying immediately"
        ),
        None => tracing::debug!(
            target: "chronon::startup::probe",
            pid,
            attempt,
            detected_kind = ?detected_kind,
            "startup observed exec; current image unavailable; retrying immediately"
        ),
    }
}

/// Core startup loop state machine, decoupled from unwinder creation
/// so it can be unit-tested with a mock event source.
///
/// `try_create` attempts unwinder creation and returns `true` on success.
///
/// Context for future readers:
/// This loop runs after we spawn and trace a target process, before steady-state
/// sampling starts. The goal is to decide "is Python unwindable yet?" quickly and
/// reliably, then hand off to the normal sampling path.
///
/// This path intentionally does not use breakpoint-driven loader readiness.
/// During process startup the relevant libraries may not be mapped yet, loader
/// event ordering differs across Linux and macOS, and embedded Python can
/// appear later via `dlopen("libpython")` without an `exec`. Treating
/// `try_create` as the readiness oracle keeps the retry cadence, timeout
/// handling, and fallback behavior in one place.
///
/// Failed `try_create` attempts are therefore expected during startup. They
/// usually mean "runtime not initialized yet" rather than "profiling is
/// impossible", so this loop retries until success, timeout, or process exit.
fn run_startup_loop_core(
    source: &mut impl StartupEventSource,
    retry_interval: Duration,
    deadlines: &StartupProbeDeadline,
    mut try_create: impl FnMut(i32, usize) -> StartupResult<bool>,
) -> StartupResult<StartupLoopOutcome> {
    let pid = source.pid_raw();
    let mut attempts = 0usize;
    tracing::debug!(
        target: "chronon::startup::probe",
        pid,
        ?retry_interval,
        "startup probe loop starting"
    );
    tracing::trace!(
        target: "chronon::startup::probe",
        pid,
        "resuming tracee for startup probing"
    );
    source.resume()?;

    while !deadlines.is_expired() {
        attempts += 1;
        tracing::trace!(
            target: "chronon::startup::probe",
            pid,
            attempt = attempts,
            "startup probe attempt"
        );
        if try_create(pid, attempts)? {
            tracing::debug!(
                target: "chronon::startup::probe",
                pid,
                attempts,
                "startup probing succeeded"
            );
            return Ok(StartupLoopOutcome::Created);
        }
        let event = source.poll_event()?;
        tracing::trace!(
            target: "chronon::startup::probe",
            pid,
            attempt = attempts,
            ?event,
            "startup event polled"
        );
        match transition_for_event(event) {
            StartupLoopAction::RetryNow => {
                log_startup_exec_observation(pid, attempts);
                continue;
            }
            StartupLoopAction::SleepUntilNextSample => {
                tracing::trace!(
                    target: "chronon::startup::probe",
                    pid,
                    attempt = attempts,
                    ?retry_interval,
                    "startup idle; sleeping before retry"
                );
                std::thread::sleep(retry_interval);
            }
            StartupLoopAction::Fail(err) => {
                tracing::debug!(
                    target: "chronon::startup::probe",
                    pid,
                    attempt = attempts,
                    error = %err,
                    "startup probing failed due to process event"
                );
                return Err(err);
            }
        }
    }
    tracing::debug!(
        target: "chronon::startup::probe",
        pid,
        attempts,
        "startup probe loop timed out"
    );
    Ok(StartupLoopOutcome::TimedOut)
}

/// Production wrapper: runs the startup loop and handles unwinder creation / fallback.
pub(super) fn probe_startup(
    source: &mut impl StartupEventSource,
    context: StartupProbeContext<'_>,
    deadlines: &StartupProbeDeadline,
) -> StartupResult<StartupProbeResult> {
    let pid = source.pid_raw();
    let forked_child_policy = context.forked_child_policy();
    tracing::debug!(
        target: "chronon::startup::probe",
        pid,
        executable = context.executable,
        launch_kind = ?context.launch_kind,
        direct_binary_launch = context.direct_binary_launch,
        mode = context.opts.capture.mode.name(),
        startup_timeout = ?context.startup_timeout(),
        retry_interval = ?STARTUP_PROBE_RETRY_INTERVAL,
        "startup probing configured"
    );
    if forked_child_policy.should_follow() {
        tracing::debug!(
            target: "chronon::startup::children",
            root_pid = pid,
            probe_interval_ms = CHILD_PROBE_INTERVAL.as_millis() as u64,
            "fork-following enabled; scanning wrapper's direct children for a Python target"
        );
    }
    let mut target = None;
    let mut errors = ProbeErrors::default();
    let mut progress = StartupDebugProgress::new();
    let mut last_child_probe: Option<Instant> = None;
    let mut last_logged_candidates: Option<Vec<i32>> = None;
    let mut candidate_stability = CandidateStability::new(PYTHON_CHILDREN_STABILITY_PROBES);
    let outcome = run_startup_loop_core(
        source,
        STARTUP_PROBE_RETRY_INTERVAL,
        deadlines,
        |pid, attempt| {
            match context.create_unwinder(pid) {
                Ok(unwinder) => {
                    tracing::debug!(
                        target: "chronon::startup::probe",
                        pid,
                        "startup unwinder creation succeeded"
                    );
                    target = Some(StartupTarget::new(pid, unwinder));
                    return Ok(true);
                }
                Err(e) => {
                    progress.record_not_ready(pid, attempt, &e);
                    tracing::trace!(
                        target: "chronon::startup::probe",
                        pid,
                        error = %e,
                        "startup unwinder creation not ready yet"
                    );
                    errors.record(&e);
                }
            }

            let now = Instant::now();
            let should_probe_children = forked_child_policy.should_follow()
                && last_child_probe.is_none_or(|t| now.duration_since(t) >= CHILD_PROBE_INTERVAL);
            if should_probe_children {
                last_child_probe = Some(now);
                let candidates = python_child_pids(pid);
                // Log only on transitions so the debug stream tells the
                // story (saw nothing → saw [123] → promoted) without
                // re-firing every CHILD_PROBE_INTERVAL on a steady state.
                if last_logged_candidates.as_deref() != Some(candidates.as_slice()) {
                    tracing::debug!(
                        target: "chronon::startup::children",
                        root_pid = pid,
                        candidates = ?candidates,
                        "wrapper Python candidate set changed"
                    );
                    last_logged_candidates = Some(candidates.clone());
                }
                let stable = candidate_stability.observe(&candidates);
                if stable && !candidates.is_empty() {
                    match try_create_direct_child_target(pid, &candidates, context)? {
                        DirectChildProbe::Selected(child_target) => {
                            tracing::debug!(
                                target: "chronon::startup::children",
                                root_pid = pid,
                                child_pid = child_target.pid,
                                "startup selected forked Python child"
                            );
                            target = Some(*child_target);
                            return Ok(true);
                        }
                        DirectChildProbe::NotReady(err) => errors.record(&err),
                        DirectChildProbe::NoCandidates => {}
                    }
                }
            }

            Ok(false)
        },
    )?;
    Ok(StartupProbeResult {
        outcome,
        target,
        last_python_err: errors.last_python,
        last_permission_err: errors.last_permission,
    })
}

pub(super) fn finish_startup_probe(
    pid: i32,
    context: StartupProbeContext<'_>,
    probe: StartupProbeResult,
) -> StartupResult<StartupTarget> {
    match probe.outcome {
        StartupLoopOutcome::Created => {
            tracing::debug!(
                target: "chronon::startup::probe",
                pid,
                "startup probing completed successfully"
            );
            Ok(probe.target.expect(
                "run_startup_loop_core returned Created but unwinder closure was never called",
            ))
        }
        StartupLoopOutcome::TimedOut => {
            // For wrapper-following runs, the wrapper itself is by definition
            // not Python — diagnosing against its PID just tells the user
            // "/bin/sh is not a Python interpreter" and hides the actual
            // child that timed out. Prefer the discovered Python child if
            // there is exactly one.
            let diagnostic_pid = match context.forked_child_policy() {
                ForkedChildPolicy::Follow => match python_child_pids(pid).as_slice() {
                    &[child_pid] => child_pid,
                    _ => pid,
                },
                ForkedChildPolicy::Ignore => pid,
            };
            let libpython_loaded = process_has_loaded_libpython(diagnostic_pid);
            tracing::debug!(
                target: "chronon::startup::probe",
                pid,
                diagnostic_pid,
                libpython_loaded,
                last_python_error = probe.last_python_err.as_deref().unwrap_or("<none>"),
                last_permission_error = probe.last_permission_err.as_deref().unwrap_or("<none>"),
                "startup probe timed out; evaluating fallback"
            );
            // We're giving up — dump the full runtime-search diagnostics once
            // so the user can see what state the target was actually in.
            #[cfg(target_os = "linux")]
            chronon_python_engine::runtime::search::dump_runtime_search_diagnostics(
                pid,
                "PyRuntime",
                "python",
            );
            let timeout_err = match (probe.last_permission_err, probe.last_python_err, libpython_loaded) {
                (Some(err), _, _) => Some(StartupProbeFailure::PermissionDenied(err)),
                (None, Some(err), _) => Some(StartupProbeFailure::Other(err)),
                (None, None, true) => Some(StartupProbeFailure::Other(
                    "detected loaded libpython, but Python unwinder initialization did not succeed before startup timeout".to_string(),
                )),
                (None, None, false) => None,
            };
            let fallback = context
                .fallback(diagnostic_pid, timeout_err)
                .map(|unwinder| StartupTarget::new(diagnostic_pid, unwinder));
            match &fallback {
                Ok(_) => tracing::debug!(
                    target: "chronon::startup::probe",
                    pid,
                    "startup probing timed out; returning timeout-based diagnostic"
                ),
                Err(err) => {
                    tracing::debug!(
                        target: "chronon::startup::probe",
                        pid,
                        error = %err,
                        "startup probe timed out without a viable profiling path"
                    )
                }
            }
            fallback
        }
    }
}

pub(super) fn run_startup_loop(
    source: &mut impl StartupEventSource,
    context: StartupProbeContext<'_>,
    deadlines: &StartupProbeDeadline,
) -> StartupResult<StartupTarget> {
    let pid = source.pid_raw();
    let probe = probe_startup(source, context, deadlines)?;
    finish_startup_probe(pid, context, probe)
}

pub(super) fn attach_traced_startup<T>(
    pid: i32,
    context: StartupProbeContext<'_>,
    attach: impl FnOnce(i32, SpawnTraceConfig) -> std::result::Result<T, SpawnTraceError>,
) -> StartupResult<(T, StartupProbeDeadline)> {
    let session = attach(
        pid,
        SpawnTraceConfig {
            initial_attach_timeout: context.initial_attach_timeout(),
            detach_stop_timeout: STARTUP_DETACH_STOP_TIMEOUT,
        },
    )
    .map_err(super::error::map_spawn_trace_error)?;
    let deadlines = StartupProbeDeadline::from_deadline(Instant::now() + context.startup_timeout());
    Ok((session, deadlines))
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::io::ErrorKind;
    use std::time::{Duration, Instant};

    use chronon_process::startup::ExecutableKind;
    use chronon_suspend::spawn_tracing::SpawnTraceError;
    use chronon_suspend::ProcessExit;

    use crate::cli::commands::run::RunOptions;

    use super::super::discovery::is_benign_child_cleanup_error;
    use super::super::error::StartupError;
    use super::super::event::{StartupEvent, StartupEventSource};
    use super::super::types::{
        ForkedChildPolicy, StartupProbeContext, StartupProbeDeadline, StartupProbeFailure,
        StartupResult,
    };
    use super::{attach_traced_startup, run_startup_loop_core, StartupLoopOutcome};

    /// Mock event for test scenarios. Converted to `StartupEvent` on dequeue.
    enum MockEvent {
        Exec,
        ProcessGone(ProcessExit),
    }

    /// Mock event source driven by scheduled events at specific time offsets.
    struct MockEventSource {
        start: Instant,
        /// Scheduled events: `(time_after_start, event)`.
        scheduled: VecDeque<(Duration, MockEvent)>,
    }

    impl MockEventSource {
        /// Create an empty source with no scheduled events.
        fn empty() -> Self {
            Self {
                start: Instant::now(),
                scheduled: VecDeque::new(),
            }
        }

        /// Schedule an exec event at a specific time offset from start.
        fn with_exec_at(mut self, offset: Duration) -> Self {
            self.scheduled.push_back((offset, MockEvent::Exec));
            self
        }

        /// Schedule a process-gone event at a specific time offset.
        fn with_exit_at(mut self, offset: Duration, exit: ProcessExit) -> Self {
            self.scheduled
                .push_back((offset, MockEvent::ProcessGone(exit)));
            self
        }
    }

    impl StartupEventSource for MockEventSource {
        fn pid_raw(&self) -> i32 {
            42
        }

        fn poll_event(&mut self) -> StartupResult<StartupEvent> {
            let elapsed = self.start.elapsed();

            // Check if any scheduled event is due.
            if let Some((time, _)) = self.scheduled.front() {
                if elapsed >= *time {
                    let (_, event) = self.scheduled.pop_front().unwrap();
                    return match event {
                        MockEvent::Exec => Ok(StartupEvent::Exec),
                        MockEvent::ProcessGone(exit) => {
                            Ok(StartupEvent::ProcessGone(StartupError::process_gone(exit)))
                        }
                    };
                }
            }

            Ok(StartupEvent::Idle)
        }

        fn resume(&self) -> StartupResult<()> {
            Ok(())
        }
    }

    #[test]
    fn forked_child_policy_for_launch_kind_disables_for_python_binary() {
        assert_eq!(
            ForkedChildPolicy::for_launch_kind(ExecutableKind::PythonBinary),
            ForkedChildPolicy::Ignore,
        );
    }

    #[test]
    fn forked_child_policy_for_launch_kind_follows_for_non_python() {
        for kind in [ExecutableKind::NativeBinary, ExecutableKind::Unknown] {
            assert_eq!(
                ForkedChildPolicy::for_launch_kind(kind),
                ForkedChildPolicy::Follow,
            );
        }
    }

    #[test]
    fn forked_child_policy_should_follow_only_when_following() {
        assert!(!ForkedChildPolicy::Ignore.should_follow());
        assert!(ForkedChildPolicy::Follow.should_follow());
    }

    #[test]
    fn benign_child_cleanup_errors_are_suppressed() {
        assert!(is_benign_child_cleanup_error(
            &std::io::Error::from_raw_os_error(libc::ESRCH,)
        ));
        assert!(is_benign_child_cleanup_error(
            &std::io::Error::from_raw_os_error(libc::ECHILD,)
        ));
        assert!(is_benign_child_cleanup_error(&std::io::Error::new(
            ErrorKind::InvalidInput,
            "child already exited",
        )));
    }

    #[test]
    fn unrelated_child_cleanup_errors_are_kept() {
        assert!(!is_benign_child_cleanup_error(&std::io::Error::other(
            "unexpected cleanup failure",
        )));
    }

    fn run_options() -> RunOptions {
        RunOptions::default()
    }

    #[test]
    fn initial_attach_timeout_has_two_second_floor() {
        let opts = run_options();
        let context = StartupProbeContext::new(
            "/usr/bin/sleep",
            ExecutableKind::Unknown,
            false,
            &opts,
            chronon::UnwinderConfig::default(),
            Duration::from_millis(500),
            ForkedChildPolicy::Ignore,
        );

        assert_eq!(context.initial_attach_timeout(), Duration::from_secs(2));
        assert_eq!(context.startup_timeout(), Duration::from_millis(500));
    }

    #[test]
    fn initial_attach_timeout_respects_larger_probe_timeout() {
        let opts = run_options();
        let context = StartupProbeContext::new(
            "/usr/bin/sleep",
            ExecutableKind::Unknown,
            false,
            &opts,
            chronon::UnwinderConfig::default(),
            Duration::from_secs(5),
            ForkedChildPolicy::Ignore,
        );

        assert_eq!(context.initial_attach_timeout(), Duration::from_secs(5));
    }

    #[test]
    fn traced_attach_starts_probe_deadline_after_attach_returns() {
        let opts = run_options();
        let context = StartupProbeContext::new(
            "/usr/bin/sleep",
            ExecutableKind::Unknown,
            false,
            &opts,
            chronon::UnwinderConfig::default(),
            Duration::from_millis(120),
            ForkedChildPolicy::Ignore,
        );

        let (_token, deadlines) = attach_traced_startup(42, context, |_pid, config| {
            assert_eq!(config.initial_attach_timeout, Duration::from_secs(2));
            std::thread::sleep(Duration::from_millis(50));
            Ok::<_, SpawnTraceError>(())
        })
        .expect("attach helper should succeed");

        let remaining = deadlines.deadline.saturating_duration_since(Instant::now());
        assert!(
            remaining >= Duration::from_millis(90),
            "probe deadline should start after attach completes; remaining={remaining:?}"
        );
    }

    #[cfg(feature = "native")]
    #[test]
    fn non_python_native_request_requires_native_only() {
        let mut opts = run_options();
        opts.capture.native = true;
        let context = StartupProbeContext::new(
            "/usr/bin/sleep",
            ExecutableKind::NativeBinary,
            false,
            &opts,
            chronon::UnwinderConfig::default(),
            Duration::from_millis(500),
            ForkedChildPolicy::Ignore,
        );

        let err = match context.fallback_with_kind(42, ExecutableKind::NativeBinary, None) {
            Ok(_) => panic!("native requests for non-Python targets should not downgrade"),
            Err(err) => err,
        };

        let StartupError::Direct {
            summary,
            detail,
            fix,
        } = err
        else {
            panic!("expected direct startup diagnostic");
        };

        assert!(summary.contains("`--native` requires a Python process"));
        assert!(detail.contains("never loaded a Python runtime"));
        assert!(fix.contains("--native-only"));
    }

    fn assert_permission_fallback(opts: &RunOptions, mode: &str) {
        let context = StartupProbeContext::new(
            "/usr/bin/python3",
            ExecutableKind::PythonBinary,
            true,
            opts,
            chronon::UnwinderConfig::default(),
            Duration::from_millis(500),
            ForkedChildPolicy::Ignore,
        );

        let err = match context.fallback_with_kind(
            -1,
            ExecutableKind::PythonBinary,
            Some(StartupProbeFailure::PermissionDenied(
                "Permission denied: task_for_pid failed".to_string(),
            )),
        ) {
            Ok(_) => panic!("permission failures must not downgrade to a Python-readiness error"),
            Err(err) => err,
        };

        let rendered = err
            .into_diagnostic("chronon top -- python3", "/usr/bin/python3")
            .render();
        assert!(
            rendered.contains("permission") || rendered.contains("Permission"),
            "{mode} diagnostic should mention permission: {rendered}"
        );
        assert!(
            rendered.contains("sudo") || rendered.contains("elevated privileges"),
            "{mode} diagnostic should include permission guidance: {rendered}"
        );
        assert!(
            !rendered.contains("did not expose a supported Python runtime"),
            "{mode} diagnostic must not pretend permission denied is missing Python runtime: {rendered}"
        );
        assert!(
            !rendered.contains("never exposed the Python runtime debug offsets"),
            "{mode} diagnostic must not pretend permission denied is missing debug offsets: {rendered}"
        );
    }

    #[test]
    fn python_startup_permission_denied_stays_permission_denied() {
        let opts = run_options();
        assert_permission_fallback(&opts, "python");
    }

    #[test]
    fn native_startup_permission_denied_stays_permission_denied() {
        let mut opts = run_options();
        opts.capture.native = true;
        assert_permission_fallback(&opts, "native");
    }

    #[test]
    fn create_fails_then_succeeds() {
        let mut source = MockEventSource::empty();
        let deadlines = StartupProbeDeadline::new(Duration::from_millis(500));
        let mut attempts = 0;

        let result = run_startup_loop_core(
            &mut source,
            Duration::from_millis(1),
            &deadlines,
            |_pid, _| {
                attempts += 1;
                Ok(attempts >= 3) // succeed on 3rd attempt
            },
        );

        assert_eq!(result.unwrap(), StartupLoopOutcome::Created);
        assert_eq!(attempts, 3);
    }

    #[test]
    fn create_never_succeeds_times_out() {
        let mut source = MockEventSource::empty();
        let deadlines = StartupProbeDeadline::new(Duration::from_millis(100));
        let mut attempts = 0;

        let result = run_startup_loop_core(
            &mut source,
            Duration::from_millis(1),
            &deadlines,
            |_pid, _| {
                attempts += 1;
                Ok(false)
            },
        );

        assert_eq!(result.unwrap(), StartupLoopOutcome::TimedOut);
        assert!(attempts > 0);
    }

    #[test]
    fn process_exits_returns_error() {
        let mut source = MockEventSource::empty()
            .with_exit_at(Duration::from_millis(10), ProcessExit::Exited(0));
        let deadlines = StartupProbeDeadline::new(Duration::from_millis(500));

        let result = run_startup_loop_core(
            &mut source,
            Duration::from_millis(1),
            &deadlines,
            |_pid, _| Ok(false),
        );
        assert_eq!(
            result.unwrap_err(),
            StartupError::process_gone(ProcessExit::Exited(0))
        );
    }

    #[test]
    fn success_exit_produces_fast_finish_diagnostic() {
        let rendered = StartupError::process_gone(ProcessExit::Exited(0))
            .into_diagnostic("python -m test test_tokenize", "python")
            .render();

        assert!(rendered.contains("finished before Chronon could collect its first sample"));
        assert!(rendered.contains("exited successfully"));
    }

    #[test]
    fn exec_chain_multiple_non_python_execs_before_python() {
        let mut source = MockEventSource::empty()
            .with_exec_at(Duration::from_millis(20))
            .with_exec_at(Duration::from_millis(40))
            .with_exec_at(Duration::from_millis(60));
        let deadlines = StartupProbeDeadline::new(Duration::from_millis(500));
        let mut attempts = 0;

        let result = run_startup_loop_core(
            &mut source,
            Duration::from_millis(1),
            &deadlines,
            |_pid, _| {
                attempts += 1;
                Ok(attempts >= 5)
            },
        );

        assert_eq!(result.unwrap(), StartupLoopOutcome::Created);
    }

    #[test]
    fn create_never_succeeds_times_out_even_with_execs() {
        let mut source = MockEventSource::empty()
            .with_exec_at(Duration::from_millis(20))
            .with_exec_at(Duration::from_millis(40));
        let deadlines = StartupProbeDeadline::new(Duration::from_millis(100));

        let result = run_startup_loop_core(
            &mut source,
            Duration::from_millis(1),
            &deadlines,
            |_pid, _| Ok(false), // create always fails
        );

        assert_eq!(result.unwrap(), StartupLoopOutcome::TimedOut);
    }

    /// Event source that returns an error from resume().
    struct FailingResumeSource;

    impl StartupEventSource for FailingResumeSource {
        fn pid_raw(&self) -> i32 {
            42
        }
        fn poll_event(&mut self) -> StartupResult<StartupEvent> {
            Ok(StartupEvent::Idle)
        }
        fn resume(&self) -> StartupResult<()> {
            Err(StartupError::operation("ptrace continue", "ESRCH"))
        }
    }

    #[test]
    fn resume_failure_propagates_error() {
        let mut source = FailingResumeSource;
        let deadlines = StartupProbeDeadline::new(Duration::from_millis(500));

        let result = run_startup_loop_core(
            &mut source,
            Duration::from_millis(1),
            &deadlines,
            |_pid, _| Ok(false),
        );

        assert_eq!(
            result.unwrap_err(),
            StartupError::operation("ptrace continue", "ESRCH")
        );
    }
}
