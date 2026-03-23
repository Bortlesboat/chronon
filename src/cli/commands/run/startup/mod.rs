//! Spawn-startup probing for the `run` command.
//!
//! After spawning a target process, the profiler needs to discover whether it
//! is Python before entering the sampling loop. This module drives that
//! startup probe: it polls for exec transitions and periodically attempts
//! unwinder creation, timing out to a native-only fallback when appropriate.
use super::RunOptions;
use crate::cli::unwinder::AnyUnwinder;
use chronon::UnwinderConfig;
use chronon_suspend::spawn_tracing::{
    SpawnTraceConfig, SpawnTraceError, SpawnTraceEvent, SpawnTraceSession,
};
use colored::Colorize;
use std::fmt;
use std::process::Child;
use std::time::{Duration, Instant};

/// Default startup attach/probe timeout in milliseconds.
pub const DEFAULT_STARTUP_TIMEOUT_MS: u64 = 500;
/// Interval between unwinder-creation attempts during startup probing.
const STARTUP_PROBE_RETRY_INTERVAL: Duration = Duration::from_millis(1);
/// How long to wait for a ptrace-stop when forcing one during detach cleanup.
pub(super) const STARTUP_DETACH_STOP_TIMEOUT: Duration = Duration::from_millis(250);
/// Maximum retry attempts when killing a child after a failed startup probe.
///
/// Linux needs retries because ptrace-exit zombies can delay `waitpid`
/// reaping; macOS does not need retries.
#[cfg(target_os = "linux")]
pub(super) const FAILED_SPAWN_CLEANUP_MAX_RETRIES: usize = 25;
/// Delay between child-cleanup retry attempts on Linux.
#[cfg(target_os = "linux")]
pub(super) const FAILED_SPAWN_CLEANUP_RETRY_INTERVAL: Duration = Duration::from_millis(10);
/// Maximum retry attempts when killing a child after a failed startup probe.
///
/// macOS does not need retries (no ptrace-exit zombie issue).
#[cfg(target_os = "macos")]
pub(super) const FAILED_SPAWN_CLEANUP_MAX_RETRIES: usize = 0;
/// Delay between child-cleanup retry attempts (unused on macOS).
#[cfg(target_os = "macos")]
pub(super) const FAILED_SPAWN_CLEANUP_RETRY_INTERVAL: Duration = Duration::ZERO;

/// Convenience alias for startup-probing operations.
pub(super) type StartupResult<T> = Result<T, StartupError>;

/// Error from startup probing.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum StartupError {
    /// Free-form error message.
    Message(String),
    /// A specific startup step failed.
    Operation { step: &'static str, detail: String },
    /// The target process exited before profiling could start.
    ProcessGone(String),
    /// A deadline expired while waiting for a startup event.
    TimedOut { waiting_for: &'static str },
    /// The original startup error, plus a secondary error from child cleanup.
    Cleanup {
        startup: Box<StartupError>,
        cleanup: String,
    },
}

impl StartupError {
    /// Create a [`Message`](Self::Message) error.
    pub(super) fn message(message: impl Into<String>) -> Self {
        Self::Message(message.into())
    }

    /// Create an [`Operation`](Self::Operation) error.
    pub(super) fn operation(step: &'static str, detail: impl fmt::Display) -> Self {
        Self::Operation {
            step,
            detail: detail.to_string(),
        }
    }

    /// Create a [`ProcessGone`](Self::ProcessGone) error.
    pub(super) fn process_gone(message: impl Into<String>) -> Self {
        Self::ProcessGone(message.into())
    }

    /// Create a [`TimedOut`](Self::TimedOut) error.
    pub(super) fn timed_out(waiting_for: &'static str) -> Self {
        Self::TimedOut { waiting_for }
    }

    /// Wrap this error with an additional cleanup-failure message.
    pub(super) fn with_cleanup(self, cleanup: impl Into<String>) -> Self {
        Self::Cleanup {
            startup: Box::new(self),
            cleanup: cleanup.into(),
        }
    }
}

impl fmt::Display for StartupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Message(message) | Self::ProcessGone(message) => f.write_str(message),
            Self::Operation { step, detail } => write!(f, "{step} failed: {detail}"),
            Self::TimedOut { waiting_for } => write!(f, "timed out waiting for {waiting_for}"),
            Self::Cleanup { startup, cleanup } => {
                write!(f, "{startup}; cleanup failed: {cleanup}")
            }
        }
    }
}

