//! [`StartupError`] and the diagnostic builders that turn it into a
//! [`CliDiagnostic`].

use std::time::Duration;

use chronon::error_messages::program_display_name;
use chronon_suspend::spawn_tracing::{SpawnTraceError, SpawnTraceWait};
use chronon_suspend::ProcessExit;

use crate::cli::output::{
    permission_error_diagnostic, source_error_diagnostic, CliDiagnostic,
    UnsupportedPythonRuntimeMessage,
};

use super::types::{detect_unsupported_python_runtime_from_executable, StartupProbeContext};

/// Error from startup probing.
#[derive(Debug, thiserror::Error)]
pub(in crate::cli::commands::run) enum StartupError {
    #[error("failed checking child status during startup: {source}")]
    ChildStatus {
        #[source]
        source: std::io::Error,
    },
    /// A specific startup step failed.
    #[error("{step} failed: {source}")]
    Operation {
        step: &'static str,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    #[error("startup invariant violated: {detail}")]
    Invariant { detail: &'static str },
    /// The target process exited before profiling could start.
    #[error("process {0} during startup")]
    ProcessGone(ProcessExit),
    /// A deadline expired while waiting for a startup event.
    #[error("timed out waiting for {}", wait.description())]
    TimedOut { wait: SpawnTraceWait },
    /// A direct user-facing diagnostic with a clear summary/fix.
    #[error("{detail}")]
    Direct {
        summary: String,
        detail: String,
        fix: String,
    },
    /// The OS denied access while probing the target process.
    #[error("{detail}")]
    PermissionDenied { summary: String, detail: String },
    /// The original startup error, plus a secondary error from child cleanup.
    #[error("{startup}; cleanup failed: {cleanup}")]
    Cleanup {
        #[source]
        startup: Box<StartupError>,
        cleanup: Box<dyn std::error::Error + Send + Sync>,
    },
    #[error("startup tracing failed: {0}")]
    Trace(#[source] SpawnTraceError),
    #[error("failed to discover children of process {root_pid}: {source}")]
    ChildDiscovery {
        root_pid: i32,
        #[source]
        source: chronon::Error,
    },
    #[error("failed to classify process {pid}: {source}")]
    Classification {
        pid: i32,
        #[source]
        source: chronon_process::startup::ExecutableClassificationError,
    },
}

impl PartialEq for StartupError {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::ChildStatus {
                    source: left_source,
                },
                Self::ChildStatus {
                    source: right_source,
                },
            ) => {
                left_source.kind() == right_source.kind()
                    && left_source.to_string() == right_source.to_string()
            }
            (
                Self::Operation {
                    step: left_step,
                    source: left_source,
                },
                Self::Operation {
                    step: right_step,
                    source: right_source,
                },
            ) => left_step == right_step && left_source.to_string() == right_source.to_string(),
            (Self::Invariant { detail: left }, Self::Invariant { detail: right }) => left == right,
            (Self::ProcessGone(left), Self::ProcessGone(right)) => left == right,
            (Self::TimedOut { wait: left }, Self::TimedOut { wait: right }) => left == right,
            (
                Self::Direct {
                    summary: left_summary,
                    detail: left_detail,
                    fix: left_fix,
                },
                Self::Direct {
                    summary: right_summary,
                    detail: right_detail,
                    fix: right_fix,
                },
            ) => {
                left_summary == right_summary
                    && left_detail == right_detail
                    && left_fix == right_fix
            }
            (
                Self::PermissionDenied {
                    summary: left_summary,
                    detail: left_detail,
                },
                Self::PermissionDenied {
                    summary: right_summary,
                    detail: right_detail,
                },
            ) => left_summary == right_summary && left_detail == right_detail,
            (
                Self::Cleanup {
                    startup: left_startup,
                    cleanup: left_cleanup,
                },
                Self::Cleanup {
                    startup: right_startup,
                    cleanup: right_cleanup,
                },
            ) => {
                left_startup == right_startup
                    && left_cleanup.to_string() == right_cleanup.to_string()
            }
            (Self::Trace(left), Self::Trace(right)) => left.to_string() == right.to_string(),
            (
                Self::ChildDiscovery {
                    root_pid: left_pid,
                    source: left_source,
                },
                Self::ChildDiscovery {
                    root_pid: right_pid,
                    source: right_source,
                },
            ) => left_pid == right_pid && left_source.to_string() == right_source.to_string(),
            (
                Self::Classification {
                    pid: left_pid,
                    source: left_source,
                },
                Self::Classification {
                    pid: right_pid,
                    source: right_source,
                },
            ) => left_pid == right_pid && left_source.to_string() == right_source.to_string(),
            _ => false,
        }
    }
}

impl StartupError {
    fn is_permission_denied(&self) -> bool {
        match self {
            Self::ChildStatus { source } => source.kind() == std::io::ErrorKind::PermissionDenied,
            Self::PermissionDenied { .. } => true,
            Self::Cleanup { startup, .. } => startup.is_permission_denied(),
            Self::ChildDiscovery { source, .. } => source.is_permission_denied(),
            Self::Classification { source, .. } => source.is_permission_denied(),
            _ => false,
        }
    }

    /// Create an [`Operation`](Self::Operation) error.
    pub(super) fn operation(
        step: &'static str,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self::Operation {
            step,
            source: Box::new(source),
        }
    }

    pub(super) fn invariant(detail: &'static str) -> Self {
        Self::Invariant { detail }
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
    pub(super) fn with_cleanup(
        self,
        cleanup: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self::Cleanup {
            startup: Box::new(self),
            cleanup: Box::new(cleanup),
        }
    }

    /// Return the child's exit status if this error observed one.
    pub(in crate::cli::commands::run) fn process_exit(&self) -> Option<ProcessExit> {
        match self {
            Self::ProcessGone(exit) => Some(*exit),
            Self::Cleanup { startup, .. } => startup.process_exit(),
            _ => None,
        }
    }
}

