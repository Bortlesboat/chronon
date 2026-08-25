use std::error::Error as StdError;
use std::fmt;

use chronon_native_engine::NativeFramehopErrorKind;
use tracing_error::SpanTrace;

/// Concrete reasons why native/Python stack merge alignment failed.
#[derive(Debug, thiserror::Error)]
pub enum MergeAlignmentCause {
    #[error("too many Python frame groups ({python_groups}) for entry frames ({entry_frames})")]
    TooManyPythonGroups {
        python_groups: usize,
        entry_frames: usize,
    },
    #[error("too few Python frame groups ({python_groups}) for entry frames ({entry_frames})")]
    TooFewPythonGroups {
        python_groups: usize,
        entry_frames: usize,
    },
    #[error("entry frame 0x{address:x} is outside the captured native stack")]
    UnmappedEntryFrame { address: usize },
    #[error("native framehop stopped the unwind before merge alignment")]
    NativeFramehop(#[source] NativeFramehopErrorKind),
    #[error("native stack preparation failed before merge alignment")]
    NativeStackPreparationFailed,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Process(#[from] chronon_process::Error),
    #[error(transparent)]
    Suspend(#[from] chronon_suspend::Error),
    #[error(transparent)]
    Python(#[from] chronon_python_engine::Error),

    #[error("invalid CPython debug offsets cookie")]
    InvalidDebugOffsetsCookie,
    #[error("native capture is disabled")]
    NativeCaptureDisabled,
    #[error("native unwinder is unavailable")]
    NativeUnwinderUnavailable,
    #[error("statistics collection is disabled")]
    StatisticsCollectionDisabled,
    #[error("operation requires a core file process")]
    CoreFileRequired,
    #[error("core file contains no thread states")]
    CoreFileHasNoThreadStates,
    #[error("main-thread selection is unsupported for Python {version}")]
    MainThreadSelectionUnsupported { version: String },
    #[error("thread state 0x{tstate:x} is not stopped for blocking capture")]
    BlockingThreadNotStopped { tstate: usize },
    #[error("native unwind failed")]
    NativeUnwind {
        source: Box<dyn StdError + Send + Sync>,
    },
    #[error("invalid Python {structure}")]
    InvalidPythonStructure {
        structure: &'static str,
        source: Box<dyn StdError + Send + Sync>,
    },
    #[error("Native/Python stack merge alignment failed")]
    NativePythonMergeAlignmentFailed { source: MergeAlignmentCause },
    #[error("Invalid data: {0}")]
    InvalidData(String),
    #[error("integer overflow in {0}")]
    IntegerOverflow(&'static str),
    #[error("Not a Python process: {0}")]
    NotPython(String),
    #[error("Unsupported CPython {major}.{minor} debug-offset layout")]
    UnsupportedPythonVersion { major: u32, minor: u32 },
    #[error("Python {component} version {value} exceeds the supported range")]
    PythonVersionComponentOutOfRange { component: &'static str, value: u32 },
    #[error("{context}{}", SpanTraceSuffix(span_trace))]
    WithContext {
        context: String,
        source: Box<dyn StdError + Send + Sync>,
        span_trace: SpanTrace,
    },
}

pub type Result<T> = std::result::Result<T, Error>;

pub trait ErrorContext<T> {
    fn context<C: Into<String>>(self, context: C) -> Result<T>;
    fn with_context<C: Into<String>, F: FnOnce() -> C>(self, f: F) -> Result<T>;
}

impl<T, E> ErrorContext<T> for std::result::Result<T, E>
where
    E: Into<Error>,
{
    fn context<C: Into<String>>(self, context: C) -> Result<T> {
        self.map_err(|error| error.into().with_context(context))
    }

    fn with_context<C: Into<String>, F: FnOnce() -> C>(self, f: F) -> Result<T> {
        self.map_err(|error| error.into().with_context(f()))
    }
}

impl Error {
    #[must_use]
    pub fn with_context(self, context: impl Into<String>) -> Self {
        Self::WithContext {
            context: context.into(),
            source: Box::new(self),
            span_trace: SpanTrace::capture(),
        }
    }

    #[must_use]
    pub fn native_python_merge_alignment_failed(source: MergeAlignmentCause) -> Self {
        Self::NativePythonMergeAlignmentFailed { source }
    }

    #[must_use]
    pub fn is_process_gone(&self) -> bool {
        walk_chain(self).any(|error| {
            error
                .downcast_ref::<Self>()
                .is_some_and(|error| match error {
                    Self::Process(source) => source.is_process_gone(),
                    Self::Suspend(chronon_suspend::Error::Process(source)) => {
                        source.is_process_gone()
                    }
                    Self::Suspend(chronon_suspend::Error::ThreadNotFound { .. }) => true,
                    Self::Python(source) => source.is_process_gone(),
                    _ => false,
                })
                || error
                    .downcast_ref::<chronon_process::Error>()
                    .is_some_and(chronon_process::Error::is_process_gone)
                || error
                    .downcast_ref::<chronon_suspend::Error>()
                    .is_some_and(|error| {
                        matches!(error, chronon_suspend::Error::ThreadNotFound { .. })
                    })
                || error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.raw_os_error() == Some(libc::ESRCH))
        })
    }

    #[must_use]
    pub fn is_permission_denied(&self) -> bool {
        walk_chain(self).any(|error| {
            error
                .downcast_ref::<Self>()
                .is_some_and(|error| match error {
                    Self::Process(source) => source.is_permission_denied(),
                    Self::Suspend(chronon_suspend::Error::Process(source)) => {
                        source.is_permission_denied()
                    }
                    Self::Python(source) => source.is_permission_denied(),
                    _ => false,
                })
                || error
                    .downcast_ref::<chronon_process::Error>()
                    .is_some_and(chronon_process::Error::is_permission_denied)
                || error
                    .downcast_ref::<chronon_native_engine::Error>()
                    .is_some_and(chronon_native_engine::Error::is_permission_denied)
                || error
                    .downcast_ref::<chronon_python_engine::Error>()
                    .is_some_and(chronon_python_engine::Error::is_permission_denied)
                || error.downcast_ref::<std::io::Error>().is_some_and(|error| {
                    matches!(error.raw_os_error(), Some(libc::EPERM | libc::EACCES))
                })
        })
    }

    #[must_use]
    pub fn is_self_ptrace_denied(&self) -> bool {
        walk_chain(self).any(|error| {
            error
                .downcast_ref::<Self>()
                .is_some_and(|error| match error {
                    Self::Process(source) => source.is_self_ptrace_denied(),
                    Self::Suspend(chronon_suspend::Error::Process(source)) => {
                        source.is_self_ptrace_denied()
                    }
                    Self::Python(chronon_python_engine::Error::Process(source)) => {
                        source.is_self_ptrace_denied()
                    }
                    _ => false,
                })
                || error
                    .downcast_ref::<chronon_process::Error>()
                    .is_some_and(chronon_process::Error::is_self_ptrace_denied)
        })
    }

    pub fn os_error_code(&self) -> Option<i32> {
        walk_chain(self).find_map(|error| {
            error
                .downcast_ref::<Self>()
                .and_then(|error| match error {
                    Self::Process(source) => source.os_error_code(),
                    Self::Suspend(source) => source.os_error_code(),
                    Self::Python(source) => source.os_error_code(),
                    _ => None,
                })
                .or_else(|| {
                    error
                        .downcast_ref::<chronon_process::Error>()
                        .and_then(chronon_process::Error::os_error_code)
                })
                .or_else(|| {
                    error
                        .downcast_ref::<chronon_native_engine::Error>()
                        .and_then(chronon_native_engine::Error::os_error_code)
                })
                .or_else(|| {
                    error
                        .downcast_ref::<std::io::Error>()
                        .and_then(std::io::Error::raw_os_error)
                })
        })
    }

    #[must_use]
    pub fn is_native_python_merge_alignment_failed(&self) -> bool {
        walk_chain(self).any(|error| {
            error.is::<Self>()
                && error.downcast_ref::<Self>().is_some_and(|error| {
                    matches!(error, Self::NativePythonMergeAlignmentFailed { .. })
                })
        })
    }

    #[must_use]
    pub fn is_not_python(&self) -> bool {
        walk_chain(self).any(|error| {
            error
                .downcast_ref::<Self>()
                .is_some_and(|error| match error {
                    Self::NotPython(_) => true,
                    Self::Python(source) => source.is_not_python(),
                    _ => false,
                })
                || error
                    .downcast_ref::<chronon_python_engine::Error>()
                    .is_some_and(chronon_python_engine::Error::is_not_python)
        })
    }

    #[must_use]
    pub fn unsupported_python_version(&self) -> Option<(u32, u32)> {
        walk_chain(self).find_map(|error| {
            if let Some(Self::UnsupportedPythonVersion { major, minor }) = error.downcast_ref() {
                Some((*major, *minor))
            } else {
                None
            }
        })
    }
}

struct SpanTraceSuffix<'a>(&'a SpanTrace);

impl fmt::Display for SpanTraceSuffix<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.status() == tracing_error::SpanTraceStatus::CAPTURED {
            write!(f, "\n\nSpan Trace:\n{}", self.0)?;
        }
        Ok(())
    }
}

fn walk_chain<'a>(error: &'a (dyn StdError + 'static)) -> ErrorChain<'a> {
    ErrorChain(Some(error))
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        chronon_process::Error::Io(error).into()
    }
}

struct ErrorChain<'a>(Option<&'a (dyn StdError + 'static)>);

impl<'a> Iterator for ErrorChain<'a> {
    type Item = &'a (dyn StdError + 'static);

    fn next(&mut self) -> Option<Self::Item> {
        let current = self.0?;
        self.0 = current.source();
        Some(current)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_native_python_merge_alignment_failed() {
        let err =
            Error::native_python_merge_alignment_failed(MergeAlignmentCause::TooManyPythonGroups {
                python_groups: 3,
                entry_frames: 2,
            });
        assert!(err.is_native_python_merge_alignment_failed());

        let wrapped =
            Error::native_python_merge_alignment_failed(MergeAlignmentCause::TooFewPythonGroups {
                python_groups: 1,
                entry_frames: 2,
            })
            .with_context("while merging native and Python frames");
        assert!(wrapped.is_native_python_merge_alignment_failed());

        let other = Error::InvalidData("other".to_string());
        assert!(!other.is_native_python_merge_alignment_failed());
    }
}