impl std::error::Error for StartupError {}

/// Configuration snapshot passed into the startup probe loop.
///
/// Captures everything the loop needs to create unwinders and decide on
/// fallback behavior, without holding mutable references to the child.
#[derive(Clone, Copy)]
pub(super) struct StartupProbeContext<'a> {
    executable: &'a str,
    python_hint: bool,
    mode: chronon::ProfilingMode,
    opts: &'a RunOptions,
    unwinder_config: UnwinderConfig,
    startup_timeout: Duration,
}

impl<'a> StartupProbeContext<'a> {
    /// Build a context from the spawn request parameters.
    pub(super) fn new(
        executable: &'a str,
        python_hint: bool,
        mode: chronon::ProfilingMode,
        opts: &'a RunOptions,
        unwinder_config: UnwinderConfig,
        startup_timeout: Duration,
    ) -> Self {
        Self {
            executable,
            python_hint,
            mode,
            opts,
            unwinder_config,
            startup_timeout,
        }
    }
    /// Attempt to create a Python-aware unwinder for `pid`.
    ///
    /// # Errors
    ///
    /// Returns an error if the process is not Python or the runtime is not
    /// yet initialized.
    pub(super) fn create_unwinder(self, pid: i32) -> chronon::Result<AnyUnwinder> {
        AnyUnwinder::create(pid, self.opts.profiling.native, self.unwinder_config)
    }
    /// Fall back to native-only profiling or return an error explaining why
    /// the target cannot be profiled.
    ///
    /// # Errors
    ///
    /// Returns a [`StartupError`] if the profiling mode requires Python but
    /// the target is not Python, or if `--native` is not enabled and the
    /// native feature is not compiled in.
    pub(super) fn fallback(
        self,
        pid: i32,
        last_python_err: Option<String>,
    ) -> StartupResult<AnyUnwinder> {
        if self.opts.mode.requires_python() {
            if let Some(e) = last_python_err {
                if self.python_hint {
                    return Err(StartupError::message(format!(
                        "Command '{}' does not appear to start a Python process for required mode {}: {}",
                        self.executable,
                        self.opts.mode.name(),
                        e
                    )));
                }
                return Err(StartupError::message(format!(
                    "Command '{}' is not a Python process for required mode {}: {}",
                    self.executable,
                    self.opts.mode.name(),
                    e
                )));
            }
            return Err(StartupError::message(format!(
                "Command '{}' does not appear to start a Python process for required mode {}",
                self.executable,
                self.opts.mode.name()
            )));
        }
        if !self.opts.profiling.native {
            return Err(StartupError::message(if self.python_hint {
                format!(
                    "Command '{}' did not expose Python runtime debug offsets. \
                     Use --native to profile native processes, or --native-only to skip Python probing.",
                    self.executable
                )
            } else {
                format!(
                    "Command '{}' is not a Python process. \
                     Use --native to profile native processes, or --native-only to skip Python detection entirely.",
                    self.executable
                )
            }));
        }
        #[cfg(feature = "native")]
        {
            let timeout_ms = self.startup_timeout.as_millis();
            if self.python_hint {
                eprintln!(
                    "{} Python runtime was not discovered within {timeout_ms}ms. \
                     Falling back to native-only profiling. \
                     Try increasing --startup-timeout if profiling a slow-starting Python process.",
                    "Warning:".yellow().bold()
                );
            } else {
                eprintln!(
                    "{} Target does not appear to be Python (probed for {timeout_ms}ms). \
                     Falling back to native-only profiling.",
                    "Warning:".yellow().bold()
                );
            }
            AnyUnwinder::create_native_only(pid, self.mode).map_err(|e| {
                StartupError::message(format!("Failed to create native unwinder: {e}"))
            })
        }
        #[cfg(not(feature = "native"))]
        {
            Err(StartupError::message(if self.python_hint {
                format!(
                    "Command '{}' did not expose Python runtime debug offsets. \
                     Build with the `native` feature to profile non-Python binaries.",
                    self.executable
                )
            } else {
                format!(
                    "Command '{}' is not a Python process. \
                     Build with the `native` feature to profile non-Python binaries.",
                    self.executable
                )
            }))
        }
    }
}

/// Tracks the absolute deadline for startup probing.
pub(super) struct StartupProbeDeadline {
    deadline: Instant,
}

