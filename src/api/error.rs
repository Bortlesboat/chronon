//! Error types for the public sampling API.

use std::fmt;

/// Errors that can occur during sampling.
#[derive(Debug)]
pub enum Error {
    /// Failed to attach to the process.
    Attach(String),
    /// Target process is not a Python process.
    NotPython,
    /// Sampling failed.
    Sample {
        message: String,
        kind: Option<SampleFailureKind>,
    },
    /// Permission denied (with details about what failed).
    PermissionDenied(String),
    /// Internal error (wraps the detailed error).
    Internal(chronon_unwind::Error),
}

impl Error {
    /// Check if this error indicates a permission problem.
    #[must_use]
    pub fn is_permission_denied(&self) -> bool {
        matches!(self, Error::PermissionDenied(_))
    }

    /// Return the structured sample failure kind, if this was a sample error.
    #[must_use]
    pub fn sample_failure_kind(&self) -> Option<SampleFailureKind> {
        match self {
            Error::Sample { kind, .. } => *kind,
            _ => None,
        }
    }

    /// Check if this sample failure is transient enough to retry immediately.
    #[must_use]
    pub fn is_retryable_live_sample_failure(&self) -> bool {
        matches!(
            self.sample_failure_kind(),
            Some(SampleFailureKind::NativePythonMergeAlignment)
        )
    }
}

/// Structured sample failure kinds preserved across the public API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleFailureKind {
    /// Native and Python stacks could not be aligned for a single sample.
    NativePythonMergeAlignment,
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Internal(e) => Some(e),
            _ => None,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Attach(msg) => write!(f, "failed to attach to target process: {msg}"),
            Error::NotPython => f.write_str(crate::error_messages::not_python_message()),
            Error::Sample { message, .. } => write!(f, "failed to collect sample: {message}"),
            Error::PermissionDenied(msg) => write!(f, "permission denied: {msg}"),
            Error::Internal(e) => write!(f, "{e}"),
        }
    }
}

impl From<chronon_unwind::Error> for Error {
    fn from(e: chronon_unwind::Error) -> Self {
        if e.is_not_python() {
            return Error::NotPython;
        }
        if e.is_permission_denied() {
            return Error::PermissionDenied(e.to_string());
        }
        Error::Internal(e)
    }
}

/// Map a low-level unwind error to an API error, routing permission-denied
/// errors to their dedicated variant and everything else to `fallback`.
#[inline]
fn map_unwind_error(err: chronon_unwind::Error, fallback: fn(String) -> Error) -> Error {
    if err.is_permission_denied() {
        return Error::PermissionDenied(err.to_string());
    }
    fallback(err.to_string())
}

#[inline]
pub(super) fn map_attach_error(err: chronon_unwind::Error) -> Error {
    map_unwind_error(err, Error::Attach)
}

#[inline]
pub(super) fn map_sample_error(err: chronon_unwind::Error) -> Error {
    if err.is_permission_denied() {
        return Error::PermissionDenied(err.to_string());
    }

    let kind = if err.is_native_python_merge_alignment_failed() {
        Some(SampleFailureKind::NativePythonMergeAlignment)
    } else {
        None
    };

    Error::Sample {
        message: err.to_string(),
        kind,
    }
}

/// Result type for sampling operations.
pub type Result<T> = std::result::Result<T, Error>;
