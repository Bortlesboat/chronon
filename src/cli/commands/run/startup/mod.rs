//! Spawn-startup probing for the `run` command.
//!
//! After spawning a target process, the profiler needs to discover whether it
//! is Python before entering the sampling loop. This module drives that
//! startup probe: it polls for exec transitions and periodically attempts
//! unwinder creation, timing out with a user-facing error when the requested
//! profiling mode never becomes ready.
use super::lifecycle::{kill_descendants, kill_direct_children_best_effort};
use super::RunOptions;
use crate::cli::output::{
    detected_unsupported_python_runtime, unsupported_python_runtime_message,
    version_is_definitively_unsupported, CliDiagnostic, UnsupportedPythonRuntimeMessage,
};
use crate::cli::unwinder::AnyUnwinder;
use chronon::error_messages::program_display_name;
use chronon::Error as ChrononError;
use chronon::UnwinderConfig;
use chronon_process::children::discover_children;
use chronon_process::startup::ExecutableKind;
use chronon_process::state::{process_exists, process_image_identity};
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
/// Minimum interval between repeated debug progress updates while startup is
/// still waiting for Python readiness.
const STARTUP_DEBUG_PROGRESS_INTERVAL: Duration = Duration::from_millis(250);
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

pub(super) struct StartupTarget {
    pub(super) pid: i32,
    pub(super) unwinder: AnyUnwinder,
}

impl StartupTarget {
    pub(super) fn new(pid: i32, unwinder: AnyUnwinder) -> Self {
        Self { pid, unwinder }
    }
}

/// Whether to follow into a forked Python child of a non-Python wrapper.
///
/// Chronon supports the obvious case only: the wrapper has exactly one Python
/// child. Multi-child wrappers error out (see `multiple_python_children_error`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ForkedChildPolicy {
    Ignore,
    Follow,
}

impl ForkedChildPolicy {
    /// Spawn-mode default: follow forked children unless the spawned target was
    /// already classified as Python (no wrapper to fork through).
    pub(super) fn for_launch_kind(launch_kind: ExecutableKind) -> Self {
        if matches!(launch_kind, ExecutableKind::PythonBinary) {
            Self::Ignore
        } else {
            Self::Follow
        }
    }

    pub(super) fn should_follow(self) -> bool {
        matches!(self, Self::Follow)
    }
}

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
    opts: &'a RunOptions,
    unwinder_config: UnwinderConfig,
    startup_timeout: Duration,
    forked_child_policy: ForkedChildPolicy,
}

impl<'a> StartupProbeContext<'a> {
    /// Build a context from the spawn request parameters.
    pub(super) fn new(
        executable: &'a str,
        launch_kind: ExecutableKind,
        direct_binary_launch: bool,
        opts: &'a RunOptions,
        unwinder_config: UnwinderConfig,
        startup_timeout: Duration,
        forked_child_policy: ForkedChildPolicy,
    ) -> Self {
        Self {
            executable,
            launch_kind,
            direct_binary_launch,
            opts,
            unwinder_config,
            startup_timeout,
            forked_child_policy,
        }
    }
    pub(super) fn startup_timeout(self) -> Duration {
        self.startup_timeout
    }

