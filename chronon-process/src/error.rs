//! Error handling for the chronon profiler.
//!
//! Errors support context chaining to provide full diagnostic information
//! when operations fail.

use crate::types::address::NativeThreadId;
use std::error::Error as StdError;
use std::fmt;
use std::io;
use std::path::PathBuf;
use tracing_error::SpanTrace;

/// Visit an error and each of its sources, from outermost to innermost.
pub fn error_chain<'a>(
    error: &'a (dyn StdError + 'static),
) -> impl Iterator<Item = &'a (dyn StdError + 'static)> {
    std::iter::successors(Some(error), |error| (*error).source())
}

/// Return the first OS error code carried by an I/O or process error.
pub fn os_error_code(error: &(dyn StdError + 'static)) -> Option<i32> {
    error_chain(error).find_map(|error| {
        error
            .downcast_ref::<io::Error>()
            .and_then(io::Error::raw_os_error)
            .or_else(|| {
                error
                    .downcast_ref::<Error>()
                    .and_then(Error::extract_os_error)
            })
    })
}

/// Check whether an error chain represents an operating-system permission denial.
pub fn is_permission_denied(error: &(dyn StdError + 'static)) -> bool {
    error_chain(error).any(|error| {
        error.downcast_ref::<Error>().is_some_and(|error| {
            error.has_permission_error() || matches!(error, Error::PermissionDenied { .. })
        }) || error.downcast_ref::<io::Error>().is_some_and(|error| {
            error.kind() == io::ErrorKind::PermissionDenied
                || matches!(error.raw_os_error(), Some(libc::EPERM | libc::EACCES))
        })
    })
}

/// Check whether an error chain says that a process or thread no longer exists.
pub fn is_process_gone(error: &(dyn StdError + 'static)) -> bool {
    error_chain(error).any(|error| {
        error.downcast_ref::<Error>().is_some_and(|error| {
            error.has_os_error(libc::ESRCH)
                || matches!(
                    error,
                    Error::ProcessNotFound { .. } | Error::ThreadNotFound { .. }
                )
        }) || error
            .downcast_ref::<io::Error>()
            .is_some_and(|error| error.raw_os_error() == Some(libc::ESRCH))
    })
}

/// Check whether a permission failure came from attempting to ptrace the
/// profiler's own process.
pub fn is_self_ptrace_denied(error: &(dyn StdError + 'static)) -> bool {
    error_chain(error).any(|error| {
        error.downcast_ref::<Error>().is_some_and(|error| {
            matches!(
                error,
                Error::PermissionDenied {
                    cause: PermissionDeniedCause::SelfPtrace,
                    ..
                }
            )
        })
    })
}

/// Binary format being parsed when a structured parse error occurs.
#[derive(Debug)]
pub enum ObjectFormat {
    /// ELF core file.
    ElfCore,
    /// ELF executable or shared object.
    Elf,
    /// Thin Mach-O file.
    MachO,
    /// Selected architecture slice within a fat Mach-O file.
    MachOSlice,
    /// Fat Mach-O container.
    FatMachO,
}

impl fmt::Display for ObjectFormat {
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

/// Which direction a remote memory transfer was going.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryOperation {
    /// Transfer from the target process.
    Read,
    /// Transfer to the target process.
    Write,
}

impl fmt::Display for MemoryOperation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read => f.write_str("read"),
            Self::Write => f.write_str("write"),
        }
    }
}

/// Why the operating system refused Chronon access to the target process.
#[derive(Debug, thiserror::Error)]
pub enum PermissionDeniedCause {
    /// Chronon asked to ptrace the process it is running in. Linux always refuses that.
    #[error("a process cannot ptrace its own threads")]
    SelfPtrace,
    #[error("the operating system refused access to the target process")]
    /// The operating system denied access for an unspecified policy reason.
    Denied,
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
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Permission denied (corresponds to `PyExc_PermissionError`)
    // Displays `detail` rather than `cause`: `detail` carries the OS text that the
    // user-facing renderers print, while `cause` only classifies the denial.
    /// Access was denied by an identified policy or by the operating system.
    #[error("Permission denied: {detail}")]
    PermissionDenied {
        #[source]
        /// Machine-readable denial category.
        cause: PermissionDeniedCause,
        /// Operating-system detail shown to the user.
        detail: String,
    },

    /// A supported binary format could not be parsed.
    #[error(fmt = fmt_binary_parse)]
    BinaryParse {
        /// Format being parsed.
        format: ObjectFormat,
        /// Input path, when the data came from a named file.
        path: Option<PathBuf>,
        /// Parser failure.
        source: goblin::error::Error,
    },

    #[error("failed to parse ELF core note")]
    CoreNoteParse { source: goblin::error::Error },

    #[error("failed to parse NT_PRSTATUS thread state")]
    CoreThreadStateParse { source: scroll::Error },

    #[error("failed to parse core-file {context}")]
    CoreDataParse {
        context: String,
        source: Box<dyn StdError + Send + Sync>,
    },

    #[cfg(target_os = "linux")]
    #[error("failed to parse process mappings")]
    ProcMapsParse {
        source: crate::proc_maps::ProcMapsParseError,
    },

    #[error("integer overflow in {0}")]
    IntegerOverflow(&'static str),

    #[error("ELF library '{}' has no PT_LOAD segments", path.display())]
    CoreLibraryHasNoLoadSegments { path: PathBuf },

    #[error("ELF library extent overflow for '{}'", path.display())]
    CoreLibraryExtentOverflow { path: PathBuf },

    #[error("cannot write to a core file")]
    CoreFileWriteUnsupported,

    #[error("process watcher descriptor {descriptor} returned invalid events {events:#x}")]
    ProcessWatcherInvalidEvents { descriptor: i32, events: i16 },

    #[error("child process buffer size overflow for count {count}")]
    ChildProcessBufferOverflow { count: i32 },

    #[error("native capture is disabled")]
    NativeCaptureDisabled,

    #[error("native thread id {tid} is invalid on this platform")]
    InvalidNativeThreadId { tid: i128 },

    #[error("core-file thread id {tid} is invalid")]
    InvalidCoreThreadId { tid: i32 },

    #[error("native unwind failed")]
    NativeUnwind {
        source: Box<dyn StdError + Send + Sync>,
    },

    /// A native API returned a platform status code.
    #[error(fmt = fmt_native_operation_failed)]
    NativeOperationFailed {
        /// Operation attempted.
        operation: &'static str,
        /// Thread, port, or other numeric target, when one applies.
        target: Option<u64>,
        /// Platform status code. Zero means no failure code was available.
        code: i32,
    },

    /// Invalid data read from remote process
    #[error("Invalid data: {0}")]
    InvalidData(String),

    #[error("process ID {pid} exceeds the platform range")]
    ProcessIdOutOfRange { pid: u32 },

    /// Process not found (corresponds to `PyExc_ProcessLookupError`)
    #[error("process {pid} not found")]
    ProcessNotFound { pid: i32 },

    /// Native thread no longer exists.
    #[error("thread {tid} not found")]
    ThreadNotFound { tid: NativeThreadId },

    /// IO error.
    // Not `#[error(transparent)]`: that forwards `source()` past the `io::Error`,
    // hiding the raw errno that `find_in_chain` looks for.
    #[error("IO error: {0}")]
    Io(#[from] io::Error),

    /// Failed to read memory from remote process
    #[error("failed to read {size} bytes at address 0x{address:x}")]
    MemoryRead {
        /// Target virtual address.
        address: usize,
        /// Requested byte count.
        size: usize,
        /// Operating-system read failure.
        source: io::Error,
    },

    /// Failed to write memory to remote process
    #[error("failed to write {size} bytes at address 0x{address:x}")]
    MemoryWrite {
        /// Target virtual address.
        address: usize,
        /// Requested byte count.
        size: usize,
        /// Operating-system write failure.
        source: io::Error,
    },

    /// A read or write stopped early because the range is not fully mapped.
    ///
    /// The kernel reports success with a short count rather than an errno, so
    /// this carries no `io::Error` source.
    #[error(
        "{operation} stopped after {transferred} of {size} bytes at address 0x{address:x} (unmapped memory)"
    )]
    MemoryUnmapped {
        /// Direction of the transfer.
        operation: MemoryOperation,
        /// First target virtual address requested.
        address: usize,
        /// Requested byte count.
        size: usize,
        /// Byte count completed before the unmapped range.
        transferred: usize,
    },

    /// Buffer bounds check failed when reading a member at an offset.
    #[error(
        "{context}: buffer bounds error (offset={offset}, size={size}, buffer_len={buffer_len})"
    )]
    BufferBoundsError {
        /// Byte offset of the requested range.
        offset: usize,
        /// Requested byte count.
        size: usize,
        /// Total source-buffer length.
        buffer_len: usize,
        /// Structure or operation that supplied the range.
        context: &'static str,
    },

    /// Error with additional context describing what operation was attempted.
    /// Use `.context()` or `.with_context()` to wrap errors with context.
    /// Automatically captures the current span trace for diagnostics.
    #[error("{context}{}", SpanTraceSuffix(span_trace))]
    WithContext {
        /// Description of the failed operation.
        context: String,
        // Erased rather than `Box<Error>`: thiserror hands `source()` the box itself
        // for a sized inner type, which would defeat the `downcast_ref::<Error>()`
        // done by `find_in_chain` and by the CLI diagnostic renderer.
        /// Original error with its source chain preserved.
        source: Box<dyn StdError + Send + Sync>,
        /// Span trace captured when context was added.
        span_trace: SpanTrace,
    },
}

