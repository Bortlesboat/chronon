//! Error handling for the chronon profiler.
//!
//! Errors support context chaining to provide full diagnostic information
//! when operations fail.

use std::error::Error as StdError;
use std::fmt;
use std::io;
use tracing_error::SpanTrace;

/// Concrete reasons why native/Python stack merge alignment failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeAlignmentCause {
    TooManyPythonFrames {
        python_groups: usize,
        eval_frames: usize,
    },
    TooFewPythonFrames {
        python_groups: usize,
        eval_frames: usize,
    },
    NativeStackTruncation,
    NativeFramehopDidNotAdvance,
    NativeFramehopReturnAddressNull,
    NativeFramehopMovedBackwards,
    NativeFramehopIntegerOverflow,
    NativeStackPreparationFailed,
}

impl fmt::Display for MergeAlignmentCause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooManyPythonFrames {
                python_groups,
                eval_frames,
            } => write!(
                f,
                "Too many Python frame groups ({python_groups}) for eval frames ({eval_frames})"
            ),
            Self::TooFewPythonFrames {
                python_groups,
                eval_frames,
            } => write!(
                f,
                "Too few Python frame groups ({python_groups}) for eval frames ({eval_frames})"
            ),
            Self::NativeStackTruncation => {
                f.write_str("native stack truncation prevented merge alignment")
            }
            Self::NativeFramehopDidNotAdvance => {
                f.write_str("native framehop did not advance during merge alignment")
            }
            Self::NativeFramehopReturnAddressNull => f.write_str(
                "native framehop stopped on a null return address during merge alignment",
            ),
            Self::NativeFramehopMovedBackwards => {
                f.write_str("native framehop moved backwards during merge alignment")
            }
            Self::NativeFramehopIntegerOverflow => {
                f.write_str("native framehop overflowed while preparing merge alignment")
            }
            Self::NativeStackPreparationFailed => {
                f.write_str("native stack preparation failed before merge alignment")
            }
        }
    }
}

impl StdError for MergeAlignmentCause {}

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

    /// OS-level error (corresponds to `PyExc_OSError`)
    OsError(String),

    /// Runtime error (corresponds to `PyExc_RuntimeError`)
    RuntimeError(String),

    /// Native/Python stack merge alignment failed during sampling.
    NativePythonMergeAlignmentFailed { source: MergeAlignmentCause },

    /// Invalid data read from remote process
    InvalidData(String),

    /// Target process is not a Python process (or unsupported Python version)
    NotPython(String),

    /// Process not found (corresponds to `PyExc_ProcessLookupError`)
    ProcessNotFound(String),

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
            Error::OsError(msg) => write!(f, "OS error: {msg}")?,
            Error::RuntimeError(msg) => write!(f, "Runtime error: {msg}")?,
            Error::NativePythonMergeAlignmentFailed { .. } => {
                write!(f, "Native/Python stack merge alignment failed")?
            }
            Error::InvalidData(msg) => write!(f, "Invalid data: {msg}")?,
            Error::NotPython(msg) => write!(f, "Not a Python process: {msg}")?,
            Error::ProcessNotFound(msg) => write!(f, "Process not found: {msg}")?,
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

        if let Some(source) = self.source() {
            write!(f, "\n  caused by: {source}")?;
        }

        Ok(())
    }
}

impl StdError for Error {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Error::MemoryRead { source, .. } | Error::MemoryWrite { source, .. } => Some(source),
            Error::Io(err) => Some(err),
            Error::NativePythonMergeAlignmentFailed { source } => Some(source),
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
            |e| e.has_os_error(libc::ESRCH) || matches!(e, Error::ProcessNotFound(_)),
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

    /// Check if this error (or any in chain) indicates an invalid memory address.
    #[must_use]
    pub fn is_invalid_address(&self) -> bool {
        self.find_in_chain(
            |e| e.has_os_error(libc::EFAULT),
            |io| io.raw_os_error() == Some(libc::EFAULT),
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_error_display() {
        let err = Error::PermissionDenied("access denied".to_string());
        assert!(err.to_string().contains("Permission denied"));
        assert!(err.to_string().contains("access denied"));

        let err = Error::ProcessNotFound("pid 12345".to_string());
        assert!(err.to_string().contains("Process not found"));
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
        // Should show full chain
        assert!(display.contains("failed to process frame"));
        assert!(display.contains("caused by: failed to read frame data"));
        assert!(display.contains("caused by: failed to read 8 bytes at address 0x1234"));
        assert!(display.contains("caused by:")); // Should have io::Error at the end
    }

    #[test]
    fn test_error_context_trait() {
        fn inner() -> Result<()> {
            Err(Error::RuntimeError("inner error".to_string()))
        }

        fn middle() -> Result<()> {
            inner().context("failed in middle")
        }

        fn outer() -> Result<()> {
            middle().with_context(|| format!("failed in outer at step {}", 42))
        }

        let err = outer().unwrap_err();
        let display = err.to_string();
        assert!(display.contains("failed in outer at step 42"));
        assert!(display.contains("failed in middle"));
        assert!(display.contains("inner error"));
    }

    #[test]
    fn test_is_process_gone() {
        let err = Error::ProcessNotFound("gone".to_string());
        assert!(err.is_process_gone());

        let err = Error::RuntimeError("other error".to_string());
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

        let err = Error::RuntimeError("other error".to_string());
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
    fn test_is_invalid_address() {
        let efault_err = io::Error::from_raw_os_error(libc::EFAULT);
        let err = Error::MemoryRead {
            address: 0x1000,
            size: 8,
            source: efault_err,
        };
        assert!(err.is_invalid_address());

        let err = Error::RuntimeError("other".to_string());
        assert!(!err.is_invalid_address());

        // Test wrapped in context
        let efault_err = io::Error::from_raw_os_error(libc::EFAULT);
        let err = Error::MemoryRead {
            address: 0x1000,
            size: 8,
            source: efault_err,
        }
        .with_context("wrapped");
        assert!(err.is_invalid_address()); // Should traverse chain
    }

    #[test]
    fn test_os_error_code() {
        let err = Error::RuntimeError("no os error".to_string());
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

        let other = Error::RuntimeError("other".to_string());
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

        let display = chain.to_string();

        // Verify the chain is complete
        assert!(display.contains("failed to unwind thread 12345"));
        assert!(display.contains("failed to parse frame at 0x456"));
        assert!(display.contains("failed to parse code object"));
        assert!(display.contains("failed to read string data at 0x123"));
        assert!(display.contains("failed to read 256 bytes at address 0xdeadbeef"));
        assert!(display.contains("Permission denied") || display.contains("os error"));

        // Verify inspection methods traverse the chain
        assert!(chain.is_permission_denied());
        assert_eq!(chain.os_error_code(), Some(libc::EACCES));
    }
}
