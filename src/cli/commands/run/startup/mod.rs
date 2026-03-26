//! Spawn-startup probing for the `run` command.
//!
//! After spawning a target process, the profiler needs to discover whether it
//! is Python before entering the sampling loop. This module drives that
//! startup probe: it polls for exec transitions and periodically attempts
//! unwinder creation, timing out to a native-only fallback when appropriate.
use super::RunOptions;
#[cfg(feature = "native")]
use crate::cli::output::warn_with;
use crate::cli::output::{
    detected_unsupported_python_runtime, unsupported_python_runtime_message,
    version_is_definitively_unsupported, CliDiagnostic, UnsupportedPythonRuntimeMessage,
};
use crate::cli::unwinder::AnyUnwinder;
use chronon::error_messages::program_display_name;
use chronon::UnwinderConfig;
use chronon_process::startup::ExecutableKind;
use chronon_python_engine::runtime::detect_python_version_from_executable;
use chronon_suspend::spawn_tracing::{
    ProcessExit, SpawnTraceConfig, SpawnTraceError, SpawnTraceEvent, SpawnTraceSession,
    SpawnTraceWait,
};
use std::fmt;
use std::io::ErrorKind;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, ExitStatus};
use std::time::{Duration, Instant};

/// Default startup probe timeout in milliseconds.
pub const DEFAULT_STARTUP_TIMEOUT_MS: u64 = 500;

const FIX_RETRY_PYTHON_OR_NATIVE: &str = "Retry with a Python process that stays alive long enough to sample, or use `--mode wall` / `--mode cpu` with `--native` for non-Python targets.";
const FIX_USE_NATIVE_MODE: &str =
    "Use `--mode wall` or `--mode cpu` with `--native`, or point Chronon at a Python process.";
/// Give the initial traced startup stop its own minimum budget.
///
/// The first `PTRACE_TRACEME` / `PT_TRACE_ME` stop is an OS-level spawn
/// handshake, not the Python-readiness probe itself. If we charge both phases
/// against the same tiny default budget, direct spawned binaries can time out
/// before startup probing even begins.
const MIN_INITIAL_ATTACH_TIMEOUT: Duration = Duration::from_secs(2);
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
    ProcessGone(ProcessExit),
    /// A deadline expired while waiting for a startup event.
    TimedOut { wait: SpawnTraceWait },
    /// A direct user-facing diagnostic with a clear summary/fix.
    Direct {
        summary: String,
        detail: String,
        fix: String,
    },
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
    pub(super) fn process_gone(exit: ProcessExit) -> Self {
        Self::ProcessGone(exit)
    }

    /// Create a [`TimedOut`](Self::TimedOut) error.
    pub(super) fn timed_out(wait: SpawnTraceWait) -> Self {
        Self::TimedOut { wait }
    }

    /// Create a direct user-facing startup error.
    pub(super) fn direct(
        summary: impl Into<String>,
        detail: impl Into<String>,
        fix: impl Into<String>,
    ) -> Self {
        Self::Direct {
            summary: summary.into(),
            detail: detail.into(),
            fix: fix.into(),
        }
    }

    /// Create an unsupported-Python startup error.
    pub(super) fn unsupported_python(message: UnsupportedPythonRuntimeMessage) -> Self {
        Self::Direct {
            summary: message.summary,
            detail: message.cause,
            fix: message.fix.into(),
        }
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
            Self::Message(message) => f.write_str(message),
            Self::ProcessGone(exit) => write!(f, "process {exit} during startup"),
            Self::Operation { step, detail } => write!(f, "{step} failed: {detail}"),
            Self::TimedOut { wait } => write!(f, "timed out waiting for {}", wait.description()),
            Self::Direct { detail, .. } => f.write_str(detail),
            Self::Cleanup { startup, cleanup } => {
                write!(f, "{startup}; cleanup failed: {cleanup}")
            }
        }
    }
}

impl std::error::Error for StartupError {}