fn fmt_binary_parse(
    format: &ObjectFormat,
    path: &Option<PathBuf>,
    _source: &goblin::error::Error,
    f: &mut fmt::Formatter<'_>,
) -> fmt::Result {
    write!(f, "failed to parse {format}")?;
    if let Some(path) = path {
        write!(f, " file '{}'", path.display())?;
    }
    Ok(())
}

fn fmt_native_operation_failed(
    operation: &&'static str,
    target: &Option<u64>,
    code: &i32,
    f: &mut fmt::Formatter<'_>,
) -> fmt::Result {
    write!(f, "native operation {operation} failed")?;
    if let Some(target) = target {
        write!(f, " for target {target}")?;
    }
    // A zero code means the call reported failure without leaving one behind.
    // Printing it would read as KERN_SUCCESS, which is what the other producers
    // here pass on success. Every one of those guards against zero first.
    if *code != 0 {
        write!(f, " with status {code}")?;
    }
    Ok(())
}

/// Trailing span-trace block for `WithContext`. Writes nothing when no spans were captured.
struct SpanTraceSuffix<'a>(&'a SpanTrace);

impl fmt::Display for SpanTraceSuffix<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.status() == tracing_error::SpanTraceStatus::CAPTURED {
            write!(f, "\n\nSpan Trace:\n{}", self.0)?;
        }
        Ok(())
    }
}

