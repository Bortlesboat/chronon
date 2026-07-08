//! Error handling for the chronon profiler.
//!
//! Errors support context chaining to provide full diagnostic information
//! when operations fail.

use super::NativeThreadId;
use std::error::Error as StdError;
use std::fmt;
use std::io;
use std::path::PathBuf;
use tracing_error::SpanTrace;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryFormat {
    ElfCore,
    Elf,
    MachO,
    MachOSlice,
    FatMachO,
}

impl fmt::Display for BinaryFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ElfCore => f.write_str("ELF core"),
            Self::Elf => f.write_str("ELF"),
            Self::MachO => f.write_str("Mach-O"),
            Self::MachOSlice => f.write_str("Mach-O slice"),
            Self::FatMachO => f.write_str("fat Mach-O"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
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

/// Concrete reasons why native/Python stack merge alignment failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum MergeAlignmentCause {
    #[error("Too many Python frame groups ({python_groups}) for eval frames ({eval_frames})")]
    TooManyPythonFrames {
        python_groups: usize,
        eval_frames: usize,
    },
    #[error("Too few Python frame groups ({python_groups}) for eval frames ({eval_frames})")]
    TooFewPythonFrames {
        python_groups: usize,
        eval_frames: usize,
    },
    #[error("native stack truncation prevented merge alignment")]
    NativeStackTruncation,
    #[error("native framehop did not advance during merge alignment")]
    NativeFramehopDidNotAdvance,
    #[error("native framehop stopped on a null return address during merge alignment")]
    NativeFramehopReturnAddressNull,
    #[error("native framehop moved backwards during merge alignment")]
    NativeFramehopMovedBackwards,
    #[error("native framehop overflowed while preparing merge alignment")]
    NativeFramehopIntegerOverflow,
    #[error("native stack preparation failed before merge alignment")]
    NativeStackPreparationFailed,
}

/// Main error type for chronon operations.
///
/// Supports context chaining: when an operation fails, you can wrap the error
/// with additional context describing what higher-level operation was being
/// attempted. This produces detailed error chains like:
///
/// ```text
/// Error: failed to unwind thread
///   caused by: failed to copy stack chunks for thread at 0x7f123456
///   caused by: failed to read stack chunk at 0x7f234567
///   caused by: failed to read 1024 bytes at address 0x7f345678
///   caused by: Permission denied (os error 13)
/// ```
#[derive(Debug)]
pub enum Error {
    /// Permission denied (corresponds to `PyExc_PermissionError`)
    PermissionDenied(String),

    BinaryParse {
        format: BinaryFormat,
        path: Option<PathBuf>,
        source: goblin::error::Error,
    },

    CoreNoteParse {
        source: goblin::error::Error,
    },

    CoreThreadStateParse {
        source: scroll::Error,
    },

    CoreDataParse {
        context: String,
        source: Box<dyn StdError + Send + Sync>,
    },

    #[cfg(target_os = "linux")]
    ProcMapsParse {
        source: crate::proc_maps::ProcMapsParseError,
    },