impl StartupProbeDeadline {
    /// Create deadlines from an explicit timeout duration.
    #[cfg(test)]
    fn new(timeout: Duration) -> Self {
        Self {
            deadline: Instant::now() + timeout,
        }
    }
    /// Create deadlines from a pre-computed absolute deadline.
    fn from_deadline(deadline: Instant) -> Self {
        Self { deadline }
    }
    /// Return `true` if the deadline has passed.
    pub(super) fn is_expired(&self) -> bool {
        Instant::now() >= self.deadline
    }
}

/// Result of polling for the next process event.
#[derive(Debug)]
enum StartupEvent {
    /// Process exec'd, so the address space was replaced. Re-check python.
    Exec,
    /// Process exited or was killed.
    ProcessGone(StartupError),
    /// Nothing happened within the poll interval.
    Idle,
}

/// Platform-specific event polling + resume.
trait StartupEventSource {
    fn pid_raw(&self) -> i32;
    /// Poll for next event (non-blocking or short timeout). Must resume the
    /// process after handling the event (forwarding signals as needed).
    fn poll_event(&mut self) -> StartupResult<StartupEvent>;
    /// Resume the stopped child process.
    fn resume(&self) -> StartupResult<()>;
}

struct TracedStartupAdapter {
    session: SpawnTraceSession,
}

impl StartupEventSource for TracedStartupAdapter {
    fn pid_raw(&self) -> i32 {
        self.session.pid()
    }

    fn poll_event(&mut self) -> StartupResult<StartupEvent> {
        match self.session.poll_event().map_err(map_spawn_trace_error)? {
            SpawnTraceEvent::Exec => Ok(StartupEvent::Exec),
            SpawnTraceEvent::ProcessGone(message) => Ok(StartupEvent::ProcessGone(
                StartupError::process_gone(message),
            )),
            SpawnTraceEvent::Idle => Ok(StartupEvent::Idle),
        }
    }

    fn resume(&self) -> StartupResult<()> {
        self.session.resume().map_err(map_spawn_trace_error)
    }
}

