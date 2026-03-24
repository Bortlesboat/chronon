//! Python exception mappings for chronon errors.

use pyo3::exceptions::{PyIOError, PyPermissionError, PyRuntimeError, PyValueError};
use pyo3::PyErr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SamplerErrorKind {
    PermissionDenied,
    NotPython,
    Runtime,
}

#[must_use]
pub(crate) fn classify_sampler_err(err: &chronon::api::Error) -> (SamplerErrorKind, String) {
    match err {
        chronon::api::Error::PermissionDenied(msg) => (
            SamplerErrorKind::PermissionDenied,
            chronon::error_messages::format_permission_denied(msg),
        ),
        chronon::api::Error::NotPython => (
            SamplerErrorKind::NotPython,
            chronon::error_messages::not_python_message().to_string(),
        ),
        chronon::api::Error::Attach(msg) => (
            SamplerErrorKind::Runtime,
            format!("failed to attach to target process: {msg}"),
        ),
        chronon::api::Error::Sample { message, .. } => (
            SamplerErrorKind::Runtime,
            format!("failed to collect sample: {message}"),
        ),
        chronon::api::Error::Internal(err) => {
            (SamplerErrorKind::Runtime, format!("internal error: {err}"))
        }
    }
}

/// Convert `chronon::api::Error` to Python exception.
pub fn sampler_err_to_py(err: chronon::api::Error) -> PyErr {
    let (kind, message) = classify_sampler_err(&err);
    match kind {
        SamplerErrorKind::PermissionDenied => PyPermissionError::new_err(message),
        SamplerErrorKind::NotPython => PyValueError::new_err(message),
        SamplerErrorKind::Runtime => PyRuntimeError::new_err(message),
    }
}

/// Convert binary format errors to Python exception.
pub fn binary_err_to_py(err: chronon_formats::collectors::binary_format::Error) -> PyErr {
    PyIOError::new_err(format!("Profile I/O error: {err}"))
}

#[cfg(test)]
mod tests {
    use super::{classify_sampler_err, SamplerErrorKind};

    #[test]
    fn attach_errors_use_python_layer_wording() {
        let (kind, message) =
            classify_sampler_err(&chronon::api::Error::Attach("process vanished".to_string()));

        assert_eq!(kind, SamplerErrorKind::Runtime);
        assert_eq!(
            message,
            "failed to attach to target process: process vanished"
        );
    }

    #[test]
    fn sample_errors_use_python_layer_wording() {
        let (kind, message) = classify_sampler_err(&chronon::api::Error::Sample {
            message: "thread list corrupted".to_string(),
            kind: None,
        });

        assert_eq!(kind, SamplerErrorKind::Runtime);
        assert_eq!(message, "failed to collect sample: thread list corrupted");
    }

    #[test]
    fn not_python_errors_stay_structured() {
        let (kind, message) = classify_sampler_err(&chronon::api::Error::NotPython);

        assert_eq!(kind, SamplerErrorKind::NotPython);
        assert!(message.contains("not a Python interpreter"));
    }

    #[test]
    fn internal_errors_do_not_use_cli_style_prose() {
        let (kind, message) = classify_sampler_err(&chronon::api::Error::Internal(
            chronon::Error::RuntimeError("bad unwind".to_string()),
        ));

        assert_eq!(kind, SamplerErrorKind::Runtime);
        assert_eq!(message, "internal error: Runtime error: bad unwind");
    }
}