impl StartupError {
    pub(crate) fn into_diagnostic(self, command: &str, executable: &str) -> CliDiagnostic {
        let permission_denied = self.is_permission_denied();
        match self {
            Self::ChildStatus { source } => source_error_diagnostic(
                "Chronon couldn't check whether the spawned process was still running.",
                "",
                &source,
                permission_denied,
                "Retry the command. If this keeps happening, capture the full diagnostic and report it.",
            ),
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
                &chronon::Error::permission_denied(detail),
            ),
            Self::Operation { step, source } => source_error_diagnostic(
                "Chronon hit an operating-system error while preparing the spawned process for profiling.",
                format!("{step} failed"),
                source.as_ref(),
                permission_denied,
                "Retry the command. If this keeps happening, capture the full diagnostic and report it.",
            ),
            Self::Invariant { detail } => CliDiagnostic::error(
                "Chronon reached an invalid internal startup state.",
            )
            .cause(detail)
            .fix("Retry the command. If this keeps happening, capture the full diagnostic and report it."),
            Self::Trace(error) => source_error_diagnostic(
                "Chronon hit an operating-system error while tracing the spawned process.",
                "",
                &error,
                permission_denied,
                "Retry the command. If this keeps happening, capture the full diagnostic and report it.",
            ),
            Self::ChildDiscovery { root_pid, source } => source_error_diagnostic(
                "Chronon couldn't inspect the spawned process tree.",
                format!("Failed to discover children of process {root_pid}"),
                &source,
                permission_denied,
                "Retry the command. If this persists, check access to the target process tree.",
            ),
            Self::Classification { pid, source } => source_error_diagnostic(
                "Chronon couldn't classify the spawned process executable.",
                format!("Failed to classify process {pid}"),
                &source,
                permission_denied,
                "Check that the target executable is readable and is a valid native binary.",
            ),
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

pub(super) fn map_spawn_trace_error(error: SpawnTraceError) -> StartupError {
    match error {
        SpawnTraceError::TimedOut { wait } => StartupError::timed_out(wait),
        SpawnTraceError::ProcessGone(exit) => StartupError::process_gone(exit),
        error @ (SpawnTraceError::Operation { .. }
        | SpawnTraceError::Cleanup { .. }
        | SpawnTraceError::UnexpectedWaitStatus { .. }) => StartupError::Trace(error),
    }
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
    let permission_denied = error.is_permission_denied();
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
            &chronon::Error::permission_denied(detail),
        ),
        StartupError::Operation { step, source } => source_error_diagnostic(
            "Chronon hit an operating-system error while probing the target process for startup readiness.",
            format!("{step} failed"),
            source.as_ref(),
            permission_denied,
            "Retry the attach. If this keeps happening, capture the diagnostic and report it.",
        ),
        StartupError::Trace(error) => source_error_diagnostic(
            "Chronon hit an operating-system error while tracing the target during startup.",
            "",
            &error,
            permission_denied,
            "Retry the attach. If this keeps happening, capture the diagnostic and report it.",
        ),
        StartupError::Invariant { detail } => CliDiagnostic::error(
            "Chronon reached an invalid internal startup state.",
        )
        .cause(detail)
        .fix("Retry the attach. If this keeps happening, capture the diagnostic and report it."),
        StartupError::ChildDiscovery { root_pid, source } => source_error_diagnostic(
            "Chronon couldn't inspect the target process tree.",
            format!("Failed to discover children of process {root_pid}"),
            &source,
            permission_denied,
            "Retry the attach. If this persists, check access to the target process tree.",
        ),
        StartupError::Classification {
            pid: classified_pid,
            source,
        } => source_error_diagnostic(
            "Chronon couldn't classify the target process executable.",
            format!("Failed to classify process {classified_pid}"),
            &source,
            permission_denied,
            "Check that the process executable and memory mappings are readable.",
        ),
        StartupError::ChildStatus { source } => source_error_diagnostic(
            "Chronon couldn't check whether the target process was still running.",
            "",
            &source,
            permission_denied,
            format!(
                "Retry the attach to `{}`. If this keeps happening, capture the full diagnostic and report it.",
                program_display_name(executable)
            ),
        ),
        StartupError::Cleanup { startup, .. } => {
            attached_pid_startup_diagnostic(pid, executable, startup_timeout, *startup)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    fn classification_error(code: i32) -> StartupError {
        StartupError::Classification {
            pid: 123,
            source: chronon_process::startup::ExecutableClassificationError::ProcessMappings {
                pid: 123,
                source: std::io::Error::from_raw_os_error(code),
            },
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn startup_errors_preserve_typed_permission_category() {
        assert!(classification_error(libc::EACCES).is_permission_denied());
        assert!(StartupError::ChildStatus {
            source: std::io::Error::from_raw_os_error(libc::EPERM),
        }
        .is_permission_denied());
        assert!(StartupError::ChildDiscovery {
            root_pid: 123,
            source: chronon::Error::permission_denied("test"),
        }
        .is_permission_denied());
        assert!(!classification_error(libc::ENOENT).is_permission_denied());
        assert!(!StartupError::ChildStatus {
            source: std::io::Error::from_raw_os_error(libc::ENOENT),
        }
        .is_permission_denied());
    }
}
