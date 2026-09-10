use rustix::io::Errno;

use crate::NativeThreadId;

use super::snapshot::SnapshotError;

#[derive(Debug, thiserror::Error)]
#[error("could not open `/proc/{pid}`: {source}")]
/// Failure to create a syscall inspector for a process.
pub struct InspectorInitError {
    pub(crate) pid: i32,
    #[source]
    pub(crate) source: procfs::ProcError,
}

impl InspectorInitError {
    #[must_use]
    pub fn pid(&self) -> i32 {
        self.pid
    }

    #[must_use]
    /// Test whether procfs reports that the target is gone.
    pub fn is_target_gone(&self) -> bool {
        matches!(self.source, procfs::ProcError::NotFound(_))
    }

    #[must_use]
    /// Test whether procfs denied access to the target.
    pub fn is_permission_denied(&self) -> bool {
        matches!(self.source, procfs::ProcError::PermissionDenied(_))
    }

    #[must_use]
    /// Test whether procfs reported an internal library error.
    pub fn is_internal(&self) -> bool {
        matches!(self.source, procfs::ProcError::InternalError(_))
    }
}

#[derive(Debug, PartialEq)]
/// Recovery category for a syscall read failure.
pub enum ReadErrorClass {
    /// The thread or process may have changed during the read.
    Transient,
    /// Process permissions prevent this inspection.
    PermissionDenied,
    /// The procfs library reported an internal failure.
    Internal,
    /// The thread ID cannot be represented as a Linux `pid_t`.
    InvalidThreadId,
    /// A failure that has no defined recovery policy.
    Unexpected,
}

/// Stage that failed while reading a syscall.
pub enum ReadOperation {
    /// Convert the public thread ID to a Linux `pid_t`.
    ConvertThreadId,
    /// Open the thread directory below `/proc/PID/task`.
    OpenThread,
    /// Open the thread's `syscall` file.
    OpenSnapshot,
    /// Read and parse the `syscall` file.
    ParseSnapshot,
}

/// Failure to read one thread's syscall state.
///
/// Call [`Self::class`] to choose retry and reporting policy. The source error
/// stays available for diagnostics.
#[derive(Debug, thiserror::Error)]
pub enum SyscallReadError {
    /// The thread ID cannot fit in a Linux `pid_t`.
    #[error("native thread ID {thread_id} does not fit in a Linux pid_t: {source}")]
    InvalidThreadId {
        pid: i32,
        thread_id: NativeThreadId,
        #[source]
        source: std::num::TryFromIntError,
    },
    /// The thread disappeared or its procfs directory could not be opened.
    #[error("could not open `/proc/{pid}/task/{thread_id}`: {source}")]
    OpenThread {
        pid: i32,
        thread_id: NativeThreadId,
        #[source]
        source: procfs::ProcError,
    },
    /// The procfs syscall snapshot could not be opened.
    #[error("could not open `/proc/{pid}/task/{thread_id}/syscall`: {source}")]
    OpenSnapshot {
        pid: i32,
        thread_id: NativeThreadId,
        #[source]
        source: Errno,
    },
    /// The procfs snapshot was incomplete or invalid.
    #[error("could not parse `/proc/{pid}/task/{thread_id}/syscall`: {source}")]
    ParseSnapshot {
        pid: i32,
        thread_id: NativeThreadId,
        #[source]
        source: SnapshotError,
    },
}

impl SyscallReadError {
    #[must_use]
    pub fn pid(&self) -> i32 {
        match self {
            Self::InvalidThreadId { pid, .. }
            | Self::OpenThread { pid, .. }
            | Self::OpenSnapshot { pid, .. }
            | Self::ParseSnapshot { pid, .. } => *pid,
        }
    }

    #[must_use]
    pub fn thread_id(&self) -> NativeThreadId {
        match self {
            Self::InvalidThreadId { thread_id, .. }
            | Self::OpenThread { thread_id, .. }
            | Self::OpenSnapshot { thread_id, .. }
            | Self::ParseSnapshot { thread_id, .. } => *thread_id,
        }
    }

