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

use crate::{NativeThreadId, Pid};

use arguments::format_syscall;
pub use error::{InspectorInitError, ReadErrorClass, ReadOperation, SyscallReadError};
pub use resolver::ArgumentResolutionError;
use resolver::MemoryReader;
use resolver::ThreadResolver;
use snapshot::{PreStopObservation, SyscallObserver};
pub use snapshot::{SnapshotError, SyscallCapture, SyscallSnapshot};

/// Best-effort text produced from one procfs syscall snapshot.
///
/// A partial description can be present with an argument error. This happens
/// when the syscall number and some arguments resolve before a memory read fails.
pub struct Inspection {
    /// Decoded syscall text, or `None` when the thread is not blocked in a call.
    pub description: Option<String>,
    /// The first error that prevented full argument decoding.
    pub argument_error: Option<ArgumentResolutionError>,
}

/// Syscall metadata ready to attach to one stack sample.
#[derive(Debug)]
pub struct SampledSyscall {
    /// Reconciled thread state for the sample instant.
    pub capture: SyscallCapture,
    /// Best-effort text for a blocked or recently completed call.
    pub description: Option<Box<str>>,
}

/// State retained between the pre-stop observation and the completed stop.
pub struct SyscallObservation {
    pre_stop: PreStopObservation,
    fallback: SampledSyscall,
}

impl SyscallObservation {
    #[must_use]
    pub fn thread_id(&self) -> NativeThreadId {
        self.pre_stop.thread_id
    }

    #[must_use]
    pub fn cpu_state(&self) -> crate::state::CpuState {
        self.pre_stop.cpu_state()
    }

    #[must_use]
    /// Test whether procfs placed the thread in an uninterruptible or parked state.
    pub fn is_kernel_blocked(&self) -> bool {
        self.pre_stop.is_kernel_blocked()
    }

    #[must_use]
    pub fn is_uninterruptible(&self) -> bool {
        self.pre_stop.is_uninterruptible()
    }
}

/// Coordinates procfs observations, stopped registers, and argument decoding.
pub struct SyscallSampler {
    observer: SyscallObserver,
    inspector: Option<Inspector>,
}

impl SyscallSampler {
    /// Create a sampler only when the target and profiler use the same word size.
    ///
    /// Argument decoding stays disabled if procfs cannot be opened, but syscall
    /// state capture can still continue.
    #[must_use]
    pub fn new(pid: Pid) -> Option<Self> {
        let observer = SyscallObserver::new(pid).or_else(|| {
            tracing::warn!(
                target: "chronon::syscall",
                pid = pid.as_raw(),
                "syscall capture is unavailable because the target word size could not be validated"
            );
            None
        })?;
        let inspector = match Inspector::new(pid.as_raw()) {
            Ok(inspector) => Some(inspector),
            Err(error) if error.is_target_gone() => None,
            Err(error) => {
                tracing::warn!(
                    target: "chronon::syscall",
                    pid = pid.as_raw(),
                    %error,
                    "syscall argument details are unavailable"
                );
                None
            }
        };
        Some(Self {
            observer,
            inspector,
        })
    }

    #[must_use]
    /// Read procfs immediately before the caller stops this thread.
    ///
    /// Pass the returned token to [`Self::finish`] after the stop completes.
    pub fn observe(&self, thread_id: NativeThreadId) -> SyscallObservation {
        let pre_stop = self.observer.observe(thread_id);
        let capture = pre_stop.without_ptrace();
        SyscallObservation {
            pre_stop,
            fallback: SampledSyscall {
                capture,
                description: self.describe(thread_id, capture),
            },
        }
    }

    #[must_use]
    /// Reconcile a pre-stop observation with registers captured at the stop.
    ///
    /// `stopped` is `None` when registers could not be read. Set
    /// `is_interrupt_stop` only for a stop requested by the profiler.
    pub fn finish(
        &self,
        observation: SyscallObservation,
        stopped: Option<SyscallCapture>,
        is_interrupt_stop: bool,
    ) -> SampledSyscall {
        let thread_id = observation.thread_id();
        let capture = match stopped {
            Some(stopped) => observation.pre_stop.reconcile(stopped, is_interrupt_stop),
            None => observation.fallback.capture,
        };
        if capture.snapshot().is_some()
            && capture.snapshot() == observation.fallback.capture.snapshot()
        {
            SampledSyscall {
                capture,
                ..observation.fallback
            }
        } else {
            SampledSyscall {
                capture,
                description: self.describe(thread_id, capture),
            }
        }
    }

    fn describe(&self, thread_id: NativeThreadId, capture: SyscallCapture) -> Option<Box<str>> {
        match self
            .inspector
            .as_ref()?
            .inspect_with_capture(thread_id, Some(capture))
        {
            Ok(inspection) => {
                if let Some(error) = inspection.argument_error {
                    tracing::warn!(
                        target: "chronon::syscall::arguments",
                        tid = %thread_id,
                        %error,
                        "syscall argument details are unavailable"
                    );
                }
                inspection.description.map(String::into_boxed_str)
            }
            Err(error) => {
                tracing::debug!(
                    target: "chronon::syscall::arguments",
                    tid = %thread_id,
                    %error,
                    "failed to resolve syscall arguments while thread state was stable"
                );
                None
            }
        }
    }
}

/// Reads live syscall state and resolves arguments through procfs.
///
/// The inspector caches its process-memory descriptor and reopens it after exec.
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

    fn inspect_with_capture(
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