fn map_spawn_trace_error(error: SpawnTraceError) -> StartupError {
    match error {
        SpawnTraceError::Operation { step, detail } => StartupError::operation(step, detail),
        SpawnTraceError::TimedOut { waiting_for } => StartupError::timed_out(waiting_for),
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

fn transition_for_event(event: StartupEvent) -> StartupLoopAction {
    match event {
        StartupEvent::Exec => StartupLoopAction::RetryNow,
        StartupEvent::Idle => StartupLoopAction::SleepUntilNextSample,
        StartupEvent::ProcessGone(err) => StartupLoopAction::Fail(err),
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
/// Hey, I heard you talking about doing this with breakpoints. Ah yes.
/// We tried; it looked glorious in theory, but startup-time breakpoint
/// choreography is a footgun here.
///
/// What "breakpoint-first startup detection" gets wrong in practice:
/// - The process can stop under ptrace before the dynamic loader has mapped the
///   libraries we care about. So the "obvious" breakpoint address either does
///   not exist yet, or exists in a mapping that will move/change under us.
/// - Defining "loader is ready" is not a single cross-platform state. Linux and
///   macOS expose different signals and ordering, and macOS adds extra linker
///   state machinery (`r_brk`-style rendezvous handling and friends).
/// - Getting this right means a lot of delicate sequencing code: stop/resume
///   edges, symbol lookup retries, stale-address invalidation, and failure-mode
///   cleanup. That complexity is hard to validate and easy to regress.
/// - Embedded Python is a separate trap: host binary starts as non-Python and
///   later does `dlopen("libpython")` with no `exec`. Exec-gated or executable-
///   signature-gated logic misses this class unless we bolt on more heuristics.
///
/// Practical rule for this startup path:
/// treat `try_create` as the readiness oracle. Platform-specific event sources
/// are only there for liveness and exec progress, and this loop owns the retry
/// cadence. That keeps pacing, timeout behavior, and failure semantics in one
/// place instead of scattering them across the platform backends.
///
/// Concretely: a failed `try_create` during startup is expected and non-fatal.
/// It usually means "runtime not initialized yet" (or symbols/modules not
/// stable yet), not "this process can never be profiled". We keep retrying
/// until either:
/// - `try_create` succeeds, or
/// - startup deadline expires, or
/// - process exits.
///
/// This keeps the failure model simple and predictable in one place: no
/// breakpoint lifecycle bookkeeping, no loader-readiness state machine, and no
/// hidden coupling to platform-specific linker event ordering.
fn run_startup_loop_core(
    source: &mut impl StartupEventSource,
    retry_interval: Duration,
    deadlines: &StartupProbeDeadline,
    mut try_create: impl FnMut(i32) -> bool,
) -> StartupResult<StartupLoopOutcome> {
    let pid = source.pid_raw();
    let mut attempts = 0usize;
    tracing::debug!(pid, ?retry_interval, "startup probe loop starting");
    tracing::trace!(pid, "resuming tracee for startup probing");
    source.resume()?;

    while !deadlines.is_expired() {
        attempts += 1;
        tracing::trace!(pid, attempt = attempts, "startup probe attempt");
        if try_create(pid) {
            tracing::debug!(pid, attempts, "startup probing succeeded");
            return Ok(StartupLoopOutcome::Created);
        }
        let event = source.poll_event()?;
        tracing::trace!(pid, attempt = attempts, ?event, "startup event polled");
        match transition_for_event(event) {
            StartupLoopAction::RetryNow => {
                tracing::debug!(
                    pid,
                    attempt = attempts,
                    "startup observed exec; retrying immediately"
                );
                continue;
            }
            StartupLoopAction::SleepUntilNextSample => {
                tracing::trace!(
                    pid,
                    attempt = attempts,
                    ?retry_interval,
                    "startup idle; sleeping before retry"
                );
                std::thread::sleep(retry_interval);
            }
            StartupLoopAction::Fail(err) => {
                tracing::debug!(pid, attempt = attempts, error = %err, "startup probing failed due to process event");
                return Err(err);
            }
        }
    }
    tracing::debug!(pid, attempts, "startup probe loop timed out");
    Ok(StartupLoopOutcome::TimedOut)
}

/// Production wrapper: runs the startup loop and handles unwinder creation / fallback.
fn run_startup_loop(
    source: &mut impl StartupEventSource,
    context: StartupProbeContext<'_>,
    deadlines: &StartupProbeDeadline,
) -> StartupResult<AnyUnwinder> {
    let pid = source.pid_raw();
    tracing::debug!(
        pid,
        executable = context.executable,
        python_hint = context.python_hint,
        mode = context.opts.mode.name(),
        startup_timeout = ?context.startup_timeout,
        retry_interval = ?STARTUP_PROBE_RETRY_INTERVAL,
        "startup probing configured"
    );
    let mut unwinder = None;
    let mut last_python_err = None;
    let outcome =
        run_startup_loop_core(
            source,
            STARTUP_PROBE_RETRY_INTERVAL,
            deadlines,
            |pid| match context.create_unwinder(pid) {
                Ok(u) => {
                    tracing::debug!(pid, "startup unwinder creation succeeded");
                    unwinder = Some(u);
                    true
                }
                Err(e) => {
                    let error = e.to_string();
                    tracing::trace!(pid, error = %error, "startup unwinder creation not ready yet");
                    last_python_err = Some(error);
                    false
                }
            },
        )?;
    match outcome {
        StartupLoopOutcome::Created => {
            tracing::debug!(pid, "startup probing completed successfully");
            Ok(unwinder.expect(
                "run_startup_loop_core returned Created but unwinder closure was never called",
            ))
        }
        StartupLoopOutcome::TimedOut => {
            let libpython_loaded = process_has_loaded_libpython(pid);
            tracing::debug!(
                pid,
                libpython_loaded,
                last_python_error = last_python_err.as_deref().unwrap_or("<none>"),
                "startup probe timed out; evaluating fallback"
            );
            let timeout_err = match (last_python_err, libpython_loaded) {
                (Some(err), _) => Some(err),
                (None, true) => Some(
                    "detected loaded libpython, but Python unwinder initialization did not succeed before startup timeout".to_string(),
                ),
                (None, false) => None,
            };
            let fallback = context.fallback(pid, timeout_err);
            match &fallback {
                Ok(_) => tracing::debug!(pid, "startup probe falling back to native-only unwinder"),
                Err(err) => {
                    tracing::debug!(pid, error = %err, "startup probe timed out without a viable fallback")
                }
            }
            fallback
        }
    }
}

#[cfg(target_os = "linux")]
fn process_has_loaded_libpython(pid: i32) -> bool {
    chronon_process::startup::linux::process_has_loaded_libpython(pid)
}

#[cfg(target_os = "macos")]
fn process_has_loaded_libpython(pid: i32) -> bool {
    chronon_process::startup::macos::process_has_loaded_libpython(pid)
}

/// Run traced startup probing: attach to the child via ptrace, poll for exec
/// transitions and Python readiness, and return an unwinder.
///
/// If probing fails, the child is killed and cleaned up before the error is
/// returned.
///
/// # Errors
///
/// Returns an error message if the child exits, the probe times out without
/// a viable fallback, or cleanup after a failure also fails.
pub(super) fn run_spawn_startup(
    child: &mut Child,
    context: StartupProbeContext<'_>,
) -> Result<AnyUnwinder, String> {
    let pid = child.id() as i32;
    tracing::debug!(
        pid,
        executable = context.executable,
        python_hint = context.python_hint,
        mode = context.opts.mode.name(),
        native = context.opts.profiling.native,
        native_only = context.opts.profiling.native_only,
        "spawn startup probing requested"
    );
    // Single shared deadline so the total wall time is bounded by
    // startup_timeout, covering both the attach and probe phases.
    let overall_deadline = Instant::now() + context.startup_timeout;
    let session = match SpawnTraceSession::attach_traceme_child(
        pid,
        SpawnTraceConfig {
            initial_attach_timeout: context.startup_timeout,
            detach_stop_timeout: STARTUP_DETACH_STOP_TIMEOUT,
        },
    ) {
        Ok(session) => session,
        Err(err) => {
            return cleanup_failed_spawn_startup_child(child, pid, map_spawn_trace_error(err));
        }
    };
    let deadlines = StartupProbeDeadline::from_deadline(overall_deadline);
    // The PTRACE_TRACEME relationship (owned by the adapter/session) must be
    // fully released before the profiling loop's PTRACE_SEIZE can attach.
    // The explicit drop(adapter) below ensures this ordering.
    let mut adapter = TracedStartupAdapter { session };
    let result = run_startup_loop(&mut adapter, context, &deadlines);
    drop(adapter);
    match result {
        Ok(unwinder) => {
            tracing::debug!(pid, "spawn startup probing finished successfully");
            Ok(unwinder)
        }
        Err(err) => cleanup_failed_spawn_startup_child(child, pid, err),
    }
}

/// Check if an I/O error indicates the child process is already gone (ECHILD/ESRCH).
fn is_already_reaped(err: &std::io::Error) -> bool {
    matches!(err.raw_os_error(), Some(libc::ECHILD | libc::ESRCH))
}

fn cleanup_failed_spawn_child_with_retries(
    child: &mut Child,
    max_retries: usize,
    retry_interval: Duration,
) -> Result<(), String> {
    let pid = child.id() as i32;
    tracing::debug!(
        pid,
        max_retries,
        ?retry_interval,
        "cleaning up failed startup child"
    );
    match child.try_wait() {
        Ok(Some(_)) => {
            tracing::debug!(pid, "startup child already exited before cleanup");
            return Ok(());
        }
        // ECHILD: the child was already reaped (e.g. by SpawnTraceSession::poll_event
        // calling waitpid). This is not an error.
        Err(ref err) if is_already_reaped(err) => {
            tracing::debug!(pid, "startup child already reaped before cleanup");
            return Ok(());
        }
        _ => {}
    }

    let mut cleanup_error = match child.kill() {
        Ok(()) => None,
        // ESRCH: process is already gone, not an error.
        Err(ref err) if is_already_reaped(err) => {
            tracing::debug!(pid, "startup child already gone when attempting kill");
            return Ok(());
        }
        Err(err) => Some(format!("failed to kill child process: {err}")),
    };

    for _ in 0..max_retries {
        match child.try_wait() {
            Ok(Some(_)) => return Ok(()),
            Ok(None) => std::thread::sleep(retry_interval),
            Err(err) => {
                let wait_err = format!("failed waiting for killed child: {err}");
                cleanup_error = Some(match cleanup_error {
                    Some(prev) => format!("{prev}; {wait_err}"),
                    None => wait_err,
                });
                break;
            }
        }
    }

    match child.try_wait() {
        Ok(Some(_)) => return Ok(()),
        Ok(None) => {
            // The child is still alive after SIGKILL and all retries. This
            // typically means a D-state (uninterruptible kernel sleep, e.g.
            // stuck NFS). An unbounded wait would hang the profiler, so we
            // give up and let the OS reap the zombie when the profiler exits.
            let wait_err = "child did not exit after SIGKILL; leaving for OS reap".to_string();
            cleanup_error = Some(match cleanup_error {
                Some(prev) => format!("{prev}; {wait_err}"),
                None => wait_err,
            });
        }
        Err(err) => {
            let wait_err = format!("final wait attempt failed: {err}");
            cleanup_error = Some(match cleanup_error {
                Some(prev) => format!("{prev}; {wait_err}"),
                None => wait_err,
            });
        }
    }

    let result = cleanup_error.map_or(Ok(()), Err);
    match &result {
        Ok(()) => tracing::debug!(pid, "failed startup child cleanup finished"),
        Err(err) => {
            tracing::debug!(pid, error = %err, "failed startup child cleanup ended with errors")
        }
    }
    result
}

fn cleanup_failed_spawn_startup_child(
    child: &mut Child,
    pid: i32,
    err: StartupError,
) -> Result<AnyUnwinder, String> {
    tracing::debug!(pid, error = %err, "spawn startup probing failed; cleaning up child");
    match cleanup_failed_spawn_child_with_retries(
        child,
        FAILED_SPAWN_CLEANUP_MAX_RETRIES,
        FAILED_SPAWN_CLEANUP_RETRY_INTERVAL,
    ) {
        Ok(()) => {
            tracing::debug!(pid, "failed startup child cleanup completed");
            Err(err.to_string())
        }
        Err(cleanup_err) => {
            tracing::debug!(pid, cleanup_error = %cleanup_err, "failed startup child cleanup also failed");
            Err(err.with_cleanup(cleanup_err).to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    /// Mock event for test scenarios. Converted to `StartupEvent` on dequeue.
    enum MockEvent {
        Exec,
        ProcessGone(&'static str),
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
        fn with_exit_at(mut self, offset: Duration, msg: &'static str) -> Self {
            self.scheduled
                .push_back((offset, MockEvent::ProcessGone(msg)));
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
                        MockEvent::ProcessGone(msg) => {
                            Ok(StartupEvent::ProcessGone(StartupError::process_gone(msg)))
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
    fn create_fails_then_succeeds() {
        let mut source = MockEventSource::empty();
        let deadlines = StartupProbeDeadline::new(Duration::from_millis(500));
        let mut attempts = 0;

        let result =
            run_startup_loop_core(&mut source, Duration::from_millis(1), &deadlines, |_pid| {
                attempts += 1;
                attempts >= 3 // succeed on 3rd attempt
            });

        assert_eq!(result.unwrap(), StartupLoopOutcome::Created);
        assert_eq!(attempts, 3);
    }

    #[test]
    fn create_never_succeeds_times_out() {
        let mut source = MockEventSource::empty();
        let deadlines = StartupProbeDeadline::new(Duration::from_millis(100));
        let mut attempts = 0;

        let result =
            run_startup_loop_core(&mut source, Duration::from_millis(1), &deadlines, |_pid| {
                attempts += 1;
                false
            });

        assert_eq!(result.unwrap(), StartupLoopOutcome::TimedOut);
        assert!(attempts > 0);
    }

    #[test]
    fn process_exits_returns_error() {
        let mut source =
            MockEventSource::empty().with_exit_at(Duration::from_millis(10), "exited 0");
        let deadlines = StartupProbeDeadline::new(Duration::from_millis(500));

        let result =
            run_startup_loop_core(&mut source, Duration::from_millis(1), &deadlines, |_pid| {
                false
            });

        assert_eq!(result.unwrap_err(), StartupError::process_gone("exited 0"));
    }

    #[test]
    fn exec_chain_multiple_non_python_execs_before_python() {
        let mut source = MockEventSource::empty()
            .with_exec_at(Duration::from_millis(20))
            .with_exec_at(Duration::from_millis(40))
            .with_exec_at(Duration::from_millis(60));
        let deadlines = StartupProbeDeadline::new(Duration::from_millis(500));
        let mut attempts = 0;

        let result =
            run_startup_loop_core(&mut source, Duration::from_millis(1), &deadlines, |_pid| {
                attempts += 1;
                attempts >= 5
            });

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
            |_pid| false, // create always fails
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

        let result =
            run_startup_loop_core(&mut source, Duration::from_millis(1), &deadlines, |_pid| {
                false
            });

        assert_eq!(
            result.unwrap_err(),
            StartupError::operation("ptrace continue", "ESRCH")
        );
    }
}