    pub(super) fn forked_child_policy(self) -> ForkedChildPolicy {
        self.forked_child_policy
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

    /// Return an error explaining why the target cannot be profiled with the
    /// requested mode.
    ///
    /// # Errors
    ///
    /// Returns a [`StartupError`] if the profiling mode requires Python but
    /// the target never becomes Python-ready within the startup window.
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
                ExecutableKind::PythonBinary | ExecutableKind::Unknown => {
                    let summary = format!(
                        "The target process never became the Python runtime required by `--mode {}`.",
                        self.opts.capture.mode.name()
                    );
                    let detail = match last_python_err {
                        Some(e) => format!(
                            "Chronon observed `{}`, but startup probing never found a Python runtime suitable for `--mode {}`. {e}",
                            self.executable,
                            self.opts.capture.mode.name(),
                        ),
                        None => format!(
                            "Chronon observed `{}`, but startup probing never found a Python runtime suitable for `--mode {}`.",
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
                            "The target process is not a Python process, so `--mode {}` cannot work.",
                            self.opts.capture.mode.name()
                        ),
                        detail,
                        FIX_USE_NATIVE_MODE,
                    )
                }
            });
        }
        if !self.opts.capture.native {
            if let Some(message) = unsupported {
                return Err(StartupError::unsupported_python(message));
            }
            return Err(match executable_kind {
                ExecutableKind::PythonBinary => StartupError::direct(
                    "The target process did not expose a supported Python runtime.",
                    format!(
                        "`{}` never exposed the Python runtime debug offsets Chronon needs for Python stack collection.",
                        self.executable
                    ),
                    "If the command is really non-Python, retry with `--native` or `--native-only`. If it is Python, use a supported runtime or attach to a longer-lived target with `--pid`.",
                ),
                ExecutableKind::NativeBinary => {
                    let program = program_display_name(self.executable);
                    StartupError::direct(
                        format!("The target process `{program}` is not a Python interpreter."),
                        format!(
                            "During Chronon's {} ms startup probe, `{program}` never loaded a Python runtime. It stayed a native process, so there were no Python frames to inspect.",
                            self.startup_timeout().as_millis(),
                        ),
                        "Retry with `--native` to collect native stacks too, or `--native-only` to skip Python detection entirely.",
                    )
                }
                ExecutableKind::Unknown => StartupError::direct(
                    "The target process did not expose a Python runtime.",
                    format!(
                        "Chronon could not confirm a Python runtime for `{}` before startup probing ended.",
                        self.executable
                    ),
                    "Retry with `--native` or `--native-only` if the command is not Python. If it is Python, use a supported runtime or attach to a longer-lived target with `--pid`.",
                ),
            });
        }
        if let Some(message) = unsupported {
            return Err(StartupError::unsupported_python(message));
        }

        let program = program_display_name(self.executable);
        Err(match executable_kind {
            ExecutableKind::PythonBinary => {
                let mut detail = format!(
                    "`{program}` looked like Python, but it never exposed the runtime data Chronon needs before the {} ms startup timeout expired.",
                    self.startup_timeout().as_millis()
                );
                if let Some(err) = last_python_err {
                    detail.push(' ');
                    detail.push_str(err);
                }
                StartupError::direct(
                    "The target never became ready for `--native` hybrid profiling.",
                    detail,
                    "Retry with a Python process that stays alive long enough to expose its runtime, or use `--native-only` if you only need native stacks.",
                )
            }
            ExecutableKind::NativeBinary => StartupError::direct(
                format!("`--native` requires a Python process, but `{program}` is native-only."),
                format!(
                    "During Chronon's {} ms startup probe, `{program}` never loaded a Python runtime. If you want native-only profiling, use `--native-only` explicitly.",
                    self.startup_timeout().as_millis()
                ),
                "Use `--native-only` for native binaries, or point Chronon at a Python process for hybrid profiling.",
            ),
            ExecutableKind::Unknown => {
                let mut detail = format!(
                    "Chronon could not confirm a Python runtime for `{}` before the {} ms startup timeout expired.",
                    self.executable,
                    self.startup_timeout().as_millis()
                );
                if let Some(err) = last_python_err {
                    detail.push(' ');
                    detail.push_str(err);
                }
                StartupError::direct(
                    "The target never became ready for `--native` hybrid profiling.",
                    detail,
                    "Retry with a Python process that stays alive long enough to expose its runtime, or use `--native-only` if you only need native stacks.",
                )
            }
        })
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

struct AttachedPidStartupAdapter {
    pid: i32,
}

impl StartupEventSource for AttachedPidStartupAdapter {
    fn pid_raw(&self) -> i32 {
        self.pid
    }

