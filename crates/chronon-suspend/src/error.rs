use std::fmt;

use chronon_process::NativeThreadId;

/// Failure while controlling or suspending a target process.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Process access failed in `chronon-process`.
    #[error("{0}")]
    Process(#[from] chronon_process::Error),

    /// A stop token no longer matches the controller's state for its thread.
    #[error("stop token for thread {tid} is stale")]
    StaleThreadStopToken {
        /// Thread named by the stale token.
        tid: u64,
    },

    /// The operating system did not complete an operation before its deadline.
    #[error("{operation} timed out for {target}")]
    OperationTimedOut {
        /// Operation that timed out.
        operation: &'static str,
        /// Process or thread being controlled.
        target: String,
    },

    /// A requested thread no longer exists or is not tracked.
    #[error("thread {tid} not found")]
    ThreadNotFound {
        /// Missing native thread ID.
        tid: NativeThreadId,
    },

    /// A native thread ID cannot be represented by the current platform API.
    #[error("native thread id {tid} is invalid on this platform")]
    InvalidNativeThreadId {
        /// Rejected thread ID before its platform conversion.
        tid: i128,
    },

    /// A ptrace or Mach operation returned a failure status.
    #[error(fmt = fmt_native_operation_failed)]
    NativeOperationFailed {
        /// Failed operating-system operation.
        operation: &'static str,
        /// Process, thread, port, or address passed to the operation.
        target: Option<u64>,
        /// Raw errno or Mach status code. Zero means no code was available.
        code: i32,
    },

    /// A checked conversion or counter overflowed.
    #[error("integer overflow in {0}")]
    IntegerOverflow(&'static str),

    /// An operating-system response violated its expected shape.
    #[error("Invalid data: {0}")]
    InvalidData(String),
}

impl From<chronon_process::InvalidNativeThreadId> for Error {
    fn from(error: chronon_process::InvalidNativeThreadId) -> Self {
        chronon_process::Error::from(error).into()
    }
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

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    /// Return whether the target process or thread is gone.
    #[must_use]
    pub fn is_process_gone(&self) -> bool {
        matches!(self, Self::ThreadNotFound { .. }) || chronon_process::is_process_gone(self)
    }

    /// Return whether an operating-system permission check rejected the operation.
    #[must_use]
    pub fn is_permission_denied(&self) -> bool {
        chronon_process::is_permission_denied(self)
    }

    /// Return whether a process tried to ptrace itself.
    #[must_use]
    pub fn is_self_ptrace_denied(&self) -> bool {
        chronon_process::is_self_ptrace_denied(self)
    }

    /// Return the first errno found in this error's source chain.
    #[must_use]
    pub fn os_error_code(&self) -> Option<i32> {
        chronon_process::os_error_code(self)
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
            source: std::io::Error::from_raw_os_error(libc::EPERM),
        });

        assert!(error.is_permission_denied());
        assert_eq!(error.os_error_code(), Some(libc::EPERM));
        assert!(chronon_process::error_chain(&error)
            .any(|source| source.is::<chronon_process::Error>()));
    }

    #[test]
    fn thread_not_found_remains_process_gone() {
        let error = Error::ThreadNotFound {
            tid: NativeThreadId::try_from(42_u64).unwrap(),
        };
        assert!(error.is_process_gone());
    }
}
