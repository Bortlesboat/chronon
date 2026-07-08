//! Error types for the public sampling API.

/// Errors that can occur during sampling.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The requested sampler configuration is invalid.
    #[error("invalid sampler configuration: {0}")]
    InvalidConfiguration(&'static str),
    /// Failed to attach to the process.
    #[error("failed to attach to target process: {source}")]
    Attach { source: chronon_unwind::Error },
    /// Target process is not a Python process.
    #[error("{}", crate::error_messages::not_python_message())]
    NotPython,
    /// Sampling failed.
    #[error("failed to collect sample: {source}")]
    Sample {
        source: chronon_unwind::Error,
        kind: Option<SampleFailureKind>,
    },
    /// Permission denied (with details about what failed).
    #[error("permission denied: {source}")]
    PermissionDenied { source: chronon_unwind::Error },
    /// Internal error (wraps the detailed error).
    #[error(transparent)]
    Internal(chronon_unwind::Error),
    /// Binary profile writing failed.
    #[error("failed to write profile: {0}")]
    Profile(#[source] chronon_formats::collectors::binary_format::Error),
}

impl Error {
    /// Check if this error indicates a permission problem.
    #[must_use]
    pub fn is_permission_denied(&self) -> bool {
        matches!(self, Error::PermissionDenied { .. })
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

    let kind = if err.is_native_python_merge_alignment_failed() {
        Some(SampleFailureKind::NativePythonMergeAlignment)
    } else {
        None
    };

    Error::Sample { source: err, kind }
}

/// Result type for sampling operations.
pub type Result<T> = std::result::Result<T, Error>;
