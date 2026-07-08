//! Python exception mappings for chronon errors.

use pyo3::exceptions::{PyIOError, PyPermissionError, PyRuntimeError, PyValueError};
use pyo3::PyErr;
use std::error::Error as _;
use std::io;

#[derive(Debug, Clone, thiserror::Error)]
pub(crate) enum SamplingError {
    #[error("{message}")]
    PermissionDenied {
        message: String,
        #[source]
        source: std::sync::Arc<chronon::Error>,
    },
    #[error("{0}")]
    NotPython(String),
    #[error(transparent)]
    Api(std::sync::Arc<chronon::api::Error>),
    #[error("internal error: {0}")]
    Internal(#[source] std::sync::Arc<chronon::Error>),
    #[error("profile I/O error: {0}")]
    Profile(#[source] std::sync::Arc<chronon_formats::collectors::binary_format::Error>),
    #[error("system clock is before the Unix epoch: {0}")]
    Clock(#[source] std::sync::Arc<std::time::SystemTimeError>),
    #[error("Python {component} version {value} exceeds the binary profile format range")]
    PythonVersionOutOfRange { component: &'static str, value: u32 },
    #[error("sampling failed {attempts} consecutive times: {source}")]
    RepeatedSampleFailure {
        attempts: u32,
        #[source]
        source: std::sync::Arc<chronon::api::Error>,
    },
    #[error("profile thread panicked")]
    WorkerPanicked,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum SnapshotError {
    #[error("snapshot I/O failed: {0}")]
    Io(#[source] io::Error),
    #[error("snapshot profile write failed: {0}")]
    Profile(#[source] chronon_formats::collectors::binary_format::Error),
    #[error("profiling ended before snapshot could be written")]
    JobEnded,
    #[error("profiling thread exited before responding")]
    WorkerExited,
}

impl From<chronon_formats::collectors::binary_format::Error> for SamplingError {
    fn from(error: chronon_formats::collectors::binary_format::Error) -> Self {
        Self::Profile(std::sync::Arc::new(error))
    }
}

impl SnapshotError {
    pub(crate) fn into_pyerr(self) -> PyErr {
        match self {
            Self::Io(error) => PyIOError::new_err(error.to_string()),
            Self::Profile(error) => PyIOError::new_err(error.to_string()),
            Self::JobEnded => {
                PyRuntimeError::new_err("profiling ended before snapshot could be written")
            }
            Self::WorkerExited => {
                PyRuntimeError::new_err("profiling thread exited before responding")
            }
        }
    }
}

impl From<io::Error> for SnapshotError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<chronon_formats::collectors::binary_format::Error> for SnapshotError {
    fn from(error: chronon_formats::collectors::binary_format::Error) -> Self {
        Self::Profile(error)
    }
}

impl SamplingError {
    pub(crate) fn from_api(error: chronon::api::Error) -> Self {
        match error {
            chronon::api::Error::PermissionDenied { source } => Self::PermissionDenied {
                message: format_permission_denied(&source),
                source: std::sync::Arc::new(source),
            },
            chronon::api::Error::NotPython => {
                Self::NotPython(chronon::error_messages::not_python_message().to_string())
            }
            chronon::api::Error::Profile(error) => Self::Profile(std::sync::Arc::new(error)),
            chronon::api::Error::Internal(error) => Self::Internal(std::sync::Arc::new(error)),
            error => Self::Api(std::sync::Arc::new(error)),
        }
    }

    pub(crate) fn into_pyerr(self) -> PyErr {
        match self {
            Self::PermissionDenied { message, .. } => PyPermissionError::new_err(message),
            Self::NotPython(message) => PyValueError::new_err(message),
            Self::Profile(error) => PyIOError::new_err(error.to_string()),
            error @ (Self::Api(_)
            | Self::Internal(_)
            | Self::Clock(_)
            | Self::PythonVersionOutOfRange { .. }
            | Self::RepeatedSampleFailure { .. }
            | Self::WorkerPanicked) => PyRuntimeError::new_err(error.to_string()),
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

pub(crate) fn sampler_err_to_py(error: chronon::api::Error) -> PyErr {
    SamplingError::from_api(error).into_pyerr()
}

pub(crate) fn binary_err_to_py(error: chronon_formats::collectors::binary_format::Error) -> PyErr {
    PyIOError::new_err(format!("Profile I/O error: {error}"))
}

#[cfg(test)]
mod tests {
    use super::SamplingError;

    #[test]
    fn attach_errors_use_python_layer_wording() {
        let error = SamplingError::from_api(chronon::api::Error::Attach {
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
        let error = SamplingError::from_api(chronon::api::Error::Sample {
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
        let error = SamplingError::from_api(chronon::api::Error::NotPython);

        assert!(matches!(&error, SamplingError::NotPython(_)));
        assert!(error.to_string().contains("not a Python interpreter"));
    }

    #[test]
    fn internal_errors_do_not_use_cli_style_prose() {
        let error = SamplingError::from_api(chronon::api::Error::Internal(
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
        let error = SamplingError::from_api(chronon::api::Error::PermissionDenied { source });

        assert!(error
            .to_string()
            .contains("blocked ptrace on the process's own PID"));
    }
}
