//! Linux blocked-syscall inspection backed by procfs.

mod arguments;
mod error;
mod resolver;
mod snapshot;

use std::cell::RefCell;
use std::fs::File;

use procfs::process::Process;
use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;

use crate::NativeThreadId;

use arguments::format_syscall;
pub use error::{InspectorInitError, ReadErrorClass, ReadOperation, SyscallReadError};
pub use resolver::ArgumentResolutionError;
use resolver::MemoryReader;
use resolver::ThreadResolver;
pub use snapshot::{
    PreStopObservation, SnapshotError, SyscallCapture, SyscallObserver, SyscallSnapshot,
};

pub struct Inspection {
    pub description: Option<String>,
    pub argument_error: Option<ArgumentResolutionError>,
}

pub struct Inspector {
    process: Process,
    memory: RefCell<MemoryReader>,
}

impl Inspector {
    /// Open the procfs handle used to inspect a live process.
    ///
    /// # Errors
    ///
    /// Returns an error when the process directory cannot be opened.
    pub fn new(pid: i32) -> Result<Self, InspectorInitError> {
        let process = Process::new(pid).map_err(|source| InspectorInitError { pid, source })?;
        Ok(Self {
            process,
            memory: RefCell::new(MemoryReader::default()),
        })
    }

    /// Read and decode one thread's current syscall snapshot.
    ///
    /// # Errors
    ///
    /// Returns a typed read error when the task or snapshot cannot be read.
    pub fn inspect(&self, thread_id: NativeThreadId) -> Result<Inspection, SyscallReadError> {
        self.inspect_with_capture(thread_id, None)
    }

    /// Read a thread's procfs snapshot, preferring registers captured with its stack.
    pub fn inspect_with_capture(
        &self,
        thread_id: NativeThreadId,
        captured: Option<SyscallCapture>,
    ) -> Result<Inspection, SyscallReadError> {
        if let Some(
            SyscallCapture::Running
            | SyscallCapture::Unavailable
            | SyscallCapture::OutsideSyscall
            | SyscallCapture::Restarted(_),
        ) = captured
        {
            return Ok(Inspection {
                description: None,
                argument_error: None,
            });
        }
        let pid = self.process.pid();
        let tid = i32::try_from(thread_id.as_u64()).map_err(|source| {
            SyscallReadError::InvalidThreadId {
                pid,
                thread_id,
                source,
            }
        })?;
        let mut task = self.open_task(pid, thread_id, tid)?;
        if let Some(capture) = captured {
            return Ok(self.describe_snapshot(&task, capture));
        }
        let syscall = match open_syscall(&task) {
            Ok(syscall) => syscall,
            // procfs owns this 0400 file by root while the target is non-dumpable
            // (PR_SET_DUMPABLE, or midway through execve), and refreshes the owner
            // only on lookup, so re-walking the path clears the denial.
            Err(Errno::ACCESS | Errno::PERM) => {
                task = self.open_task(pid, thread_id, tid)?;
                open_syscall(&task).map_err(|source| SyscallReadError::OpenSnapshot {
                    pid,
                    thread_id,
                    source,
                })?
            }
            Err(source) => {
                return Err(SyscallReadError::OpenSnapshot {
                    pid,
                    thread_id,
                    source,
                });
            }
        };
        let snapshot = SyscallCapture::from_read(File::from(syscall)).map_err(|source| {
            SyscallReadError::ParseSnapshot {
                pid,
                thread_id,
                source,
            }
        })?;

        Ok(self.describe_snapshot(&task, snapshot))
    }

    fn describe_snapshot(&self, task: &File, snapshot: SyscallCapture) -> Inspection {
        let argument_error = RefCell::new(None);
        let description = match snapshot {
            SyscallCapture::Running
            | SyscallCapture::Unavailable
            | SyscallCapture::OutsideSyscall
            | SyscallCapture::Restarted(_) => None,
            SyscallCapture::Blocked(syscall) | SyscallCapture::Completed(syscall) => {
                Some(format_syscall(
                    syscall.number,
                    syscall.argument_registers,
                    &ThreadResolver::new(self, task, &argument_error),
                ))
            }
        };
        Inspection {
            description,
            argument_error: argument_error.into_inner(),
        }
    }

    fn open_task(
        &self,
        pid: i32,
        thread_id: NativeThreadId,
        tid: i32,
    ) -> Result<File, SyscallReadError> {
        self.process
            .open_relative_flags(
                format!("task/{tid}"),
                OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            )
            .map_err(|source| SyscallReadError::OpenThread {
                pid,
                thread_id,
                source,
            })
    }
}

fn open_syscall(task: &File) -> rustix::io::Result<std::os::fd::OwnedFd> {
    rustix::fs::openat(
        task,
        "syscall",
        OFlags::RDONLY | OFlags::CLOEXEC,
        Mode::empty(),
    )
}
