//! Error types for the public sampling API.

/// Errors that can occur during sampling.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Failed to attach to the process.
    #[error("failed to attach to target process: {source}")]
    Attach { source: chronon_unwind::Error },
    /// Target process is not a Python process.
    #[error(
        "The target process is not a Python interpreter. Chronon's default mode reads Python stack frames, so it only works once a Python runtime is present. Enable native profiling to profile non-Python code instead."
    )]
    NotPython,
    /// Sampling failed.
    #[error("failed to collect sample: {source}")]
    Sample { source: chronon_unwind::Error },
    /// Permission denied (with details about what failed).
    #[error("permission denied: {source}")]
    PermissionDenied { source: chronon_unwind::Error },
    /// Internal error (wraps the detailed error).
    #[error(transparent)]
    Internal(chronon_unwind::Error),
}

impl Error {
    /// Check if this error indicates a permission problem.
    #[must_use]
    pub fn is_permission_denied(&self) -> bool {
        matches!(self, Error::PermissionDenied { .. })
    }

    /// Check if this sample failure is transient enough to retry immediately.
    #[must_use]
    pub fn is_retryable_live_sample_failure(&self) -> bool {
        matches!(
            self,
            Error::Sample { source } if source.is_native_python_merge_alignment_failed()
        )
    }
}

impl From<chronon_unwind::Error> for Error {
    fn from(e: chronon_unwind::Error) -> Self {
        if e.is_not_python() {
            return Error::NotPython;
        }
        if e.is_permission_denied() {
            return Error::PermissionDenied { source: e };
        }
        Error::Internal(e)
    }
}

#[inline]
pub(super) fn map_attach_error(err: chronon_unwind::Error) -> Error {
    if err.is_permission_denied() {
        Error::PermissionDenied { source: err }
    } else {
        Error::Attach { source: err }
    }
}

#[inline]
pub(super) fn map_sample_error(err: chronon_unwind::Error) -> Error {
    if err.is_permission_denied() {
        return Error::PermissionDenied { source: err };
    }

    Error::Sample { source: err }
}

/// Result type for sampling operations.
pub(crate) type Result<T> = std::result::Result<T, Error>;