    IntegerOverflow(&'static str),

    CoreLibraryHasNoLoadSegments {
        path: PathBuf,
    },

    CoreLibraryExtentOverflow {
        path: PathBuf,
    },

    InvalidDebugOffsetsCookie,

    RuntimeSearchUnsupported,

    CoreFileWriteUnsupported,

    ElfCacheEntryMissing {
        path: PathBuf,
    },

    ProcessMemoryFileUnavailable,

    ProcessWatcherInvalidEvents {
        descriptor: i32,
        events: i16,
    },

    ChildProcessBufferOverflow {
        count: i32,
    },

    CallbackAborted,

    ThreadGuardConsumed,

    StaleThreadStopToken {
        tid: u64,
    },

    NativeCaptureDisabled,

    NativeUnwinderUnavailable,

    StatisticsCollectionDisabled,

    CoreFileRequired,

    CoreFileHasNoThreadStates,

    AttachedProcessTaskPortUnavailable {
        pid: i32,
    },

    MainThreadSelectionUnsupported {
        version: String,
    },

    BlockingThreadNotStopped {
        tstate: usize,
    },

    InvalidNativeThreadId {
        tid: i128,
    },

    InvalidPythonThreadId {
        tid: isize,
    },

    InvalidCoreThreadId {
        tid: i32,
    },

    NativeUnwind {
        source: Box<dyn StdError + Send + Sync>,
    },

    InvalidPythonStructure {
        structure: &'static str,
        source: Box<dyn StdError + Send + Sync>,
    },

    OperationTimedOut {
        operation: &'static str,
        target: String,
    },

    NativeOperationFailed {
        operation: &'static str,
        target: Option<u64>,
        code: i32,
    },

    InvalidRemoteObject {
        object: RemoteObjectKind,
        address: usize,
        cause: RemoteObjectErrorCause,
    },

    /// Native/Python stack merge alignment failed during sampling.
    NativePythonMergeAlignmentFailed {
        source: MergeAlignmentCause,
    },

    /// Invalid data read from remote process
    InvalidData(String),

    /// Target process is not a Python process (or unsupported Python version)
    NotPython(String),

    /// Target is CPython, but its debug-offset wire layout is unsupported.
    UnsupportedPythonVersion {
        major: u32,
        minor: u32,
    },

    PythonVersionComponentOutOfRange {
        component: &'static str,
        value: u32,
    },

    ProcessIdOutOfRange {
        pid: u32,
    },

    /// Process not found (corresponds to `PyExc_ProcessLookupError`)
    ProcessNotFound {
        pid: i32,
    },

    /// Native thread no longer exists.
    ThreadNotFound {
        tid: NativeThreadId,
    },

    /// IO error
    Io(io::Error),

    /// Failed to read memory from remote process
    MemoryRead {
        address: usize,
        size: usize,
        source: io::Error,
    },

    /// Failed to write memory to remote process
    MemoryWrite {
        address: usize,
        size: usize,
        source: io::Error,
    },

    /// Buffer bounds check failed when reading a member at an offset.
    BufferBoundsError {
        offset: usize,
        size: usize,
        buffer_len: usize,
        context: &'static str,
    },

    /// Error with additional context describing what operation was attempted.
    /// Use `.context()` or `.with_context()` to wrap errors with context.
    /// Automatically captures the current span trace for diagnostics.
    WithContext {
        context: String,
        source: Box<Error>,
        span_trace: SpanTrace,
    },
}

/// Result type alias for chronon operations
pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Write this error's message
        match self {
            Error::PermissionDenied(msg) => write!(f, "Permission denied: {msg}")?,
            Error::BinaryParse { format, path, .. } => {
                write!(f, "failed to parse {format}")?;
                if let Some(path) = path {
                    write!(f, " file '{}'", path.display())?;
                }
            }
            Error::CoreNoteParse { .. } => f.write_str("failed to parse ELF core note")?,
            Error::CoreThreadStateParse { .. } => {
                f.write_str("failed to parse NT_PRSTATUS thread state")?
            }
            Error::CoreDataParse { context, .. } => {
                write!(f, "failed to parse core-file {context}")?
            }
            #[cfg(target_os = "linux")]
            Error::ProcMapsParse { .. } => f.write_str("failed to parse process mappings")?,
            Error::IntegerOverflow(context) => write!(f, "integer overflow in {context}")?,
            Error::CoreLibraryHasNoLoadSegments { path } => {
                write!(f, "ELF library '{}' has no PT_LOAD segments", path.display())?
            }
            Error::CoreLibraryExtentOverflow { path } => {
                write!(f, "ELF library extent overflow for '{}'", path.display())?
            }
            Error::InvalidDebugOffsetsCookie => {
                f.write_str("invalid CPython debug offsets cookie")?
            }
            Error::RuntimeSearchUnsupported => {
                f.write_str("Python runtime search is unsupported on this platform")?
            }
            Error::CoreFileWriteUnsupported => f.write_str("cannot write to a core file")?,
            Error::ElfCacheEntryMissing { path } => {
                write!(f, "ELF cache entry is missing for {}", path.display())?
            }
            Error::ProcessMemoryFileUnavailable => {
                f.write_str("process memory file is unavailable after initialization")?
            }
            Error::ProcessWatcherInvalidEvents { descriptor, events } => write!(
                f,
                "process watcher descriptor {descriptor} returned invalid events {events:#x}"
            )?,
            Error::ChildProcessBufferOverflow { count } => {
                write!(f, "child process buffer size overflow for count {count}")?
            }
            Error::CallbackAborted => f.write_str("callback requested early termination")?,
            Error::ThreadGuardConsumed => {
                f.write_str("stopped thread guard has already been consumed")?
            }
            Error::StaleThreadStopToken { tid } => {
                write!(f, "stop token for thread {tid} is stale")?
            }
            Error::NativeCaptureDisabled => f.write_str("native capture is disabled")?,
            Error::NativeUnwinderUnavailable => f.write_str("native unwinder is unavailable")?,
            Error::StatisticsCollectionDisabled => {
                f.write_str("statistics collection is disabled")?
            }
            Error::CoreFileRequired => f.write_str("operation requires a core file process")?,
            Error::CoreFileHasNoThreadStates => {
                f.write_str("core file contains no thread states")?
            }
            Error::AttachedProcessTaskPortUnavailable { pid } => {
                write!(f, "attached process {pid} has no Mach task port")?
            }
            Error::MainThreadSelectionUnsupported { version } => {
                write!(f, "main-thread selection is unsupported for Python {version}")?
            }
            Error::BlockingThreadNotStopped { tstate } => {
                write!(f, "thread state 0x{tstate:x} is not stopped for blocking capture")?
            }
            Error::InvalidNativeThreadId { tid } => {
                write!(f, "native thread id {tid} is invalid on this platform")?
            }
            Error::InvalidPythonThreadId { tid } => {
                write!(f, "Python thread id {tid} is invalid")?
            }
            Error::InvalidCoreThreadId { tid } => {
                write!(f, "core-file thread id {tid} is invalid")?
            }
            Error::NativeUnwind { .. } => f.write_str("native unwind failed")?,
            Error::InvalidPythonStructure { structure, .. } => {
                write!(f, "invalid Python {structure}")?
            }
            Error::OperationTimedOut { operation, target } => {
                write!(f, "{operation} timed out for {target}")?
            }
            Error::NativeOperationFailed {
                operation,
                target,
                code,
            } => {
                write!(f, "native operation {operation} failed")?;
                if let Some(target) = target {
                    write!(f, " for target {target}")?;
                }
                write!(f, " with status {code}")?;
            }
            Error::InvalidRemoteObject {
                object,
                address,
                ..
            } => write!(f, "invalid {object} object at 0x{address:x}")?,
            Error::NativePythonMergeAlignmentFailed { .. } => {
                write!(f, "Native/Python stack merge alignment failed")?
            }
            Error::InvalidData(msg) => write!(f, "Invalid data: {msg}")?,
            Error::NotPython(msg) => write!(f, "Not a Python process: {msg}")?,
            Error::UnsupportedPythonVersion { major, minor } => write!(
                f,
                "Unsupported CPython {major}.{minor} debug-offset layout"
            )?,
            Error::PythonVersionComponentOutOfRange { component, value } => {
                write!(f, "Python {component} version {value} exceeds the supported range")?
            }
            Error::ProcessIdOutOfRange { pid } => {
                write!(f, "process ID {pid} exceeds the platform range")?
            }
            Error::ProcessNotFound { pid } => write!(f, "process {pid} not found")?,
            Error::ThreadNotFound { tid } => write!(f, "thread {tid} not found")?,
            Error::Io(err) => write!(f, "IO error: {err}")?,
            Error::MemoryRead { address, size, .. } => write!(
                f,
                "failed to read {size} bytes at address 0x{address:x}"
            )?,
            Error::MemoryWrite { address, size, .. } => write!(
                f,
                "failed to write {size} bytes at address 0x{address:x}"
            )?,
            Error::BufferBoundsError {
                offset,
                size,
                buffer_len,
                context,
            } => write!(
                f,
                "{context}: buffer bounds error (offset={offset}, size={size}, buffer_len={buffer_len})"
            )?,
            Error::WithContext {
                context,
                span_trace,
                ..
            } => {
                write!(f, "{context}")?;
                // Include span trace in outermost context for diagnostic value
                if span_trace.status() == tracing_error::SpanTraceStatus::CAPTURED {
                    write!(f, "\n\nSpan Trace:\n{span_trace}")?;
                }
            }
        }