    #[must_use]
    pub fn operation(&self) -> ReadOperation {
        match self {
            Self::InvalidThreadId { .. } => ReadOperation::ConvertThreadId,
            Self::OpenThread { .. } => ReadOperation::OpenThread,
            Self::OpenSnapshot { .. } => ReadOperation::OpenSnapshot,
            Self::ParseSnapshot { .. } => ReadOperation::ParseSnapshot,
        }
    }

    #[must_use]
    /// Classify errors for retry and reporting policy without discarding the source.
    pub fn class(&self) -> ReadErrorClass {
        match self {
            Self::InvalidThreadId { .. } => ReadErrorClass::InvalidThreadId,
            Self::OpenThread { source, .. } => match source {
                procfs::ProcError::NotFound(_) | procfs::ProcError::Incomplete(_) => {
                    ReadErrorClass::Transient
                }
                procfs::ProcError::Io(source, _)
                    if source.kind() == std::io::ErrorKind::Interrupted
                        || source.raw_os_error() == Some(libc::ESRCH) =>
                {
                    ReadErrorClass::Transient
                }
                procfs::ProcError::PermissionDenied(_) => ReadErrorClass::PermissionDenied,
                procfs::ProcError::InternalError(_) => ReadErrorClass::Internal,
                procfs::ProcError::Io(_, _) | procfs::ProcError::Other(_) => {
                    ReadErrorClass::Unexpected
                }
            },
            Self::OpenSnapshot { source, .. } => {
                if matches!(*source, Errno::NOENT | Errno::SRCH | Errno::INTR) {
                    ReadErrorClass::Transient
                } else if matches!(*source, Errno::ACCESS | Errno::PERM) {
                    ReadErrorClass::PermissionDenied
                } else {
                    ReadErrorClass::Unexpected
                }
            }
            Self::ParseSnapshot { source, .. } => match source {
                SnapshotError::Incomplete(_) => ReadErrorClass::Transient,
                SnapshotError::Read(source)
                    if source.kind() == std::io::ErrorKind::Interrupted
                        || source.raw_os_error() == Some(libc::ESRCH) =>
                {
                    ReadErrorClass::Transient
                }
                SnapshotError::Read(source)
                    if source.kind() == std::io::ErrorKind::PermissionDenied =>
                {
                    ReadErrorClass::PermissionDenied
                }
                SnapshotError::Read(_) | SnapshotError::Invalid { .. } => {
                    ReadErrorClass::Unexpected
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{InspectorInitError, ReadErrorClass, SyscallReadError};
    use crate::NativeThreadId;
    use procfs::ProcError;
    use std::error::Error;
    use std::num::NonZeroU64;
    use std::path::PathBuf;

    fn thread_id(id: u64) -> NativeThreadId {
        NativeThreadId::new(NonZeroU64::new(id).unwrap())
    }

    #[test]
    fn initialization_error_preserves_context_and_source() {
        // GIVEN
        let error = InspectorInitError {
            pid: 42,
            source: ProcError::PermissionDenied(Some(PathBuf::from("/proc/42"))),
        };

        // WHEN
        let message = error.to_string();
        let source = error.source().unwrap().to_string();

        // THEN
        assert_eq!(
            message,
            "could not open `/proc/42`: Permission Denied: /proc/42"
        );
        assert_eq!(source, "Permission Denied: /proc/42");
        assert!(error.is_permission_denied());
    }

    #[test]
    fn read_errors_classify_recovery_without_losing_sources() {
        // GIVEN
        let tid = thread_id(43);
        let transient = SyscallReadError::OpenThread {
            pid: 42,
            thread_id: tid,
            source: ProcError::NotFound(None),
        };
        let denied = SyscallReadError::OpenSnapshot {
            pid: 42,
            thread_id: tid,
            source: rustix::io::Errno::ACCESS,
        };

        // WHEN
        let transient_class = transient.class();
        let denied_class = denied.class();

        // THEN
        assert_eq!(transient_class, ReadErrorClass::Transient);
        assert_eq!(denied_class, ReadErrorClass::PermissionDenied);
        assert!(denied.source().is_some());
    }
}
