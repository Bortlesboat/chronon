//! Typed failures from startup probing.

use chronon_suspend::spawn_tracing::{SpawnTraceError, SpawnTraceWait};
use chronon_suspend::ProcessExit;

use super::discovery::UnsupportedPythonRuntimeMessage;
use super::types::StartupProbeContext;

/// Error from startup probing.
#[derive(Debug, thiserror::Error)]
pub(crate) enum StartupError {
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
        source: chronon_python_engine::startup::ExecutableClassificationError,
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
    pub(crate) fn is_permission_denied(&self) -> bool {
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
    pub(crate) fn process_exit(&self) -> Option<ProcessExit> {
        match self {
            Self::ProcessGone(exit) => Some(*exit),
            Self::Cleanup { startup, .. } => startup.process_exit(),
            _ => None,
        }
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
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    fn classification_error(code: i32) -> StartupError {
        StartupError::Classification {
            pid: 123,
            source:
                chronon_python_engine::startup::ExecutableClassificationError::ProcessMappings {
                    pid: 123,
                    source: std::io::Error::from_raw_os_error(code),
                },
        }
    }

    #[test]
    fn startup_errors_preserve_typed_permission_category() {
        assert!(classification_error(libc::EACCES).is_permission_denied());
        assert!(StartupError::ChildStatus {
            source: std::io::Error::from_raw_os_error(libc::EPERM),
        }
        .is_permission_denied());
        assert!(StartupError::ChildDiscovery {
            root_pid: 123,
            source: chronon_process::Error::permission_denied("test").into(),
        }
        .is_permission_denied());
        assert!(!classification_error(libc::ENOENT).is_permission_denied());
        assert!(!StartupError::ChildStatus {
            source: std::io::Error::from_raw_os_error(libc::ENOENT),
        }
        .is_permission_denied());
    }
}