        Ok(())
    }
}

impl StdError for Error {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Error::MemoryRead { source, .. } | Error::MemoryWrite { source, .. } => Some(source),
            Error::Io(err) => Some(err),
            Error::BinaryParse { source, .. } | Error::CoreNoteParse { source } => Some(source),
            Error::CoreThreadStateParse { source } => Some(source),
            Error::CoreDataParse { source, .. } => Some(source.as_ref()),
            #[cfg(target_os = "linux")]
            Error::ProcMapsParse { source } => Some(source),
            Error::NativePythonMergeAlignmentFailed { source } => Some(source),
            Error::NativeUnwind { source } | Error::InvalidPythonStructure { source, .. } => {
                Some(source.as_ref())
            }
            Error::InvalidRemoteObject { cause, .. } => Some(cause),
            Error::WithContext { source, .. } => Some(source.as_ref()),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(err: io::Error) -> Self {
        Error::Io(err)
    }
}

/// Extension trait for adding context to Results containing Error.
///
/// This provides a convenient way to add context when propagating errors,
/// using `.context("message")` or `.with_context(|| format!(...))`.
pub trait ErrorContext<T> {
    /// Add context to an error, explaining what operation was being attempted.
    ///
    /// # Errors
    /// Returns the original error wrapped with the given context string.
    fn context<C: Into<String>>(self, context: C) -> Result<T>;

