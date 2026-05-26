//! [`StartupError`] and the diagnostic builders that turn it into a
//! [`CliDiagnostic`].

use std::fmt;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;
use std::time::Duration;

use chronon::error_messages::program_display_name;
use chronon_suspend::spawn_tracing::{ProcessExit, SpawnTraceError, SpawnTraceWait};

use crate::cli::output::{
    permission_error_diagnostic, CliDiagnostic, UnsupportedPythonRuntimeMessage,
};

use super::types::{detect_unsupported_python_runtime_from_executable, StartupProbeContext};

/// Error from startup probing.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StartupError {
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
    /// The OS denied access while probing the target process.
    PermissionDenied { summary: String, detail: String },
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

    /// Create a permission-denied startup error.
    pub(super) fn permission_denied(summary: impl Into<String>, detail: impl Into<String>) -> Self {
        Self::PermissionDenied {
            summary: summary.into(),
            detail: detail.into(),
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
            Self::PermissionDenied { detail, .. } => f.write_str(detail),
            Self::Cleanup { startup, cleanup } => {
                write!(f, "{startup}; cleanup failed: {cleanup}")
            }
        }
    }
}

impl std::error::Error for StartupError {}

impl StartupError {
    pub(crate) fn into_diagnostic(self, command: &str, executable: &str) -> CliDiagnostic {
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
            Self::PermissionDenied { summary, detail } => permission_error_diagnostic(
                CliDiagnostic::error(summary),
                &chronon::Error::PermissionDenied(detail),
            ),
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

pub(super) fn exit_status_to_process_exit(status: ExitStatus) -> ProcessExit {
    if let Some(code) = status.code() {
        return ProcessExit::Exited(code);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Some(signal) = status.signal() {
        return ProcessExit::Signaled(signal);
    }

    ProcessExit::Disappeared
}

pub(super) fn map_spawn_trace_error(error: SpawnTraceError) -> StartupError {
    match error {
        SpawnTraceError::Operation { step, detail } => StartupError::operation(step, detail),
        SpawnTraceError::TimedOut { wait } => StartupError::timed_out(wait),
    }
}

pub(super) fn is_initial_attach_timeout(err: &StartupError) -> bool {
    matches!(
        err,
        StartupError::TimedOut {
            wait: SpawnTraceWait::InitialTraceStop
        }
    )
}

pub(super) fn multiple_python_children_error(
    context: StartupProbeContext<'_>,
    pids: &[i32],
) -> StartupError {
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

pub(super) fn attached_pid_startup_diagnostic(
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
        StartupError::PermissionDenied { summary, detail } => permission_error_diagnostic(
            CliDiagnostic::error(summary),
            &chronon::Error::PermissionDenied(detail),
        ),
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