impl StartupError {
    pub(super) fn into_diagnostic(self, command: &str, executable: &str) -> CliDiagnostic {
        match self {
            Self::ProcessGone(exit) => process_gone_diagnostic(command, executable, exit),
            Self::Cleanup { startup, cleanup } => startup
                .into_diagnostic(command, executable)
                .note(format!(
                    "Cleanup after the failed startup also reported: {cleanup}"
                )),
            Self::TimedOut { wait } => CliDiagnostic::error(
                "Chronon couldn't make the spawned process ready for profiling in time.",
            )
            .cause(format!(
                "Startup probing timed out while waiting for {}.",
                wait.description()
            ))
            .fix("If the command is short-lived, use a longer-running workload or attach to an existing process with `--pid`."),
            Self::Direct {
                summary,
                detail,
                fix,
            } => CliDiagnostic::error(summary).cause(detail).fix(fix),
            Self::Operation { step, detail } => CliDiagnostic::error(
                "Chronon hit an operating-system error while preparing the spawned process for profiling.",
            )
            .cause(format!("{step} failed: {detail}"))
            .fix("Retry the command. If this keeps happening, capture the full diagnostic and report it."),
            Self::Message(message) => CliDiagnostic::error(
                "Chronon couldn't make the spawned process ready for profiling.",
            )
            .cause(message)
            .fix("If the command is not Python, retry with `--native` or `--native-only`. If it exits quickly, run a longer-lived target or attach with `--pid`."),
        }
    }
}

fn process_gone_diagnostic(command: &str, executable: &str, exit: ProcessExit) -> CliDiagnostic {
    match exit {
        ProcessExit::Exited(0) => {
            let mut diagnostic = CliDiagnostic::error(
                "The target command finished before Chronon could collect its first sample.",
            )
            .detail(format!(
                "`{command}` exited successfully while Chronon was still attaching and probing startup state."
            ))
            .fix("Retry with a longer-lived workload, or start the target first and attach to it with `--pid`.");

            if let Some(message) = detect_unsupported_python_runtime_from_executable(executable) {
                diagnostic = diagnostic
                    .note(format!(
                        "{} Python stack collection would still have failed even if the process had stayed alive longer.",
                        message.cause
                    ))
                    .fix("Retry with a longer-lived workload, or start the target first and attach with `--pid`. If you need Python stacks, use upstream CPython 3.13+ or a Chronon-patched 3.12 runtime; for native-only data, use `--native-only`.");
            }

            diagnostic
        }
        ProcessExit::Exited(code) => CliDiagnostic::error(
            "The target command exited before Chronon could begin sampling.",
        )
        .cause(format!("`{command}` exited during startup with code {code}."))
        .fix("Inspect the command's own output above, then retry once it stays alive long enough to sample."),
        ref exit @ ProcessExit::Signaled(_) => CliDiagnostic::error(
            "The target command was terminated before Chronon could begin sampling.",
        )
        .cause(format!("`{command}` {exit} during startup."))
        .fix("Inspect the command's own output above and any external supervisor limits, then retry."),
        ProcessExit::Disappeared => CliDiagnostic::error(
            "The target command disappeared before Chronon could begin sampling.",
        )
        .detail(format!(
            "Chronon lost the spawned process `{command}` before startup probing completed."
        ))
        .fix("Retry with a longer-lived workload, or attach to an existing process with `--pid`."),
    }
}

fn detect_unsupported_python_runtime_from_executable(
    executable: &str,
) -> Option<UnsupportedPythonRuntimeMessage> {
    let version = detect_python_version_from_executable(executable)?;
    // Executable-only version probing cannot distinguish Chronon's patched 3.12
    // runtime from upstream 3.12, so only emit the fast-exit unsupported hint
    // when the version alone is enough to prove incompatibility.
    if !version_is_definitively_unsupported(&version) {
        return None;
    }
    Some(unsupported_python_runtime_message(&version))
}

