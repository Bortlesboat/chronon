//! Typed failures from startup probing.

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
    /// The target process exited before profiling could start.
    #[error("process {0} during startup")]
    ProcessGone(ProcessExit),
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

impl StartupError {
    pub(crate) fn is_permission_denied(&self) -> bool {
        match self {
            Self::PermissionDenied { .. } => true,
            Self::Cleanup { startup, .. } => startup.is_permission_denied(),
            _ => chronon_process::is_permission_denied(self),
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

    /// Create a [`ProcessGone`](Self::ProcessGone) error.
    pub(super) fn process_gone(exit: ProcessExit) -> Self {
        Self::ProcessGone(exit)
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

        let cleanup = StartupError::permission_denied("permission denied", "test")
            .with_cleanup(std::io::Error::other("detach failed"));
        assert!(cleanup.is_permission_denied());
    }
}