    fn poll_event(&mut self) -> StartupResult<StartupEvent> {
        if process_exists(self.pid) {
            Ok(StartupEvent::Idle)
        } else {
            Ok(StartupEvent::ProcessGone(StartupError::process_gone(
                ProcessExit::Disappeared,
            )))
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
    target: Option<StartupTarget>,
    last_python_err: Option<String>,
}

/// Look for a single obvious Python child of `root_pid`. Three outcomes:
///
/// - exactly one Python child and we can build an unwinder for it → use it
/// - more than one Python child → error (chronon profiles one process per run)
/// - zero Python children, or the one we found isn't ready yet → return None
///   so the caller retries on the next probe iteration
fn try_create_direct_child_target(
    root_pid: i32,
    candidates: &[i32],
    context: StartupProbeContext<'_>,
) -> StartupResult<Option<StartupTarget>> {
    match candidates {
        [] => Ok(None),
        &[child_pid] => match context.create_unwinder(child_pid) {
            Ok(unwinder) => Ok(Some(StartupTarget::new(child_pid, unwinder))),
            // The child was here when we scanned /proc but has already
            // exited. Surface that directly instead of grinding on through
            // the deadline and reporting a generic timeout.
            Err(_) if !process_exists(child_pid) => {
                tracing::debug!(
                    target: "chronon::startup::children",
                    root_pid,
                    child_pid,
                    "single Python child exited before unwinder creation; reporting process_gone"
                );
                Err(StartupError::process_gone(ProcessExit::Disappeared))
            }
            Err(_) => Ok(None),
        },
        _ => Err(multiple_python_children_error(context, candidates)),
    }
}

fn python_child_pids(root_pid: i32) -> Vec<i32> {
    discover_children(root_pid)
        .into_iter()
        .filter(|pid| direct_child_looks_like_python(*pid))
        .collect()
}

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
/// [`multiple_python_children_error`] never fires. Requiring the set to
/// repeat across `STABILITY_PROBES * CHILD_PROBE_INTERVAL` (~30 ms) gives
/// late siblings time to show up, at the cost of an extra probe of
/// startup latency on the legitimate single-Python-child path.
const PYTHON_CHILDREN_STABILITY_PROBES: usize = 3;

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

fn direct_child_looks_like_python(pid: i32) -> bool {
    classify_process_executable(pid).is_python_binary() || process_has_loaded_libpython(pid)
}

fn multiple_python_children_error(context: StartupProbeContext<'_>, pids: &[i32]) -> StartupError {
    let pid_list = pids
        .iter()
        .map(i32::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    tracing::debug!(
        target: "chronon::startup::children",
        ?pids,
        executable = context.executable,
        "rejecting wrapper: multiple Python children found"
    );
    StartupError::direct(
        "The spawned wrapper started multiple Python child processes.",
        format!(
            "Chronon found Python child processes [{pid_list}] under `{}`. Chronon profiles one process per `run` invocation, so it can't pick one for you.",
            context.executable
        ),
        "Restructure the wrapper to start exactly one Python process, or start it separately and attach with `chronon run --pid <pid>`.",
    )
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
fn probe_startup(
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
        startup_timeout = ?context.startup_timeout,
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
    let mut last_python_err = None;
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
                    let error = e.to_string();
                    tracing::trace!(
                        target: "chronon::startup::probe",
                        pid,
                        error = %error,
                        "startup unwinder creation not ready yet"
                    );
                    last_python_err = Some(error);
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
                    if let Some(child_target) =
                        try_create_direct_child_target(pid, &candidates, context)?
                    {
                        tracing::debug!(
                            target: "chronon::startup::children",
                            root_pid = pid,
                            child_pid = child_target.pid,
                            "startup selected forked Python child"
                        );
                        target = Some(child_target);
                        return Ok(true);
                    }
                }
            }

            Ok(false)
        },
    )?;
    Ok(StartupProbeResult {
        outcome,
        target,
        last_python_err,
    })
}

