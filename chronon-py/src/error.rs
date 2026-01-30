//! Python exception mappings for chronon errors.

use pyo3::exceptions::{PyIOError, PyPermissionError, PyRuntimeError, PyValueError};
use pyo3::PyErr;

/// Convert `chronon::api::Error` to Python exception.
pub fn sampler_err_to_py(err: chronon::api::Error) -> PyErr {
    match err {
        chronon::api::Error::PermissionDenied => PyPermissionError::new_err(
            "Permission denied - try running with elevated privileges or check ptrace_scope",
        ),
        chronon::api::Error::NotPython => {
            PyValueError::new_err("Target process is not a Python process")
        }
        chronon::api::Error::Attach(msg) => {
            PyRuntimeError::new_err(format!("Failed to attach to process: {msg}"))
        }
        chronon::api::Error::Sample(msg) => {
            PyRuntimeError::new_err(format!("Sampling failed: {msg}"))
        }
        chronon::api::Error::Internal(e) => PyRuntimeError::new_err(format!("Internal error: {e}")),
    }
}

/// Convert binary format errors to Python exception.
pub fn binary_err_to_py(err: &chronon_formats::collectors::binary_format::Error) -> PyErr {
    PyIOError::new_err(format!("Profile I/O error: {err}"))
}