/// Build a warning diagnostic explaining why Chronon falls back to native-only mode.
#[cfg(feature = "native")]
fn native_fallback_warning(
    executable: &str,
    timeout: Duration,
    unsupported: Option<UnsupportedPythonRuntimeMessage>,
    executable_kind: ExecutableKind,
    last_python_err: Option<&str>,
) -> CliDiagnostic {
    if let Some(message) = unsupported {
        return CliDiagnostic::warning(
            "Python stack collection is unavailable for this interpreter. Chronon will continue in native-only mode.",
        )
        .detail(message.cause);
    }

    let program = program_display_name(executable);

    match executable_kind {
        ExecutableKind::PythonBinary => {
            let mut diagnostic = CliDiagnostic::warning(format!(
                "Chronon will continue in native-only mode because `{program}` did not become ready for Python stack collection within {} ms.",
                timeout.as_millis()
            ))
            .detail(
                "The process looked like Python, but the runtime never exposed the debug-offset data Chronon needs before the startup timeout expired.",
            );
            if let Some(err) = last_python_err {
                diagnostic = diagnostic.note(format!("Last Python startup probe result: {err}"));
            }
            diagnostic
        }
        ExecutableKind::NativeBinary => CliDiagnostic::warning(format!(
            "The spawned program `{program}` is not a Python interpreter. Chronon will continue in native-only mode."
        ))
        .detail(format!(
            "During Chronon's {} ms startup probe, `{program}` never loaded a Python runtime. It stayed a native process, so there were no Python frames to inspect.",
            timeout.as_millis(),
        )),
        ExecutableKind::Unknown => {
            let mut diagnostic = CliDiagnostic::warning(format!(
                "Chronon will continue in native-only mode because `{program}` did not become ready for Python stack collection within {} ms.",
                timeout.as_millis()
            ))
            .detail(
                "Chronon could not confirm a Python runtime before the startup timeout expired.",
            );
            if let Some(err) = last_python_err {
                diagnostic = diagnostic.note(format!("Last Python startup probe result: {err}"));
            }
            diagnostic
        }
    }
}

fn exit_status_to_process_exit(status: ExitStatus) -> ProcessExit {
    if let Some(code) = status.code() {
        return ProcessExit::Exited(code);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Some(signal) = status.signal() {
        return ProcessExit::Signaled(signal);
    }

    ProcessExit::Disappeared
}

/// Configuration snapshot passed into the startup probe loop.
///
/// Captures everything the loop needs to create unwinders and decide on
/// fallback behavior, without holding mutable references to the child.
#[derive(Clone, Copy)]
pub(super) struct StartupProbeContext<'a> {
    executable: &'a str,
    launch_kind: ExecutableKind,
    direct_binary_launch: bool,
    #[cfg_attr(not(feature = "native"), allow(dead_code))]
    mode: chronon::ProfilingMode,
    opts: &'a RunOptions,
    unwinder_config: UnwinderConfig,
    startup_timeout: Duration,
}

impl<'a> StartupProbeContext<'a> {
    /// Build a context from the spawn request parameters.
    pub(super) fn new(
        executable: &'a str,
        launch_kind: ExecutableKind,
        direct_binary_launch: bool,
        mode: chronon::ProfilingMode,
        opts: &'a RunOptions,
        unwinder_config: UnwinderConfig,
        startup_timeout: Duration,
    ) -> Self {
        Self {
            executable,
            launch_kind,
            direct_binary_launch,
            mode,
            opts,
            unwinder_config,
            startup_timeout,
        }
    }
    pub(super) fn startup_timeout(self) -> Duration {
        self.startup_timeout
    }

    pub(super) fn initial_attach_timeout(self) -> Duration {
        self.startup_timeout().max(MIN_INITIAL_ATTACH_TIMEOUT)
    }

    /// Attempt to create a Python-aware unwinder for `pid`.
    ///
    /// # Errors
    ///
    /// Returns an error if the process is not Python or the runtime is not
    /// yet initialized.
    pub(super) fn create_unwinder(self, pid: i32) -> chronon::Result<AnyUnwinder> {
        AnyUnwinder::create(pid, self.unwinder_config)
    }

    fn effective_executable_kind(self, pid: i32) -> ExecutableKind {
        match classify_process_executable(pid) {
            ExecutableKind::Unknown if self.direct_binary_launch => self.launch_kind,
            kind => kind,
        }
    }

