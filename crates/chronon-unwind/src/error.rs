use std::error::Error as StdError;
use std::fmt;

use chronon_native_engine::NativeFramehopErrorKind;
use tracing_error::SpanTrace;

/// Concrete reasons why native/Python stack merge alignment failed.
#[derive(Debug, PartialEq, thiserror::Error)]
pub enum MergeAlignmentCause {
    #[error("a Python frame group has no entry-frame address")]
    MissingEntryFrame,
    #[error("entry frame 0x{address:x} is outside the captured native stack")]
    UnmappedEntryFrame { address: usize },
    #[error("native framehop stopped the unwind before merge alignment")]
    NativeFramehop(#[source] NativeFramehopErrorKind),
}

impl MergeAlignmentCause {
    pub(crate) fn error_kind(&self) -> crate::stats::SampleErrorKind {
        match self {
            Self::MissingEntryFrame => crate::stats::SampleErrorKind::MergeMissingEntryFrame,
            Self::UnmappedEntryFrame { .. } => {
                crate::stats::SampleErrorKind::MergeUnmappedEntryFrame
            }
            Self::NativeFramehop(kind) => crate::stats::sample_error_for_framehop(*kind),
        }
    }
}

#[derive(Debug, thiserror::Error)]
/// Failure while attaching, sampling, unwinding, or merging stacks.
pub enum Error {
    #[error("{0}")]
    Process(#[from] chronon_process::Error),
    #[error("{0}")]
    Suspend(#[from] chronon_suspend::Error),
    #[error("{0}")]
    Python(#[from] chronon_python_engine::Error),

    #[error("invalid CPython debug offsets cookie")]
    InvalidDebugOffsetsCookie,
    #[error("native capture is disabled")]
    NativeCaptureDisabled,
    #[error("native unwinder is unavailable")]
    NativeUnwinderUnavailable,
    /// Capture must wait for a reset of process image state.
    #[error("the process executed a new image")]
    ExecTransition,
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
    #[error("thread {tid} ran while its stack was being read")]
    ThreadRanDuringRead { tid: u64 },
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

/// Add diagnostic context while preserving the typed source chain.
pub trait ErrorContext<T> {
    /// Wrap an error with an eager context string.
    fn context<C: Into<String>>(self, context: C) -> Result<T>;
    /// Wrap an error with context that is built only on failure.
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
    /// Wrap this error without discarding its concrete type from the source chain.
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

    /// Return true when a process or suspension source says the target exited.
    #[must_use]
    pub fn is_process_gone(&self) -> bool {
        chronon_process::is_process_gone(self)
            || chronon_process::error_chain(self).any(|error| {
                error
                    .downcast_ref::<chronon_suspend::Error>()
                    .is_some_and(chronon_suspend::Error::is_process_gone)
            })
    }

    /// Return true when any source reports an access-denied OS error.
    #[must_use]
    pub fn is_permission_denied(&self) -> bool {
        chronon_process::is_permission_denied(self)
    }

    /// Return true when Linux denied an attempt to trace the profiler itself.
    #[must_use]
    pub fn is_self_ptrace_denied(&self) -> bool {
        chronon_process::is_self_ptrace_denied(self)
    }

    /// Return the first OS error code in the source chain.
    pub fn os_error_code(&self) -> Option<i32> {
        chronon_process::os_error_code(self)
    }

    /// Return true when any source is a native/Python alignment failure.
    #[must_use]
    pub fn is_native_python_merge_alignment_failed(&self) -> bool {
        chronon_process::error_chain(self).any(|error| {
            error
                .downcast_ref::<Self>()
                .is_some_and(|error| matches!(error, Self::NativePythonMergeAlignmentFailed { .. }))
        })
    }

    /// Return true when this chain reports that the target is not Python.
    #[must_use]
    pub fn is_not_python(&self) -> bool {
        is_not_python(self)
    }

    /// Return an unsupported Python version found in the source chain.
    #[must_use]
    pub fn unsupported_python_version(&self) -> Option<(u32, u32)> {
        chronon_process::error_chain(self).find_map(|error| {
            if let Some(Self::UnsupportedPythonVersion { major, minor }) = error.downcast_ref() {
                Some((*major, *minor))
            } else {
                None
            }
        })
    }
}

#[must_use]
/// Return true when an unwind or Python-engine error says the target is not Python.
pub fn is_not_python(err: &(dyn StdError + 'static)) -> bool {
    chronon_process::error_chain(err).any(|error| {
        error
            .downcast_ref::<Error>()
            .is_some_and(|error| matches!(error, Error::NotPython(_)))
            || error
                .downcast_ref::<chronon_python_engine::Error>()
                .is_some_and(|error| matches!(error, chronon_python_engine::Error::NotPython(_)))
    })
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

impl From<chronon_native_engine::Error> for Error {
    fn from(error: chronon_native_engine::Error) -> Self {
        crate::native::map_native_error(error)
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        chronon_process::Error::Io(error).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn not_python_classification_follows_typed_sources() {
        #[derive(Debug, thiserror::Error)]
        #[error("foreign error")]
        struct ForeignError(#[source] Error);

        let cases: [(Box<dyn StdError + Send + Sync>, bool); 7] = [
            (Box::new(Error::NotPython("missing runtime".into())), true),
            (
                Box::new(chronon_python_engine::Error::NotPython(
                    "missing runtime".into(),
                )),
                true,
            ),
            (
                Box::new(
                    Error::from(
                        chronon_python_engine::Error::NotPython("missing runtime".into())
                            .with_context("python context"),
                    )
                    .with_context("unwind context"),
                ),
                true,
            ),
            (
                Box::new(ForeignError(Error::NotPython("missing runtime".into()))),
                true,
            ),
            (
                Box::new(Error::InvalidData("Not a Python process".into())),
                false,
            ),
            (
                Box::new(
                    chronon_python_engine::Error::InvalidData("Not a Python process".into())
                        .with_context("Not a Python process"),
                ),
                false,
            ),
            (
                Box::new(ForeignError(Error::InvalidData(
                    "Not a Python process".into(),
                ))),
                false,
            ),
        ];

        for (error, expected) in cases {
            assert_eq!(is_not_python(error.as_ref()), expected, "{error:?}");
            let error = Error::WithContext {
                context: "outer context".into(),
                source: error,
                span_trace: SpanTrace::capture(),
            };
            assert_eq!(error.is_not_python(), expected, "{error:?}");
        }
    }

    #[test]
    fn nested_engine_wrappers_preserve_process_classification() {
        let process = chronon_process::Error::MemoryRead {
            address: 0x1234,
            size: 8,
            source: std::io::Error::from_raw_os_error(libc::ESRCH),
        };
        let error = Error::from(chronon_python_engine::Error::from(process))
            .with_context("while unwinding Python");

        assert!(error.is_process_gone());
        assert_eq!(error.os_error_code(), Some(libc::ESRCH));
        assert!(chronon_process::error_chain(&error)
            .any(|source| source.is::<chronon_process::Error>()));
    }

    #[test]
    fn suspend_thread_not_found_remains_process_gone() {
        let error = Error::from(chronon_suspend::Error::ThreadNotFound {
            tid: chronon_process::NativeThreadId::try_from(42_u64).unwrap(),
        });
        assert!(error.is_process_gone());
    }

    #[test]
    fn test_is_native_python_merge_alignment_failed() {
        let err =
            Error::native_python_merge_alignment_failed(MergeAlignmentCause::MissingEntryFrame);
        assert!(err.is_native_python_merge_alignment_failed());

        let wrapped =
            Error::native_python_merge_alignment_failed(MergeAlignmentCause::UnmappedEntryFrame {
                address: 0x1234,
            })
            .with_context("while merging native and Python frames");
        assert!(wrapped.is_native_python_merge_alignment_failed());

        let other = Error::InvalidData("other".to_string());
        assert!(!other.is_native_python_merge_alignment_failed());
    }
}
