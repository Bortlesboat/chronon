//! Python exception mappings for chronon errors.

use chronon_formats::collectors::binary_format;
use pyo3::exceptions::{PyIOError, PyPermissionError, PyRuntimeError, PyValueError};
use pyo3::PyErr;
use std::io;
use std::sync::Arc;

fn permission_denied_message(error: &chronon::Error) -> String {
    if error.is_self_ptrace_denied() {
        return concat!(
            "Chronon blocked ptrace on the process's own PID. ",
            "Linux does not allow a process to ptrace its own threads. ",
            "Use native=True only when profiling a different process."
        )
        .to_string();
    }

    let error_text = error.to_string();
    let detail = error_text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    #[cfg(target_os = "linux")]
    let help = "Retry with elevated privileges (`sudo -E`), or grant CAP_SYS_PTRACE to the binary.";
    #[cfg(target_os = "macos")]
    let help =
        "Retry with elevated privileges (`sudo -E`). Apple's system Python cannot be profiled.";
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let help = "Retry with elevated privileges (`sudo -E`), or adjust the OS policy that controls process tracing.";
    if detail.is_empty() {
        format!("Chronon does not have permission to access the target process. {help}")
    } else {
        format!("Chronon does not have permission to access the target process ({detail}). {help}")
    }
}

/// Failures returned by live and background sampling.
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
    Api(Arc<chronon::SamplerError>),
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
        source: Arc<chronon::SamplerError>,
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

impl From<chronon::SamplerError> for SamplingError {
    fn from(error: chronon::SamplerError) -> Self {
        match error {
            chronon::SamplerError::PermissionDenied { source } => Self::PermissionDenied {
                message: permission_denied_message(&source),
                source: Arc::new(source),
            },
            error @ chronon::SamplerError::NotPython => Self::NotPython(error.to_string()),
            chronon::SamplerError::Internal(error) => Self::Internal(Arc::new(error)),
            error => Self::Api(Arc::new(error)),
        }
    }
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

impl From<chronon::capture::run::sampling::SamplingError> for SamplingError {
    fn from(error: chronon::capture::run::sampling::SamplingError) -> Self {
        use chronon::capture::run::sampling::{ProbeError, SamplingError as E};
        match error {
            E::Probe(error) => match *error {
                ProbeError::Liveness(error) => Self::Internal(Arc::new(error.into())),
                ProbeError::PermissionDenied(error) => error.into(),
                ProbeError::RepeatedFailure { attempts, source } => Self::RepeatedSampleFailure {
                    attempts,
                    source: Arc::new(source),
                },
            },
            error => Self::Internal(Arc::new(chronon::Error::InvalidData(error.to_string()))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::SamplingError;

    #[test]
    fn attach_errors_use_python_layer_wording() {
        let error = SamplingError::from(chronon::SamplerError::Attach {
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
        let error = SamplingError::from(chronon::SamplerError::Sample {
            source: chronon::Error::InvalidData("thread list corrupted".to_string()),
        });

        assert!(matches!(&error, SamplingError::Api(_)));
        assert_eq!(
            error.to_string(),
            "failed to collect sample: Invalid data: thread list corrupted"
        );
    }

    #[test]
    fn not_python_errors_stay_structured() {
        let error = SamplingError::from(chronon::SamplerError::NotPython);

        assert!(matches!(&error, SamplingError::NotPython(_)));
        assert_eq!(
            error.to_string(),
            concat!(
                "The target process is not a Python interpreter. ",
                "Chronon's default mode reads Python stack frames, so it only works once a Python runtime is present. ",
                "Enable native profiling to profile non-Python code instead."
            )
        );
        pyo3::Python::initialize();
        pyo3::Python::attach(|py| {
            let error = pyo3::PyErr::from(error);
            assert!(error.is_instance_of::<pyo3::exceptions::PyValueError>(py));
        });
    }

    #[test]
    fn internal_errors_do_not_use_cli_style_prose() {
        let error = SamplingError::from(chronon::SamplerError::Internal(
            chronon::Error::InvalidData("bad unwind".to_string()),
        ));

        assert!(matches!(&error, SamplingError::Internal(_)));
        assert_eq!(
            error.to_string(),
            "internal error: Invalid data: bad unwind"
        );
    }

    #[test]
    fn self_ptrace_wording_survives_context_wrapping() {
        let source = chronon_process::Error::PermissionDenied {
            cause: chronon_process::PermissionDeniedCause::SelfPtrace,
            detail: "cannot ptrace own process (pid 1): a process cannot ptrace itself".to_string(),
        }
        .with_context("failed to initialize process controller for pid 1")
        .into();
        let error = SamplingError::from(chronon::SamplerError::PermissionDenied { source });

        assert!(error
            .to_string()
            .contains("blocked ptrace on the process's own PID"));
    }
}