    fn recover_initial_attach_timeout(self, pid: i32) -> Option<StartupResult<AnyUnwinder>> {
        if !self.direct_binary_launch {
            return None;
        }
        let executable_kind = match classify_process_executable(pid) {
            ExecutableKind::Unknown => self.launch_kind,
            kind => kind,
        };
        matches!(executable_kind, ExecutableKind::NativeBinary)
            .then(|| self.fallback_with_kind(pid, executable_kind, None))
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
        let executable_kind = self.effective_executable_kind(pid);
        self.fallback_with_kind(pid, executable_kind, last_python_err)
    }

    fn fallback_with_kind(
        self,
        pid: i32,
        executable_kind: ExecutableKind,
        last_python_err: Option<String>,
    ) -> StartupResult<AnyUnwinder> {
        // Probe once and reuse across all branches.
        let unsupported = detected_unsupported_python_runtime(pid);
        let last_python_err = last_python_err.as_deref();

        if self.opts.capture.mode.requires_python() {
            if let Some(message) = unsupported {
                return Err(StartupError::unsupported_python(message));
            }
            return Err(match executable_kind {
                ExecutableKind::PythonBinary => {
                    let summary = format!(
                        "The spawned command never became the Python runtime required by `--mode {}`.",
                        self.opts.capture.mode.name()
                    );
                    let detail = match last_python_err {
                        Some(e) => format!(
                            "Chronon started `{}`, but startup probing never found a Python runtime suitable for `--mode {}`. {e}",
                            self.executable,
                            self.opts.capture.mode.name(),
                        ),
                        None => format!(
                            "Chronon started `{}`, but startup probing never found a Python runtime suitable for `--mode {}`.",
                            self.executable,
                            self.opts.capture.mode.name()
                        ),
                    };
                    StartupError::direct(summary, detail, FIX_RETRY_PYTHON_OR_NATIVE)
                }
                ExecutableKind::NativeBinary => {
                    let detail = match last_python_err {
                        Some(e) => format!(
                            "`{}` did not expose a Python runtime for `--mode {}`. {e}",
                            self.executable,
                            self.opts.capture.mode.name(),
                        ),
                        None => format!(
                            "`{}` is a native executable, not a Python process, so `--mode {}` cannot work.",
                            self.executable,
                            self.opts.capture.mode.name(),
                        ),
                    };
                    StartupError::direct(
                        format!(
                            "The spawned command is not a Python process, so `--mode {}` cannot work.",
                            self.opts.capture.mode.name()
                        ),
                        detail,
                        FIX_USE_NATIVE_MODE,
                    )
                }
                ExecutableKind::Unknown => {
                    let summary = format!(
                        "The spawned command never became the Python runtime required by `--mode {}`.",
                        self.opts.capture.mode.name()
                    );
                    let detail = match last_python_err {
                        Some(e) => format!(
                            "Chronon started `{}`, but startup probing never found a Python runtime suitable for `--mode {}`. {e}",
                            self.executable,
                            self.opts.capture.mode.name(),
                        ),
                        None => format!(
                            "Chronon started `{}`, but startup probing never found a Python runtime suitable for `--mode {}`.",
                            self.executable,
                            self.opts.capture.mode.name()
                        ),
                    };
                    StartupError::direct(summary, detail, FIX_RETRY_PYTHON_OR_NATIVE)
                }
            });
        }
        if !self.opts.capture.native {
            if let Some(message) = unsupported {
                return Err(StartupError::unsupported_python(message));
            }
            return Err(match executable_kind {
                ExecutableKind::PythonBinary => StartupError::direct(
                    "The spawned command did not expose a supported Python runtime.",
                    format!(
                        "`{}` never exposed the Python runtime debug offsets Chronon needs for Python stack collection.",
                        self.executable
                    ),
                    "If the command is really non-Python, retry with `--native` or `--native-only`. If it is Python, use a supported runtime or attach to a longer-lived target with `--pid`.",
                ),
                ExecutableKind::NativeBinary => {
                    let program = program_display_name(self.executable);
                    StartupError::direct(
                        format!("The spawned program `{program}` is not a Python interpreter."),
                        format!(
                            "During Chronon's {} ms startup probe, `{program}` never loaded a Python runtime. It stayed a native process, so there were no Python frames to inspect.",
                            self.startup_timeout().as_millis(),
                        ),
                        "Retry with `--native` to collect native stacks too, or `--native-only` to skip Python detection entirely.",
                    )
                }
                ExecutableKind::Unknown => StartupError::direct(
                    "The spawned command did not expose a Python runtime.",
                    format!(
                        "Chronon could not confirm a Python runtime for `{}` before startup probing ended.",
                        self.executable
                    ),
                    "Retry with `--native` or `--native-only` if the command is not Python. If it is Python, use a supported runtime or attach to a longer-lived target with `--pid`.",
                ),
            });
        }
        #[cfg(feature = "native")]
        {
            warn_with(native_fallback_warning(
                self.executable,
                self.startup_timeout(),
                unsupported,
                executable_kind,
                last_python_err,
            ));
            AnyUnwinder::create_native_only(
                pid,
                self.mode,
                self.unwinder_config.native,
                self.unwinder_config.collect_stats(),
            )
            .map_err(|e| StartupError::message(format!("Failed to create native unwinder: {e}")))
        }
        #[cfg(not(feature = "native"))]
        {
            Err(StartupError::message(match executable_kind {
                ExecutableKind::PythonBinary => format!(
                    "Command '{}' did not expose Python runtime debug offsets. \
                     Build with the `native` feature to profile non-Python binaries.",
                    self.executable
                ),
                ExecutableKind::NativeBinary => format!(
                    "Command '{}' is not a Python process. \
                     Build with the `native` feature to profile non-Python binaries.",
                    self.executable
                ),
                ExecutableKind::Unknown => format!(
                    "Command '{}' did not expose a Python runtime. \
                     Build with the `native` feature to profile non-Python binaries, or retry with a supported Python target.",
                    self.executable
                ),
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

struct UntracedStartupAdapter<'a> {
    child: &'a mut Child,
    pid: i32,
}

impl StartupEventSource for UntracedStartupAdapter<'_> {
    fn pid_raw(&self) -> i32 {
        self.pid
    }

    fn poll_event(&mut self) -> StartupResult<StartupEvent> {
        match self.child.try_wait() {
            Ok(Some(status)) => Ok(StartupEvent::ProcessGone(StartupError::process_gone(
                exit_status_to_process_exit(status),
            ))),
            Ok(None) => Ok(StartupEvent::Idle),
            Err(err) => Err(StartupError::message(format!(
                "Failed checking child status during startup: {err}"
            ))),
        }
    }

    fn resume(&self) -> StartupResult<()> {
        Ok(())
    }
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
            SpawnTraceEvent::ProcessGone(exit) => {
                Ok(StartupEvent::ProcessGone(StartupError::process_gone(exit)))
            }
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
        SpawnTraceError::TimedOut { wait } => StartupError::timed_out(wait),
    }
}

fn is_initial_attach_timeout(err: &StartupError) -> bool {
    matches!(
        err,
        StartupError::TimedOut {
            wait: SpawnTraceWait::InitialTraceStop
        }
    )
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

struct StartupProbeResult {
    outcome: StartupLoopOutcome,
    unwinder: Option<AnyUnwinder>,
    last_python_err: Option<String>,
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
fn probe_startup(
    source: &mut impl StartupEventSource,
    context: StartupProbeContext<'_>,
    deadlines: &StartupProbeDeadline,
) -> StartupResult<StartupProbeResult> {
    let pid = source.pid_raw();
    tracing::debug!(
        pid,
        executable = context.executable,
        launch_kind = ?context.launch_kind,
        direct_binary_launch = context.direct_binary_launch,
        mode = context.opts.capture.mode.name(),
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
    Ok(StartupProbeResult {
        outcome,
        unwinder,
        last_python_err,
    })
}

fn finish_startup_probe(
    pid: i32,
    context: StartupProbeContext<'_>,
    probe: StartupProbeResult,
) -> StartupResult<AnyUnwinder> {
    match probe.outcome {
        StartupLoopOutcome::Created => {
            tracing::debug!(pid, "startup probing completed successfully");
            Ok(probe.unwinder.expect(
                "run_startup_loop_core returned Created but unwinder closure was never called",
            ))
        }
        StartupLoopOutcome::TimedOut => {
            let libpython_loaded = process_has_loaded_libpython(pid);
            tracing::debug!(
                pid,
                libpython_loaded,
                last_python_error = probe.last_python_err.as_deref().unwrap_or("<none>"),
                "startup probe timed out; evaluating fallback"
            );
            let timeout_err = match (probe.last_python_err, libpython_loaded) {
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

fn run_startup_loop(
    source: &mut impl StartupEventSource,
    context: StartupProbeContext<'_>,
    deadlines: &StartupProbeDeadline,
) -> StartupResult<AnyUnwinder> {
    let pid = source.pid_raw();
    let probe = probe_startup(source, context, deadlines)?;
    finish_startup_probe(pid, context, probe)
}

fn attach_traced_startup<T>(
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
    .map_err(map_spawn_trace_error)?;
    let deadlines = StartupProbeDeadline::from_deadline(Instant::now() + context.startup_timeout());
    Ok((session, deadlines))
}

#[cfg(target_os = "linux")]
fn process_has_loaded_libpython(pid: i32) -> bool {
    chronon_process::startup::linux::process_has_loaded_libpython(pid)
}

#[cfg(target_os = "macos")]
fn process_has_loaded_libpython(pid: i32) -> bool {
    chronon_process::startup::macos::process_has_loaded_libpython(pid)
}

#[cfg(target_os = "linux")]
fn classify_process_executable(pid: i32) -> ExecutableKind {
    chronon_process::startup::linux::classify_process_executable(pid)
}

#[cfg(target_os = "macos")]
fn classify_process_executable(pid: i32) -> ExecutableKind {
    chronon_process::startup::macos::classify_process_executable(pid)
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
) -> StartupResult<AnyUnwinder> {
    let pid = child.id() as i32;
    tracing::debug!(
        pid,
        executable = context.executable,
        launch_kind = ?context.launch_kind,
        direct_binary_launch = context.direct_binary_launch,
        mode = context.opts.capture.mode.name(),
        native = context.opts.capture.native,
        native_only = context.opts.capture.native_only,
        "spawn startup probing requested"
    );
    let (session, deadlines) =
        match attach_traced_startup(pid, context, SpawnTraceSession::attach_traceme_child) {
            Ok(parts) => parts,
            Err(err) => {
                if is_initial_attach_timeout(&err) {
                    if let Some(recovered) = context.recover_initial_attach_timeout(pid) {
                        return match recovered {
                            Ok(unwinder) => Ok(unwinder),
                            Err(recovered_err) => {
                                cleanup_failed_spawn_startup_child(child, pid, recovered_err)
                            }
                        };
                    }
                }
                return cleanup_failed_spawn_startup_child(child, pid, err);
            }
        };
    // The PTRACE_TRACEME relationship (owned by the adapter/session) must be
    // fully released before the profiling loop's PTRACE_SEIZE can attach.
    // The explicit drop(adapter) below ensures this ordering.
    let mut adapter = TracedStartupAdapter { session };
    let probe = probe_startup(&mut adapter, context, &deadlines);
    drop(adapter);
    let result = match probe {
        Ok(probe) => finish_startup_probe(pid, context, probe),
        Err(err) => Err(err),
    };
    match result {
        Ok(unwinder) => {
            tracing::debug!(pid, "spawn startup probing finished successfully");
            Ok(unwinder)
        }
        Err(err) => cleanup_failed_spawn_startup_child(child, pid, err),
    }
}

/// Run untraced startup probing: poll for Python readiness without ptrace,
/// relying only on `try_wait` for liveness.
///
/// Used when traced startup is disabled (e.g. `--native` on non-Python binaries).
///
/// # Errors
///
/// Returns an error message if the child exits or the probe times out
/// without a viable fallback.
pub(super) fn run_untraced_spawn_startup(
    child: &mut Child,
    context: StartupProbeContext<'_>,
) -> StartupResult<AnyUnwinder> {
    let pid = child.id() as i32;
    let deadlines = StartupProbeDeadline::from_deadline(Instant::now() + context.startup_timeout());
    let mut adapter = UntracedStartupAdapter { child, pid };
    run_startup_loop(&mut adapter, context, &deadlines)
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
        Err(ref err) if is_benign_child_cleanup_error(err) => {
            tracing::debug!(pid, "startup child already reaped before cleanup");
            return Ok(());
        }
        _ => {}
    }

    let mut cleanup_error = match child.kill() {
        Ok(()) => None,
        // ESRCH: process is already gone, not an error.
        Err(ref err) if is_benign_child_cleanup_error(err) => {
            tracing::debug!(pid, "startup child already gone when attempting kill");
            return Ok(());
        }
        Err(err) => Some(format!("failed to kill child process: {err}")),
    };

    for _ in 0..max_retries {
        match child.try_wait() {
            Ok(Some(_)) => return Ok(()),
            Ok(None) => std::thread::sleep(retry_interval),
            Err(err) if is_benign_child_cleanup_error(&err) => return Ok(()),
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
) -> StartupResult<AnyUnwinder> {
    if matches!(err, StartupError::ProcessGone(_)) {
        tracing::debug!(
            pid,
            "spawn startup already observed target exit; skipping redundant child cleanup"
        );
        return Err(err);
    }

    tracing::debug!(pid, error = %err, "spawn startup probing failed; cleaning up child");
    match cleanup_failed_spawn_child_with_retries(
        child,
        FAILED_SPAWN_CLEANUP_MAX_RETRIES,
        FAILED_SPAWN_CLEANUP_RETRY_INTERVAL,
    ) {
        Ok(()) => {
            tracing::debug!(pid, "failed startup child cleanup completed");
            Err(err)
        }
        Err(cleanup_err) => {
            tracing::debug!(pid, cleanup_error = %cleanup_err, "failed startup child cleanup also failed");
            Err(err.with_cleanup(cleanup_err))
        }
    }
}

pub(super) fn is_benign_child_cleanup_error(err: &std::io::Error) -> bool {
    matches!(err.kind(), ErrorKind::InvalidInput | ErrorKind::NotFound)
        || matches!(err.raw_os_error(), Some(libc::ESRCH | libc::ECHILD))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::commands::run::RunOptions;
    use crate::cli::CaptureOptions;
    use std::collections::VecDeque;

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
        RunOptions {
            capture: CaptureOptions::default(),
            binary_compression: false,
            gecko_skip_idle: false,
        }
    }

    #[test]
    fn initial_attach_timeout_has_two_second_floor() {
        let opts = run_options();
        let context = StartupProbeContext::new(
            "/usr/bin/sleep",
            ExecutableKind::Unknown,
            false,
            chronon::ProfilingMode::Wall,
            &opts,
            chronon::UnwinderConfig::default(),
            Duration::from_millis(500),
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
            chronon::ProfilingMode::Wall,
            &opts,
            chronon::UnwinderConfig::default(),
            Duration::from_secs(5),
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
            chronon::ProfilingMode::Wall,
            &opts,
            chronon::UnwinderConfig::default(),
            Duration::from_millis(120),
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
    fn non_python_native_fallback_warning_mentions_probe_result() {
        let rendered = native_fallback_warning(
            "/usr/bin/sleep",
            Duration::from_millis(500),
            None,
            ExecutableKind::NativeBinary,
            None,
        )
        .render();

        assert!(rendered.contains("The spawned program `sleep` is not a Python interpreter."));
        assert!(rendered.contains("500 ms startup probe"));
        assert!(rendered.contains("never loaded a Python runtime"));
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
        let mut source = MockEventSource::empty()
            .with_exit_at(Duration::from_millis(10), ProcessExit::Exited(0));
        let deadlines = StartupProbeDeadline::new(Duration::from_millis(500));

        let result =
            run_startup_loop_core(&mut source, Duration::from_millis(1), &deadlines, |_pid| {
                false
            });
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