/// Result type alias for chronon operations
pub type Result<T> = std::result::Result<T, Error>;

/// Extension trait for adding context to Results containing Error.
///
/// This provides a convenient way to add context when propagating errors,
/// using `.context("message")` or `.with_context(|| format!(...))`.
/// Adds an operation description while preserving the original source chain.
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
    pub(crate) fn memory_write(address: usize, size: usize, source: io::Error) -> Self {
        Error::MemoryWrite {
            address,
            size,
            source,
        }
    }

    /// Create an error for a remote transfer that stopped at unmapped memory.
    #[must_use]
    pub fn memory_unmapped(
        operation: MemoryOperation,
        address: usize,
        size: usize,
        transferred: usize,
    ) -> Self {
        Error::MemoryUnmapped {
            operation,
            address,
            size,
            transferred,
        }
    }

    /// Create a permission-denied error for a denial Chronon does not classify further.
    #[must_use]
    pub fn permission_denied(detail: impl Into<String>) -> Self {
        Error::PermissionDenied {
            cause: PermissionDeniedCause::Denied,
            detail: detail.into(),
        }
    }

    /// Check if this error (or any error in its chain) indicates the process is gone.
    #[must_use]
    pub fn is_process_gone(&self) -> bool {
        is_process_gone(self)
    }

    /// Check if this error (or any in chain) indicates a permission problem.
    #[must_use]
    pub fn is_permission_denied(&self) -> bool {
        is_permission_denied(self)
    }

    /// Check if a permission failure anywhere in the chain came from Chronon
    /// asking to ptrace its own process.
    #[must_use]
    pub fn is_self_ptrace_denied(&self) -> bool {
        is_self_ptrace_denied(self)
    }

    /// Get the underlying OS error code from anywhere in the chain.
    pub fn os_error_code(&self) -> Option<i32> {
        os_error_code(self)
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_error_display() {
        let err = Error::permission_denied("access denied");
        assert!(err.to_string().contains("Permission denied"));
        assert!(err.to_string().contains("access denied"));

        let err = Error::ProcessNotFound { pid: 12345 };
        assert_eq!(err.to_string(), "process 12345 not found");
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
        let err = Error::permission_denied("no access");
        assert!(err.is_permission_denied());
        assert!(!err.is_self_ptrace_denied());

        let err = Error::PermissionDenied {
            cause: PermissionDeniedCause::SelfPtrace,
            detail: "cannot ptrace own process (pid 1)".to_string(),
        }
        .with_context("failed to initialize process controller");
        assert!(err.is_self_ptrace_denied());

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
    fn test_memory_read_error() {
        let err = Error::memory_read(0x1234_5678, 64, io::Error::from_raw_os_error(libc::EFAULT));
        let msg = err.to_string();
        assert!(msg.contains("0x12345678"));
        assert!(msg.contains("64 bytes"));
    }

    #[test]
    fn unmapped_memory_error_names_the_short_count() {
        let err = Error::MemoryUnmapped {
            operation: MemoryOperation::Read,
            address: 0x7fff_0000,
            size: 4096,
            transferred: 512,
        };

        assert_eq!(
            err.to_string(),
            "read stopped after 512 of 4096 bytes at address 0x7fff0000 (unmapped memory)"
        );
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
