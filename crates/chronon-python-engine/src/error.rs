use std::error::Error as StdError;
use std::fmt;
use tracing_error::SpanTrace;

#[derive(Debug)]
/// CPython object kind used in remote-read diagnostics.
pub enum RemoteObjectKind {
    Unicode,
    Bytes,
    Long,
}

impl fmt::Display for RemoteObjectKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unicode => f.write_str("PyUnicode"),
            Self::Bytes => f.write_str("PyBytes"),
            Self::Long => f.write_str("PyLong"),
        }
    }
}

#[derive(Debug, thiserror::Error)]
/// Stage at which a remote `PyLong` stopped fitting in an `i64`.
pub enum PyLongOverflowCause {
    #[error("shift overflow at digit {digit}")]
    ShiftAmount { digit: usize },
    #[error("digit shift overflow at digit {digit}")]
    DigitShift { digit: usize },
    #[error("accumulator overflow at digit {digit}")]
    Accumulation { digit: usize },
    #[error("exceeds i64 range")]
    SignedRange,
}

#[derive(Debug, thiserror::Error)]
/// Invalid data found while decoding a remote CPython object.
pub enum RemoteObjectErrorCause {
    #[error("negative length {length}")]
    NegativeLength { length: isize },
    #[error(
        "unsupported {free_threaded_prefix}unicode kind {kind}",
        free_threaded_prefix = if *.free_threaded { "free-threaded " } else { "" }
    )]
    UnsupportedUnicodeKind { kind: u8, free_threaded: bool },
    #[error("null unicode data pointer")]
    NullUnicodeData,
    #[error("byte length overflow ({length} x {width})")]
    ByteLengthOverflow { length: usize, width: usize },
    #[error("invalid digit count {digits} (maximum {max})")]
    InvalidLongDigitCount { digits: isize, max: usize },
    #[error("magnitude with {digits} digits does not fit in i64: {cause}")]
    LongMagnitudeOverflow {
        digits: usize,
        #[source]
        cause: PyLongOverflowCause,
    },
}

#[derive(Debug, thiserror::Error)]
/// Failure to discover or read CPython state.
pub enum Error {
    #[error("{0}")]
    Process(#[from] chronon_process::Error),
    #[error("Python runtime search is unsupported on this platform")]
    RuntimeSearchUnsupported,
    #[error("Not a Python process: {0}")]
    NotPython(String),
    #[error("Python thread id {tid} is invalid")]
    InvalidPythonThreadId { tid: isize },
    #[error("invalid Python {structure}")]
    InvalidPythonStructure {
        structure: &'static str,
        source: Box<dyn StdError + Send + Sync>,
    },
    #[error("invalid {object} object at 0x{address:x}")]
    InvalidRemoteObject {
        object: RemoteObjectKind,
        address: usize,
        #[source]
        cause: RemoteObjectErrorCause,
    },
    #[error("Invalid data: {0}")]
    InvalidData(String),
    #[error("integer overflow in {0}")]
    IntegerOverflow(&'static str),
    #[error(
        "{context}: buffer bounds error (offset={offset}, size={size}, buffer_len={buffer_len})"
    )]
    BufferBoundsError {
        offset: usize,
        size: usize,
        buffer_len: usize,
        context: &'static str,
    },
    #[error("{context}{}", SpanTraceSuffix(span_trace))]
    WithContext {
        context: String,
        source: Box<dyn StdError + Send + Sync>,
        span_trace: SpanTrace,
    },
}

pub type Result<T> = std::result::Result<T, Error>;

/// Add diagnostic context without hiding the typed source error.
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

    /// Return true when any source reports that the target is not Python.
    #[must_use]
    pub fn is_not_python(&self) -> bool {
        chronon_process::error_chain(self).any(|error| {
            error
                .downcast_ref::<Self>()
                .is_some_and(|error| matches!(error, Self::NotPython(_)))
        })
    }

    /// Return true when any source reports an access-denied OS error.
    #[must_use]
    pub fn is_permission_denied(&self) -> bool {
        chronon_process::is_permission_denied(self)
    }

    /// Return true when any source reports that the target process has exited.
    #[must_use]
    pub fn is_process_gone(&self) -> bool {
        chronon_process::is_process_gone(self)
    }

    /// Return the first OS error code in the source chain.
    pub fn os_error_code(&self) -> Option<i32> {
        chronon_process::os_error_code(self)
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

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        chronon_process::Error::Io(error).into()
    }
}

impl From<chronon_process::InvalidNativeThreadId> for Error {
    fn from(error: chronon_process::InvalidNativeThreadId) -> Self {
        chronon_process::Error::from(error).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_wrapper_preserves_classifiable_source_chain() {
        let error = Error::from(chronon_process::Error::MemoryRead {
            address: 0x1234,
            size: 8,
            source: std::io::Error::from_raw_os_error(libc::EACCES),
        })
        .with_context("while reading Python state");

        assert!(error.is_permission_denied());
        assert_eq!(error.os_error_code(), Some(libc::EACCES));
        assert!(chronon_process::error_chain(&error)
            .any(|source| source.is::<chronon_process::Error>()));
    }

    #[test]
    fn invalid_remote_object_preserves_typed_cause() {
        let error = Error::InvalidRemoteObject {
            object: RemoteObjectKind::Long,
            address: 0x1234,
            cause: RemoteObjectErrorCause::LongMagnitudeOverflow {
                digits: 3,
                cause: PyLongOverflowCause::SignedRange,
            },
        };
        assert_eq!(
            error.source().map(ToString::to_string),
            Some("magnitude with 3 digits does not fit in i64: exceeds i64 range".to_string())
        );
        assert!(error
            .to_string()
            .contains("invalid PyLong object at 0x1234"));
    }
}