fn finish_startup_probe(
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
                "startup probe timed out; evaluating fallback"
            );
            let timeout_err = match (probe.last_python_err, libpython_loaded) {
                (Some(err), _) => Some(err),
                (None, true) => Some(
                    "detected loaded libpython, but Python unwinder initialization did not succeed before startup timeout".to_string(),
                ),
                (None, false) => None,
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

fn run_startup_loop(
    source: &mut impl StartupEventSource,
    context: StartupProbeContext<'_>,
    deadlines: &StartupProbeDeadline,
) -> StartupResult<StartupTarget> {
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
) -> StartupResult<StartupTarget> {
    let pid = child.id() as i32;
    tracing::debug!(
        target: "chronon::startup::probe",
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
                            Ok(unwinder) => Ok(StartupTarget::new(pid, unwinder)),
                            Err(recovered_err) => cleanup_failed_spawn_startup_child(
                                child,
                                pid,
                                recovered_err,
                                context,
                            ),
                        };
                    }
                }
                return cleanup_failed_spawn_startup_child(child, pid, err, context);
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
            tracing::debug!(
                target: "chronon::startup::probe",
                pid,
                "spawn startup probing finished successfully"
            );
            Ok(unwinder)
        }
        Err(err) => cleanup_failed_spawn_startup_child(child, pid, err, context),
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
/// without becoming ready for the requested profiling mode.
pub(super) fn run_untraced_spawn_startup(
    child: &mut Child,
    context: StartupProbeContext<'_>,
) -> StartupResult<StartupTarget> {
    let pid = child.id() as i32;
    let deadlines = StartupProbeDeadline::from_deadline(Instant::now() + context.startup_timeout());
    let mut adapter = UntracedStartupAdapter { child, pid };
    run_startup_loop(&mut adapter, context, &deadlines)
}

fn attached_pid_startup_diagnostic(
    pid: i32,
    executable: &str,
    startup_timeout: Duration,
    error: StartupError,
) -> CliDiagnostic {
    match error {
        StartupError::ProcessGone(exit) => CliDiagnostic::error(
            "The target process exited before Chronon could begin sampling.",
        )
        .cause(format!("Process {pid} {exit} during startup probing."))
        .fix("Retry with a longer-lived workload, or attach after the target has become a stable Python process."),
        StartupError::TimedOut { .. } => CliDiagnostic::error(
            "Chronon couldn't make the target process ready for profiling in time.",
        )
        .cause(format!(
            "Process {pid} never became ready for profiling within {} ms.",
            startup_timeout.as_millis()
        ))
        .fix("If the process is a wrapper that will exec Python, increase `--startup-timeout` or attach once Python is running. Use `--native-only` if you only need native stacks."),
        StartupError::Direct {
            summary,
            detail,
            fix,
        } => CliDiagnostic::error(summary).cause(detail).fix(fix),
        StartupError::Operation { step, detail } => CliDiagnostic::error(
            "Chronon hit an operating-system error while probing the target process for startup readiness.",
        )
        .cause(format!("{step} failed: {detail}"))
        .fix("Retry the attach. If this keeps happening, capture the diagnostic and report it."),
        StartupError::Message(message) => CliDiagnostic::error(
            "Chronon couldn't make the target process ready for profiling.",
        )
        .cause(message)
        .fix(format!(
            "If `{}` is not a Python process yet, retry with a longer startup timeout or use `--native-only` for native-only profiling.",
            program_display_name(executable)
        )),
        StartupError::Cleanup { startup, .. } => {
            attached_pid_startup_diagnostic(pid, executable, startup_timeout, *startup)
        }
    }
}

pub(super) fn run_attached_pid_startup_raw(
    pid: i32,
    context: StartupProbeContext<'_>,
) -> StartupResult<AnyUnwinder> {
    tracing::debug!(
        target: "chronon::startup::probe",
        pid,
        executable = context.executable,
        mode = context.opts.capture.mode.name(),
        native = context.opts.capture.native,
        native_only = context.opts.capture.native_only,
        "attached pid startup probing requested"
    );

    let deadlines = StartupProbeDeadline::from_deadline(Instant::now() + context.startup_timeout());
    let mut adapter = AttachedPidStartupAdapter { pid };
    run_startup_loop(&mut adapter, context, &deadlines).map(|target| target.unwinder)
}

pub(super) fn run_attached_pid_startup(
    pid: i32,
    context: StartupProbeContext<'_>,
) -> Result<AnyUnwinder, CliDiagnostic> {
    run_attached_pid_startup_raw(pid, context).map_err(|err| {
        attached_pid_startup_diagnostic(pid, context.executable, context.startup_timeout(), err)
    })
}

pub(super) fn attached_pid_executable(pid: i32) -> String {
    process_image_identity(pid)
        .map(|identity| identity.executable_path().to_owned())
        .unwrap_or_else(|| format!("pid {pid}"))
}

