//! Python exception mappings for chronon errors.

use chronon_formats::collectors::binary_format;
use pyo3::exceptions::{PyIOError, PyPermissionError, PyRuntimeError, PyValueError};
use pyo3::PyErr;
use std::error::Error as _;
use std::io;
use std::sync::Arc;

#[derive(Debug, Clone, thiserror::Error)]
pub(crate) enum SamplingError {
    #[error("{message}")]
    PermissionDenied {
        message: String,
        #[source]
        source: Arc<chronon::Error>,
    },
    #[error("{0}")]
    NotPython(String),
    #[error(transparent)]
    Api(Arc<chronon::api::Error>),
    #[error("internal error: {0}")]
    Internal(#[source] Arc<chronon::Error>),
    #[error("profile I/O error: {0}")]
    Profile(#[source] Arc<binary_format::Error>),
    #[error("system clock is before the Unix epoch: {0}")]
    Clock(#[source] Arc<std::time::SystemTimeError>),
    #[error("Python {component} version {value} exceeds the binary profile format range")]
    PythonVersionOutOfRange { component: &'static str, value: u32 },
    #[error("sampling failed {attempts} consecutive times: {source}")]
    RepeatedSampleFailure {
        attempts: u32,
        #[source]
        source: Arc<chronon::api::Error>,
    },
    #[error("profile thread panicked")]
    WorkerPanicked,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum SnapshotError {
    #[error("snapshot I/O failed: {0}")]
    Io(#[source] io::Error),
    #[error("snapshot profile write failed: {0}")]
    Profile(#[source] binary_format::Error),
    #[error("profiling ended before snapshot could be written")]
    JobEnded,
    #[error("profiling thread exited before responding")]
    WorkerExited,
}

/// `binary_format::Error` is foreign, so reader code carries it in this newtype to
/// get a `PyErr` conversion.
pub(crate) struct ProfileError(binary_format::Error);

impl From<binary_format::Error> for ProfileError {
    fn from(error: binary_format::Error) -> Self {
        Self(error)
    }
}

impl From<ProfileError> for PyErr {
    fn from(error: ProfileError) -> Self {
        PyIOError::new_err(format!("Profile I/O error: {}", error.0))
    }
}

impl From<binary_format::Error> for SamplingError {
    fn from(error: binary_format::Error) -> Self {
        Self::Profile(Arc::new(error))
    }
}

impl From<io::Error> for SnapshotError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<binary_format::Error> for SnapshotError {
    fn from(error: binary_format::Error) -> Self {
        Self::Profile(error)
    }
}

impl From<SnapshotError> for PyErr {
    fn from(error: SnapshotError) -> Self {
        match error {
            SnapshotError::Io(error) => PyIOError::new_err(error.to_string()),
            SnapshotError::Profile(error) => PyIOError::new_err(error.to_string()),
            SnapshotError::JobEnded => {
                PyRuntimeError::new_err("profiling ended before snapshot could be written")
            }
            SnapshotError::WorkerExited => {
                PyRuntimeError::new_err("profiling thread exited before responding")
            }
        }
    }
}

impl From<chronon::api::Error> for SamplingError {
    fn from(error: chronon::api::Error) -> Self {
        match error {
            chronon::api::Error::PermissionDenied { source } => Self::PermissionDenied {
                message: format_permission_denied(&source),
                source: std::sync::Arc::new(source),
            },
            chronon::api::Error::NotPython => {
                Self::NotPython(chronon::error_messages::not_python_message().to_string())
            }
            chronon::api::Error::Profile(error) => Self::Profile(Arc::new(error)),
            chronon::api::Error::Internal(error) => Self::Internal(Arc::new(error)),
            error => Self::Api(Arc::new(error)),
        }
    }
}

fn format_permission_denied(source: &chronon::Error) -> String {
    let mut detail = source.to_string();
    let mut current = source.source();
    while let Some(error) = current {
        detail.push('\n');
        detail.push_str(&error.to_string());
        current = error.source();
    }
    chronon::error_messages::format_permission_denied(&detail)
}

impl From<SamplingError> for PyErr {
    fn from(error: SamplingError) -> Self {
        match error {
            SamplingError::PermissionDenied { message, .. } => PyPermissionError::new_err(message),
            SamplingError::NotPython(message) => PyValueError::new_err(message),
            SamplingError::Profile(error) => PyIOError::new_err(error.to_string()),
            error @ (SamplingError::Api(_)
            | SamplingError::Internal(_)
            | SamplingError::Clock(_)
            | SamplingError::PythonVersionOutOfRange { .. }
            | SamplingError::RepeatedSampleFailure { .. }
            | SamplingError::WorkerPanicked) => PyRuntimeError::new_err(error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::SamplingError;

    #[test]
    fn attach_errors_use_python_layer_wording() {
        let error = SamplingError::from(chronon::api::Error::Attach {
            source: chronon::Error::InvalidData("process vanished".to_string()),
        });

        assert!(matches!(&error, SamplingError::Api(_)));
        assert_eq!(
            error.to_string(),
            "failed to attach to target process: Invalid data: process vanished"
        );
    }

    #[test]
    fn sample_errors_use_python_layer_wording() {
        let error = SamplingError::from(chronon::api::Error::Sample {
            source: chronon::Error::InvalidData("thread list corrupted".to_string()),
            kind: None,
        });

        assert!(matches!(&error, SamplingError::Api(_)));
        assert_eq!(
            error.to_string(),
            "failed to collect sample: Invalid data: thread list corrupted"
        );
    }

    #[test]
    fn not_python_errors_stay_structured() {
        let error = SamplingError::from(chronon::api::Error::NotPython);

        assert!(matches!(&error, SamplingError::NotPython(_)));
        assert!(error.to_string().contains("not a Python interpreter"));
    }

    #[test]
    fn internal_errors_do_not_use_cli_style_prose() {
        let error = SamplingError::from(chronon::api::Error::Internal(
            chronon::Error::InvalidData("bad unwind".to_string()),
        ));

        assert!(matches!(&error, SamplingError::Internal(_)));
        assert_eq!(
            error.to_string(),
            "internal error: Invalid data: bad unwind"
        );
    }

    #[test]
    fn permission_wording_uses_the_full_error_chain() {
        let source = chronon::Error::PermissionDenied(
            "cannot ptrace own process (pid 1): a process cannot ptrace itself".to_string(),
        )
        .with_context("failed to initialize process controller for pid 1");
        let error = SamplingError::from(chronon::api::Error::PermissionDenied { source });

        assert!(error
            .to_string()
            .contains("blocked ptrace on the process's own PID"));
    }
}