    /// Add context with a closure (for lazy evaluation of format strings).
    ///
    /// # Errors
    /// Returns the original error wrapped with the context produced by the closure.
    fn with_context<C: Into<String>, F: FnOnce() -> C>(self, f: F) -> Result<T>;
}

impl<T> ErrorContext<T> for Result<T> {
    fn context<C: Into<String>>(self, context: C) -> Result<T> {
        self.map_err(|e| e.with_context(context))
    }

    fn with_context<C: Into<String>, F: FnOnce() -> C>(self, f: F) -> Result<T> {
        self.map_err(|e| e.with_context(f()))
    }
}

impl Error {
    /// Wrap this error with additional context describing what operation
    /// was being attempted when the error occurred.
    /// Automatically captures the current span trace for diagnostics.
    #[must_use]
    pub fn with_context<C: Into<String>>(self, context: C) -> Self {
        Error::WithContext {
            context: context.into(),
            source: Box::new(self),
            span_trace: SpanTrace::capture(),
        }
    }

    /// Create a memory read error.
    #[must_use]
    pub fn memory_read(address: usize, size: usize, source: io::Error) -> Self {
        Error::MemoryRead {
            address,
            size,
            source,
        }
    }

    /// Create a memory write error.
    #[must_use]
    pub fn memory_write(address: usize, size: usize, source: io::Error) -> Self {
        Error::MemoryWrite {
            address,
            size,
            source,
        }
    }

    /// Create a native/Python stack merge alignment error with its underlying cause.
    #[must_use]
    pub fn native_python_merge_alignment_failed(source: MergeAlignmentCause) -> Self {
        Error::NativePythonMergeAlignmentFailed { source }
    }