fn cleanup_failed_spawn_child_with_retries(
    child: &mut Child,
    max_retries: usize,
    retry_interval: Duration,
) -> Result<(), String> {
    let pid = child.id() as i32;
    tracing::debug!(
        target: "chronon::startup::cleanup",
        pid,
        max_retries,
        ?retry_interval,
        "cleaning up failed startup child"
    );
    match child.try_wait() {
        Ok(Some(_)) => {
            tracing::debug!(
                target: "chronon::startup::cleanup",
                pid,
                "startup child already exited before cleanup"
            );
            return Ok(());
        }
        // ECHILD: the child was already reaped (e.g. by SpawnTraceSession::poll_event
        // calling waitpid). This is not an error.
        Err(ref err) if is_benign_child_cleanup_error(err) => {
            tracing::debug!(
                target: "chronon::startup::cleanup",
                pid,
                "startup child already reaped before cleanup"
            );
            return Ok(());
        }
        _ => {}
    }

    kill_descendants(pid);
    let mut cleanup_error = match child.kill() {
        Ok(()) => None,
        // ESRCH: process is already gone, not an error.
        Err(ref err) if is_benign_child_cleanup_error(err) => {
            tracing::debug!(
                target: "chronon::startup::cleanup",
                pid,
                "startup child already gone when attempting kill"
            );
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
        Ok(()) => tracing::debug!(
            target: "chronon::startup::cleanup",
            pid,
            "failed startup child cleanup finished"
        ),
        Err(err) => {
            tracing::debug!(
                target: "chronon::startup::cleanup",
                pid,
                error = %err,
                "failed startup child cleanup ended with errors"
            );
        }
    }
    result
}

fn cleanup_failed_spawn_startup_child(
    child: &mut Child,
    pid: i32,
    err: StartupError,
    context: StartupProbeContext<'_>,
) -> StartupResult<StartupTarget> {
    if matches!(err, StartupError::ProcessGone(_)) {
        // A wrapper that backgrounded Python and then exited (`python … &`
        // with no `wait`) hits this branch before the throttled child probe
        // had a chance to promote the Python child. Best-effort kill any
        // direct children we can still see — by the time we get here the
        // wrapper may already be reaped and its children reparented to init,
        // in which case this is a no-op.
        if context.forked_child_policy().should_follow() {
            tracing::debug!(
                target: "chronon::startup::cleanup",
                pid,
                "wrapper exited before child probe promoted; sweeping any remaining direct children before bailing"
            );
            kill_direct_children_best_effort(pid);
        } else {
            tracing::debug!(
                target: "chronon::startup::cleanup",
                pid,
                "spawn startup already observed target exit; skipping redundant child cleanup"
            );
        }
        return Err(err);
    }

    tracing::debug!(
        target: "chronon::startup::cleanup",
        pid,
        error = %err,
        "spawn startup probing failed; cleaning up child"
    );
    if context.forked_child_policy().should_follow() {
        // Only wrappers have grandchildren we need to mop up. For a bare
        // Python target, those "children" are subprocesses Python itself
        // launched and are not ours to kill.
        kill_direct_children_best_effort(pid);
    }
    match cleanup_failed_spawn_child_with_retries(
        child,
        FAILED_SPAWN_CLEANUP_MAX_RETRIES,
        FAILED_SPAWN_CLEANUP_RETRY_INTERVAL,
    ) {
        Ok(()) => {
            tracing::debug!(
                target: "chronon::startup::cleanup",
                pid,
                "failed startup child cleanup completed"
            );
            Err(err)
        }
        Err(cleanup_err) => {
            tracing::debug!(
                target: "chronon::startup::cleanup",
                pid,
                cleanup_error = %cleanup_err,
                "failed startup child cleanup also failed"
            );
            Err(err.with_cleanup(cleanup_err))
        }
    }
}

fn log_startup_exec_observation(pid: i32, attempt: usize) {
    let detected_kind = classify_process_executable(pid);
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

pub(super) fn is_benign_child_cleanup_error(err: &std::io::Error) -> bool {
    matches!(err.kind(), ErrorKind::InvalidInput | ErrorKind::NotFound)
        || matches!(err.raw_os_error(), Some(libc::ESRCH | libc::ECHILD))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::commands::run::RunOptions;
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