    /// Generic error chain traversal. Checks this error and all errors in the chain.
    /// Returns true if either predicate returns true for any error in the chain.
    fn find_in_chain(
        &self,
        check_error: impl Fn(&Error) -> bool,
        check_io: impl Fn(&io::Error) -> bool,
    ) -> bool {
        if check_error(self) {
            return true;
        }

        let mut current: Option<&(dyn StdError + 'static)> = self.source();
        while let Some(err) = current {
            if let Some(our_err) = err.downcast_ref::<Error>() {
                if check_error(our_err) {
                    return true;
                }
            }
            if let Some(io_err) = err.downcast_ref::<io::Error>() {
                if check_io(io_err) {
                    return true;
                }
            }
            current = err.source();
        }
        false
    }

    /// Generic error chain traversal that extracts a value.
    /// Returns the first Some value found in the chain.
    fn find_value_in_chain<T>(
        &self,
        extract_from_error: impl Fn(&Error) -> Option<T>,
        extract_from_io: impl Fn(&io::Error) -> Option<T>,
    ) -> Option<T> {
        if let Some(val) = extract_from_error(self) {
            return Some(val);
        }

        let mut current: Option<&(dyn StdError + 'static)> = self.source();
        while let Some(err) = current {
            if let Some(our_err) = err.downcast_ref::<Error>() {
                if let Some(val) = extract_from_error(our_err) {
                    return Some(val);
                }
            }
            if let Some(io_err) = err.downcast_ref::<io::Error>() {
                if let Some(val) = extract_from_io(io_err) {
                    return Some(val);
                }
            }
            current = err.source();
        }
        None
    }

    /// Check if this error (or any error in its chain) indicates the process is gone.
    #[must_use]
    pub fn is_process_gone(&self) -> bool {
        self.find_in_chain(
            |e| {
                e.has_os_error(libc::ESRCH)
                    || matches!(
                        e,
                        Error::ProcessNotFound { .. } | Error::ThreadNotFound { .. }
                    )
            },
            |io| io.raw_os_error() == Some(libc::ESRCH),
        )
    }

    /// Check if this error (or any in chain) indicates a permission problem.
    #[must_use]
    pub fn is_permission_denied(&self) -> bool {
        self.find_in_chain(
            |e| e.has_permission_error() || matches!(e, Error::PermissionDenied(_)),
            |io| matches!(io.raw_os_error(), Some(libc::EPERM | libc::EACCES)),
        )
    }

    /// Get the underlying OS error code from anywhere in the chain.
    pub fn os_error_code(&self) -> Option<i32> {
        self.find_value_in_chain(Error::extract_os_error, std::io::Error::raw_os_error)
    }

    /// Check if this error indicates a retryable native/Python merge alignment failure.
    #[must_use]
    pub fn is_native_python_merge_alignment_failed(&self) -> bool {
        self.find_in_chain(
            |e| matches!(e, Error::NativePythonMergeAlignmentFailed { .. }),
            |_| false,
        )
    }

    /// Extract the underlying `io::Error` from this error variant (if any).
    /// This consolidates the match logic used by `has_os_error`, `has_permission_error`, etc.
    fn io_error(&self) -> Option<&io::Error> {
        match self {
            Error::MemoryRead { source, .. } | Error::MemoryWrite { source, .. } => Some(source),
            Error::Io(err) => Some(err),
            _ => None,
        }
    }

    /// Helper: check if this error has a specific OS error code (without chain traversal)
    fn has_os_error(&self, code: i32) -> bool {
        self.io_error()
            .is_some_and(|e| e.raw_os_error() == Some(code))
    }

    /// Helper: check if this error has a permission error code (without chain traversal)
    fn has_permission_error(&self) -> bool {
        self.io_error()
            .is_some_and(|e| matches!(e.raw_os_error(), Some(libc::EPERM | libc::EACCES)))
    }

    /// Helper: extract OS error code from this error (without chain traversal)
    fn extract_os_error(&self) -> Option<i32> {
        self.io_error().and_then(std::io::Error::raw_os_error)
    }

    /// Check if this error indicates the target is not a Python process.
    #[must_use]
    pub fn is_not_python(&self) -> bool {
        self.find_in_chain(|e| matches!(e, Error::NotPython(_)), |_| false)
    }

    #[must_use]
    pub fn unsupported_python_version(&self) -> Option<(u32, u32)> {
        self.find_value_in_chain(
            |e| match e {
                Error::UnsupportedPythonVersion { major, minor } => Some((*major, *minor)),
                _ => None,
            },
            |_| None,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_error_display() {
        let err = Error::PermissionDenied("access denied".to_string());
        assert!(err.to_string().contains("Permission denied"));
        assert!(err.to_string().contains("access denied"));

        let err = Error::ProcessNotFound { pid: 12345 };
        assert_eq!(err.to_string(), "process 12345 not found");
    }

    #[test]
    fn invalid_remote_object_preserves_typed_cause() {
        let err = Error::InvalidRemoteObject {
            object: RemoteObjectKind::Long,
            address: 0x1234,
            cause: RemoteObjectErrorCause::LongMagnitudeOverflow {
                digits: 3,
                cause: PyLongOverflowCause::SignedRange,
            },
        };

        assert_eq!(
            err.source().map(ToString::to_string),
            Some("magnitude with 3 digits does not fit in i64: exceeds i64 range".to_string())
        );
        assert!(err.to_string().contains("invalid PyLong object at 0x1234"));
    }

    #[test]
    fn test_error_context_chain() {
        // Create a chain: memory read -> context -> context
        let root = Error::MemoryRead {
            address: 0x1234,
            size: 8,
            source: io::Error::from_raw_os_error(libc::EPERM),
        };
        let with_ctx1 = root.with_context("failed to read frame data");
        let with_ctx2 = with_ctx1.with_context("failed to process frame");

        let display = with_ctx2.to_string();
        assert!(display.contains("failed to process frame"));
        assert!(!display.contains("caused by:"));
    }

    #[test]
    fn test_error_context_trait() {
        fn inner() -> Result<()> {
            Err(Error::InvalidData("inner error".to_string()))
        }

        fn middle() -> Result<()> {
            inner().context("failed in middle")
        }

        fn outer() -> Result<()> {
            middle().with_context(|| format!("failed in outer at step {}", 42))
        }

        let err = outer().unwrap_err();
        let mut messages = Vec::new();
        let mut current: Option<&dyn StdError> = Some(&err);
        while let Some(error) = current {
            messages.push(error.to_string());
            current = error.source();
        }
        assert!(messages
            .iter()
            .any(|message| message.contains("failed in outer at step 42")));
        assert!(messages
            .iter()
            .any(|message| message.contains("failed in middle")));
        assert!(messages
            .iter()
            .any(|message| message.contains("inner error")));
    }

    #[test]
    fn test_is_process_gone() {
        let err = Error::ProcessNotFound { pid: 12345 };
        assert!(err.is_process_gone());

        let err = Error::InvalidData("other error".to_string());
        assert!(!err.is_process_gone());

        // Test with ESRCH error
        let esrch_err = io::Error::from_raw_os_error(libc::ESRCH);
        let err = Error::MemoryRead {
            address: 0x1000,
            size: 8,
            source: esrch_err,
        };
        assert!(err.is_process_gone());

        // Test with ESRCH error wrapped in context
        let esrch_err = io::Error::from_raw_os_error(libc::ESRCH);
        let err = Error::MemoryRead {
            address: 0x1000,
            size: 8,
            source: esrch_err,
        }
        .with_context("failed to read data")
        .with_context("failed to process");
        assert!(err.is_process_gone()); // Should traverse chain
    }

    #[test]
    fn test_is_permission_denied() {
        let err = Error::PermissionDenied("no access".to_string());
        assert!(err.is_permission_denied());

        let err = Error::InvalidData("other error".to_string());
        assert!(!err.is_permission_denied());

        // Test with EPERM error
        let eperm_err = io::Error::from_raw_os_error(libc::EPERM);
        let err = Error::MemoryRead {
            address: 0x1000,
            size: 8,
            source: eperm_err,
        };
        assert!(err.is_permission_denied());

        // Test with EACCES error
        let eacces_err = io::Error::from_raw_os_error(libc::EACCES);
        let err = Error::MemoryWrite {
            address: 0x1000,
            size: 8,
            source: eacces_err,
        };
        assert!(err.is_permission_denied());

        // Test wrapped in context
        let eperm_err = io::Error::from_raw_os_error(libc::EPERM);
        let err = Error::MemoryRead {
            address: 0x1000,
            size: 8,
            source: eperm_err,
        }
        .with_context("wrapped error");
        assert!(err.is_permission_denied()); // Should traverse chain
    }

    #[test]
    fn test_os_error_code() {
        let err = Error::InvalidData("no os error".to_string());
        assert!(err.os_error_code().is_none());

        let esrch_err = io::Error::from_raw_os_error(libc::ESRCH);
        let err = Error::MemoryRead {
            address: 0x1000,
            size: 8,
            source: esrch_err,
        };
        assert_eq!(err.os_error_code(), Some(libc::ESRCH));

        // Test wrapped in context
        let eperm_err = io::Error::from_raw_os_error(libc::EPERM);
        let err = Error::MemoryRead {
            address: 0x1000,
            size: 8,
            source: eperm_err,
        }
        .with_context("wrapped");
        assert_eq!(err.os_error_code(), Some(libc::EPERM)); // Should traverse chain
    }

    #[test]
    fn test_is_native_python_merge_alignment_failed() {
        let err =
            Error::native_python_merge_alignment_failed(MergeAlignmentCause::TooManyPythonFrames {
                python_groups: 3,
                eval_frames: 2,
            });
        assert!(err.is_native_python_merge_alignment_failed());

        let wrapped =
            Error::native_python_merge_alignment_failed(MergeAlignmentCause::TooFewPythonFrames {
                python_groups: 1,
                eval_frames: 2,
            })
            .with_context("while merging native and Python frames");
        assert!(wrapped.is_native_python_merge_alignment_failed());

        let other = Error::InvalidData("other".to_string());
        assert!(!other.is_native_python_merge_alignment_failed());
    }

    #[test]
    fn test_memory_read_error() {
        let err = Error::memory_read(0x1234_5678, 64, io::Error::from_raw_os_error(libc::EFAULT));
        let msg = err.to_string();
        assert!(msg.contains("0x12345678"));
        assert!(msg.contains("64 bytes"));
    }

    #[test]
    fn test_memory_write_error() {
        let err = Error::memory_write(0xABCD_EF00, 32, io::Error::from_raw_os_error(libc::EPERM));
        let msg = err.to_string();
        assert!(msg.contains("0xabcdef00"));
        assert!(msg.contains("32 bytes"));
    }

    #[test]
    fn test_deep_error_chain() {
        // Simulate: thread -> frame -> code object -> string -> memory read
        let root = Error::MemoryRead {
            address: 0xDEAD_BEEF,
            size: 256,
            source: io::Error::from_raw_os_error(libc::EACCES),
        };

        let chain = root
            .with_context("failed to read string data at 0x123")
            .with_context("failed to parse code object")
            .with_context("failed to parse frame at 0x456")
            .with_context("failed to unwind thread 12345");

        let mut messages = Vec::new();
        let mut current: Option<&dyn StdError> = Some(&chain);
        while let Some(error) = current {
            messages.push(error.to_string());
            current = error.source();
        }

        // Verify the chain is complete
        assert!(messages
            .iter()
            .any(|message| message.contains("failed to unwind thread 12345")));
        assert!(messages
            .iter()
            .any(|message| message.contains("failed to parse frame at 0x456")));
        assert!(messages
            .iter()
            .any(|message| message.contains("failed to parse code object")));
        assert!(messages
            .iter()
            .any(|message| message.contains("failed to read string data at 0x123")));
        assert!(messages
            .iter()
            .any(|message| message.contains("failed to read 256 bytes at address 0xdeadbeef")));
        assert!(messages
            .iter()
            .any(|message| message.contains("Permission denied") || message.contains("os error")));

        // Verify inspection methods traverse the chain
        assert!(chain.is_permission_denied());
        assert_eq!(chain.os_error_code(), Some(libc::EACCES));
    }
}
