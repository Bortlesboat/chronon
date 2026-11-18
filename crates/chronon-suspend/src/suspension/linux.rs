//! Process controller with seize-once pattern for efficient ptrace control.
//!
//! `ProcessController` seizes threads once at startup and uses
//! `PTRACE_INTERRUPT` for subsequent stops.
//!
//! Threads are discovered structurally from `/proc/PID/task`. New threads are
//! explicitly seized on demand or at a bounded cadence while sampling.
//!
//! Group-stops (from SIGSTOP/SIGTSTP/SIGTTIN/SIGTTOU) require `PTRACE_LISTEN`
//! instead of `PTRACE_CONT` for seized threads. The wait status distinguishes
//! their `PTRACE_EVENT_STOP` from signal-delivery stops.

mod detach;
mod ptrace_wait;
mod reap;

pub use reap::{reap_process, ReapProcessOutcome};

use ptrace_wait::{
    map_proc_task_read_error, ptrace_error, ptrace_listen, thread_is_terminal, thread_is_zombie,
    waitpid_tid_only,
};

use crate::{Error, ProcessExit, Result};
use chronon_process::NativeThreadId;
use nix::sys::ptrace;
use nix::sys::signal::Signal;
use nix::sys::wait::{WaitPidFlag, WaitStatus};
use nix::unistd::Pid;
use std::collections::BTreeMap;
use std::io::Write;
use std::marker::PhantomData;
use std::os::unix::ffi::OsStrExt;
use std::rc::Rc;
use std::time::{Duration, Instant};
use tracing::{debug, trace};

use super::{next_controller_id, ControllerLivenessHint, StopReason, ThreadStopped};

/// `PTRACE_EVENT_STOP` (value 128) - not exposed in libc.
const PTRACE_EVENT_STOP: i32 = 128;

/// Upper bound for waiting a specific thread to stop after `PTRACE_INTERRUPT`.
///
/// A timeout here does not mean the interrupt was lost. Under
/// `PTRACE_SEIZE`/`PTRACE_INTERRUPT`, a tracee stuck in kernel space can still
/// be considered "running" for ptrace purposes, and the stop may be reported
/// only after that kernel wait unwinds. This can happen with uninterruptible
/// waits in the storage, filesystem, or network stack (for example blocked
/// disk I/O, some FUSE/NFS waits, or similar `D`-state sleeps). Callers must
/// therefore preserve ownership of the in-flight stop and recover it later
/// rather than issuing a second interrupt.
const STOP_WAIT_TIMEOUT: Duration = Duration::from_millis(250);

/// Initial wait used by sampling before handing an in-flight stop back as
/// pending. The same stop generation remains queued and later calls poll it.
const DEFERRED_STOP_WAIT_TIMEOUT: Duration = Duration::from_millis(1);

const THREAD_DISCOVERY_INTERVAL: Duration = Duration::from_millis(10);

/// Per-thread ptrace state.
///
/// ```text
/// Running --(PTRACE_INTERRUPT)--> PendingStop
/// PendingStop --(waitpid stop)--> Stopped
/// Stopped --(continue_thread)--> Running
/// Running/PendingStop/Stopped --(terminal wait)--> [removed from map]
/// ```
#[derive(Clone, Copy)]
enum ThreadState {
    Running { generation: u64 },
    PendingStop { generation: u64 },
    Stopped { reason: StopReason, generation: u64 },
}

/// Ptrace wait result after removing events that do not change ownership.
enum WaitStatusKind {
    Stop { pid: Pid, reason: StopReason },
    Terminal { tid: i32, exit: ProcessExit },
    Ignored,
}

/// Whether a seize established ownership or raced with thread exit.
enum SeizeOutcome {
    Seized,
    Gone,
}

/// Rules that differ between the first task scan and later refreshes.
enum ThreadScan {
    Initial,
    Refresh,
}

/// Result of a sampling stop that may still be queued in the kernel.
#[derive(Debug)]
pub enum DeferredThreadStop {
    /// The thread stopped within the initial wait budget.
    Stopped(ThreadStopped),
    /// The stop is still pending with this generation.
    Pending(u64),
}

/// Result of resolving an ambiguous ESRCH from a resume request.
enum ResumeAfterEsrch {
    Resumed,
    Gone,
}

#[must_use]
/// Owns ptrace state for every seized thread in one Linux process.
///
/// The controller keeps threads seized between samples. Drop retries until
/// every tracked thread is detached or gone, so an accepted interrupt cannot
/// arrive after its owner has been discarded. Unlike [`Self::detach`], Drop
/// has no deadline. It can block indefinitely if a target cannot be detached,
/// for example because it remains in an uninterruptible kernel wait.
///
/// A controller cannot move to another thread because Linux associates ptrace
/// wait ownership with the tracer thread.
///
/// ```compile_fail
/// use chronon_suspend::ProcessController;
///
/// let controller = ProcessController::new(1234);
/// std::thread::spawn(move || drop(controller));
/// ```
pub struct ProcessController {
    controller_id: u64,
    next_stop_generation: u64,
    exec_generation: u64,
    pid: i32,
    threads: BTreeMap<i32, ThreadState>,
    poll_tids: Vec<i32>,
    next_thread_discovery: Option<Instant>,
    root_process_exit: Option<ProcessExit>,
    #[cfg(test)]
    test_detach_errno: BTreeMap<i32, nix::errno::Errno>,
    #[cfg(test)]
    test_continue_errno: BTreeMap<i32, nix::errno::Errno>,
    #[cfg(test)]
    test_continue_calls: Vec<(i32, Option<Signal>)>,
    #[cfg(test)]
    test_stop_delay: BTreeMap<i32, Option<Instant>>,
    #[cfg(test)]
    test_seize_errno: BTreeMap<i32, nix::errno::Errno>,
    #[cfg(test)]
    test_task_read_errno: Option<i32>,
    _not_send: PhantomData<Rc<()>>,
}

impl ProcessController {
    /// Create an unattached controller for `pid`.
    pub fn new(pid: i32) -> Self {
        Self {
            controller_id: next_controller_id(),
            next_stop_generation: 1,
            exec_generation: 0,
            pid,
            threads: BTreeMap::new(),
            poll_tids: Vec::new(),
            next_thread_discovery: None,
            root_process_exit: None,
            #[cfg(test)]
            test_detach_errno: BTreeMap::new(),
            #[cfg(test)]
            test_continue_errno: BTreeMap::new(),
            #[cfg(test)]
            test_continue_calls: Vec::new(),
            #[cfg(test)]
            test_stop_delay: BTreeMap::new(),
            #[cfg(test)]
            test_seize_errno: BTreeMap::new(),
            #[cfg(test)]
            test_task_read_errno: None,
            _not_send: PhantomData,
        }
    }

    fn record_root_process_exit(&mut self, tid: i32, exit: ProcessExit) {
        if tid == self.pid && self.root_process_exit.is_none() {
            self.root_process_exit = Some(exit);
        }
    }

    fn record_terminal_wait_status(&mut self, status: WaitStatus) -> Option<(i32, ProcessExit)> {
        let (tid, exit) = ProcessExit::from_wait_status_with_pid(status)?;
        self.record_root_process_exit(tid, exit);
        Some((tid, exit))
    }

    /// Detach all tracked threads and return any root exit seen while detaching.
    pub fn detach_and_take_root_process_exit(&mut self) -> Result<Option<ProcessExit>> {
        self.detach()?;
        Ok(self.root_process_exit.take())
    }

    /// Resume and detach all tracked threads.
    ///
    /// Uses a deadline based on the tracked thread count. Threads that cannot
    /// be detached remain tracked after an error so this call can be retried.
    /// Dropping the controller continues cleanup without a deadline.
    pub fn detach(&mut self) -> Result<()> {
        self.detach_all()
    }

    #[cfg(not(test))]
    fn waitpid_observed_tid(
        &self,
        tid: i32,
        flags: Option<WaitPidFlag>,
    ) -> nix::Result<WaitStatus> {
        waitpid_tid_only(Pid::from_raw(tid), flags)
    }

    #[cfg(not(test))]
    fn getsiginfo_observed_tid(&self, tid: i32) -> nix::Result<libc::siginfo_t> {
        ptrace::getsiginfo(Pid::from_raw(tid))
    }

    #[cfg(test)]
    fn set_detach_errno_for_test(&mut self, tid: i32, errno: nix::errno::Errno) {
        self.test_detach_errno.insert(tid, errno);
    }

    #[cfg(test)]
    fn set_continue_errno_for_test(&mut self, tid: i32, errno: nix::errno::Errno) {
        self.test_continue_errno.insert(tid, errno);
    }

    fn transition_to_stopped(
        &mut self,
        tid: i32,
        generation: u64,
        reason: StopReason,
    ) -> Result<ThreadStopped> {
        self.threads
            .insert(tid, ThreadState::Stopped { reason, generation });
        Ok(ThreadStopped::new_with_reason(
            NativeThreadId::try_from(tid)?,
            generation,
            self.controller_id,
            reason,
        ))
    }

    fn pending_stop_generation(&self, tid: i32) -> Option<u64> {
        match self.threads.get(&tid) {
            Some(ThreadState::PendingStop { generation }) => Some(*generation),
            _ => None,
        }
    }

    fn request_stop_if_running(&mut self, tid: i32) -> Result<u64> {
        match self.threads.get(&tid).copied() {
            Some(ThreadState::Running { .. }) => {
                let next_generation = self.next_stop_generation;
                self.next_stop_generation = self
                    .next_stop_generation
                    .checked_add(1)
                    .ok_or(Error::IntegerOverflow("thread stop generation"))?;
                let nix_tid = Pid::from_raw(tid);
                trace!(target: "chronon::ptrace::thread", tid, "sending PTRACE_INTERRUPT");
                match ptrace::interrupt(nix_tid) {
                    Ok(()) => {
                        self.threads.insert(
                            tid,
                            ThreadState::PendingStop {
                                generation: next_generation,
                            },
                        );
                        Ok(next_generation)
                    }
                    Err(nix::errno::Errno::ESRCH) => {
                        // ESRCH can race a terminal wait status. Drain that status
                        // before deciding that the thread is gone.
                        self.drain_one_thread(tid)?;
                        if !self.threads.contains_key(&tid) {
                            return Err(Error::ThreadNotFound {
                                tid: NativeThreadId::try_from(tid)?,
                            });
                        }
                        Err(ptrace_error(
                            format!("interrupt thread {tid}: thread is not in a ptrace-stop"),
                            nix::errno::Errno::ESRCH,
                        ))
                    }
                    Err(error) => Err(ptrace_error(format!("interrupt thread {tid}"), error)),
                }
            }
            Some(ThreadState::PendingStop { generation })
            | Some(ThreadState::Stopped { generation, .. }) => Ok(generation),
            None => Err(Error::ThreadNotFound {
                tid: NativeThreadId::try_from(tid)?,
            }),
        }
    }

    fn drain_threads_after_process_exit(&mut self) {
        let tids: Vec<i32> = self.threads.keys().copied().collect();
        for tid in tids {
            if let Err(error) = self.drain_one_thread(tid) {
                debug!(target: "chronon::ptrace::drain", tid, %error, "failed to drain exited thread");
            }
        }
    }

    #[must_use]
    pub(super) fn liveness_hint(&self) -> ControllerLivenessHint {
        if self.threads.is_empty() {
            ControllerLivenessHint::TrackedThreadsGone
        } else {
            ControllerLivenessHint::AliveOrUnknown
        }
    }

    /// Return currently tracked thread IDs.
    ///
    /// # Errors
    /// Returns an error if thread enumeration fails.
    pub fn enumerate_threads(&self) -> Result<Vec<NativeThreadId>> {
        self.threads
            .keys()
            .copied()
            .map(|tid| NativeThreadId::try_from(tid).map_err(Into::into))
            .collect()
    }

    /// Seize every current thread and add it to the controller.
    ///
    /// Thread creation can race with this scan. Later sampling calls scan
    /// again at a fixed rate to find tasks that this scan missed.
    pub fn seize_all_threads(&mut self) -> Result<()> {
        if self.threads.is_empty() {
            self.seize_one_thread(self.pid)?;
        }
        self.seize_untracked_threads(ThreadScan::Initial)?;
        if self.threads.is_empty() {
            return Err(chronon_process::Error::ProcessNotFound { pid: self.pid }.into());
        }
        self.next_thread_discovery = Some(Instant::now() + THREAD_DISCOVERY_INTERVAL);
        debug!(
            target: "chronon::ptrace::attach",
            pid = self.pid,
            tracked_threads = self.threads.len(),
            "ptrace attach thread seize complete"
        );
        Ok(())
    }
    fn seize_one_thread(&mut self, tid: i32) -> Result<SeizeOutcome> {
        #[cfg(test)]
        if let Some(errno) = self.test_seize_errno.remove(&tid) {
            return Err(ptrace_error(format!("seize thread {tid}"), errno));
        }
        // The fixed prefix and two signed i32 values fit without heap storage.
        let mut task_buffer = [0; 40];
        let capacity = task_buffer.len();
        let mut remaining = &mut task_buffer[..];
        write!(remaining, "/proc/{}/task/{tid}", self.pid).map_err(chronon_process::Error::from)?;
        let len = capacity - remaining.len();
        let task_path = std::ffi::OsStr::from_bytes(&task_buffer[..len]);
        match std::fs::metadata(task_path) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(SeizeOutcome::Gone);
            }
            Err(error) => {
                return Err(map_proc_task_read_error(
                    self.pid,
                    &task_path.to_string_lossy(),
                    error,
                ));
            }
        }

        let nix_tid = Pid::from_raw(tid);

        match ptrace::seize(nix_tid, ptrace::Options::PTRACE_O_TRACEEXEC) {
            Ok(()) => {
                debug!(target: "chronon::ptrace::thread", tid, "seize successful");
            }
            Err(nix::errno::Errno::ESRCH) => {
                debug!(target: "chronon::ptrace::thread", tid, "thread exited before seize, skipping");
                return Ok(SeizeOutcome::Gone);
            }
            Err(nix::errno::Errno::EPERM) => {
                if thread_is_terminal(self.pid, tid) {
                    return Ok(SeizeOutcome::Gone);
                }
                let is_self = self.pid == chronon_process::process_id_from_u32(std::process::id())?;
                if is_self {
                    return Err(chronon_process::Error::PermissionDenied {
                        cause: chronon_process::PermissionDeniedCause::SelfPtrace,
                        detail: format!(
                            "cannot ptrace own process (pid {}): a process cannot ptrace \
                             its own threads. Use native=True only when profiling a \
                             different process",
                            self.pid,
                        ),
                    }
                    .into());
                }
                // EPERM here commonly means either ptrace policy blocked the
                // attach, or another tracer is still attached to the target.
                return Err(chronon_process::Error::permission_denied(format!(
                    "ptrace seize failed for tid {tid} in pid {} (EPERM). \
                     The target may already be traced, or the kernel may be \
                     denying ptrace access.\nCheck /proc/sys/kernel/yama/ptrace_scope, \
                     CAP_SYS_PTRACE / sudo, and whether another tracer is still \
                     attached.",
                    self.pid,
                ))
                .into());
            }
            Err(error) => {
                return Err(ptrace_error(format!("seize thread {tid}"), error));
            }
        }
        self.threads
            .insert(tid, ThreadState::Running { generation: 0 });
        Ok(SeizeOutcome::Seized)
    }

    fn seize_untracked_threads(&mut self, scan: ThreadScan) -> Result<()> {
        let fail_on_error = matches!(scan, ThreadScan::Initial);
        let path = format!("/proc/{}/task", self.pid);
        let entries =
            std::fs::read_dir(&path).map_err(|e| map_proc_task_read_error(self.pid, &path, e))?;
        #[cfg(test)]
        let entries = self
            .test_task_read_errno
            .take()
            .map(|errno| Err(std::io::Error::from_raw_os_error(errno)))
            .into_iter()
            .chain(entries);
        let mut scan_error = None;
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    let error = map_proc_task_read_error(self.pid, &path, error);
                    if fail_on_error {
                        return Err(error);
                    }
                    scan_error = Some(error);
                    continue;
                }
            };
            let Some(tid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse().ok())
            else {
                continue;
            };
            if self.threads.contains_key(&tid) {
                continue;
            }
            if let Err(error) = self.seize_one_thread(tid) {
                if fail_on_error {
                    return Err(error);
                }
                debug!(target: "chronon::ptrace::attach", tid, %error, "failed to seize thread from task scan");
                scan_error = Some(error);
            }
        }
        scan_error.map_or(Ok(()), Err)
    }

    fn discover_new_threads(&mut self) -> Result<()> {
        if self.next_thread_discovery.is_none() {
            return Ok(());
        }

        if self.root_process_exit.is_some() || self.threads.is_empty() {
            self.next_thread_discovery = None;
            return Ok(());
        }
        self.next_thread_discovery = Some(Instant::now() + THREAD_DISCOVERY_INTERVAL);

        self.seize_untracked_threads(ThreadScan::Refresh)
    }

    /// Stop a seized thread and wait for its matching ptrace event.
    ///
    /// A timed-out interrupt stays pending. A later call waits for the same
    /// stop instead of sending another interrupt.
    pub fn stop_thread(&mut self, native_tid: NativeThreadId) -> Result<ThreadStopped> {
        let tid = i32::try_from(native_tid.as_u64()).map_err(|_| Error::InvalidNativeThreadId {
            tid: i128::from(native_tid.as_u64()),
        })?;
        let generation = match self.threads.get(&tid).copied() {
            Some(ThreadState::Stopped { reason, generation }) => {
                trace!(target: "chronon::ptrace::thread", tid, ?reason, "thread already stopped");
                return Ok(ThreadStopped::new_with_reason(
                    native_tid,
                    generation,
                    self.controller_id,
                    reason,
                ));
            }
            Some(ThreadState::PendingStop { generation }) => generation,
            Some(ThreadState::Running { .. }) => self.request_stop_if_running(tid)?,
            None => return Err(Error::ThreadNotFound { tid: native_tid }),
        };

        match self.wait_for_owned_stop_configured(tid, generation, STOP_WAIT_TIMEOUT)? {
            DeferredThreadStop::Stopped(stopped) => Ok(stopped),
            DeferredThreadStop::Pending(_) => Err(Error::OperationTimedOut {
                operation: "wait for PTRACE_INTERRUPT",
                target: format!("thread {tid}"),
            }),
        }
    }

    /// Stop a thread for sampling without repeatedly waiting on an already
    /// queued `PTRACE_INTERRUPT`.
    /// Seizes newly observed tasks without waiting for periodic discovery.
    pub fn stop_thread_deferred(
        &mut self,
        native_tid: NativeThreadId,
    ) -> Result<DeferredThreadStop> {
        self.stop_thread_deferred_with_timeout(native_tid, DEFERRED_STOP_WAIT_TIMEOUT)
    }

    /// Queue a sampling stop without waiting for a running thread to report it.
    pub fn queue_thread_stop(&mut self, native_tid: NativeThreadId) -> Result<DeferredThreadStop> {
        self.stop_thread_deferred_with_timeout(native_tid, Duration::ZERO)
    }

    fn stop_thread_deferred_with_timeout(
        &mut self,
        native_tid: NativeThreadId,
        initial_timeout: Duration,
    ) -> Result<DeferredThreadStop> {
        let tid = i32::try_from(native_tid.as_u64()).map_err(|_| Error::InvalidNativeThreadId {
            tid: i128::from(native_tid.as_u64()),
        })?;
        if !self.threads.contains_key(&tid)
            && matches!(self.seize_one_thread(tid)?, SeizeOutcome::Gone)
        {
            return Err(Error::ThreadNotFound { tid: native_tid });
        }
        let (generation, timeout) = match self.threads.get(&tid).copied() {
            Some(ThreadState::Stopped { reason, generation }) => {
                trace!(target: "chronon::ptrace::thread", tid, ?reason, "thread already stopped");
                return Ok(DeferredThreadStop::Stopped(ThreadStopped::new_with_reason(
                    native_tid,
                    generation,
                    self.controller_id,
                    reason,
                )));
            }
            Some(ThreadState::PendingStop { generation }) => (generation, Duration::ZERO),
            Some(ThreadState::Running { .. }) => {
                (self.request_stop_if_running(tid)?, initial_timeout)
            }
            None => return Err(Error::ThreadNotFound { tid: native_tid }),
        };

        let stop = self.wait_for_owned_stop_configured(tid, generation, timeout)?;
        if matches!(stop, DeferredThreadStop::Pending(_)) && !timeout.is_zero() {
            self.log_pending_task_state(tid);
        }
        Ok(stop)
    }

    /// Whether this controller already owns a pending or completed stop for `native_tid`.
    #[must_use]
    pub fn has_outstanding_stop(&self, native_tid: NativeThreadId) -> bool {
        i32::try_from(native_tid.as_u64()).ok().is_some_and(|tid| {
            matches!(
                self.threads.get(&tid),
                Some(ThreadState::PendingStop { .. } | ThreadState::Stopped { .. })
            )
        })
    }

    /// Nonblockingly resume stops that were already requested by this controller.
    ///
    /// This never sends a new `PTRACE_INTERRUPT`.
    pub fn release_outstanding_stops(&mut self) -> Result<()> {
        let mut first_error = None;
        let tids: Vec<_> = self
            .threads
            .iter()
            .filter_map(|(&tid, state)| {
                matches!(
                    state,
                    ThreadState::PendingStop { .. } | ThreadState::Stopped { .. }
                )
                .then_some(tid)
            })
            .collect();
        for tid in tids {
            let native_tid = NativeThreadId::try_from(tid)?;
            // An earlier exec event can retire another TID in this snapshot.
            // Cleanup must not seize a task or request another interrupt.
            if !self.has_outstanding_stop(native_tid) {
                continue;
            }
            match self.stop_thread_deferred(native_tid) {
                Ok(DeferredThreadStop::Stopped(stopped)) => {
                    if let Err(error) = self.continue_thread(stopped, None) {
                        first_error.get_or_insert(error);
                    }
                }
                Ok(DeferredThreadStop::Pending(_)) | Err(Error::ThreadNotFound { .. }) => {}
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    /// Poll every tracked TID, then release outstanding stops without waiting.
    ///
    /// Use this during paused sampling, error handling and shutdown. Normal
    /// sample completion should use [`Self::release_outstanding_stops`] to
    /// avoid polling threads with no known outstanding stop.
    ///
    /// Both phases run even if draining fails. Returns the first drain error,
    /// or the first release error if draining succeeded. This never requests
    /// a new interrupt. Delayed stops can remain pending after this pass and
    /// must be handled by later cleanup or detach attempts.
    pub fn drain_and_release_outstanding_stops(&mut self) -> Result<()> {
        let drain_error = self.drain_events_internal().err();
        let release_error = self.release_outstanding_stops().err();
        drain_error.or(release_error).map_or(Ok(()), Err)
    }

    /// Run [`Self::drain_and_release_outstanding_stops`] after a failed sample.
    ///
    /// A cleanup failure is logged rather than returned so it does not
    /// replace the error that ended the sample.
    pub fn release_outstanding_stops_after_error(&mut self) {
        if let Err(error) = self.drain_and_release_outstanding_stops() {
            tracing::warn!(
                target: "chronon::ptrace::thread",
                %error,
                "failed to drain and release sampling stops after an unwind error"
            );
        }
    }

    /// Resume a thread previously stopped by this controller.
    ///
    /// Pass `None` to re-deliver the signal that caused a
    /// `StopReason::Signal` stop, or `Some(sig)` to override it. Signal
    /// suppression is not currently supported.
    pub fn continue_thread(
        &mut self,
        stopped: ThreadStopped,
        signal: Option<Signal>,
    ) -> Result<()> {
        if !stopped.belongs_to(self.controller_id) {
            return Err(Error::StaleThreadStopToken {
                tid: stopped.tid().as_u64(),
            });
        }
        let native_tid = stopped.tid();
        let tid = i32::try_from(native_tid.as_u64()).map_err(|_| Error::InvalidNativeThreadId {
            tid: i128::from(native_tid.as_u64()),
        })?;
        let generation = stopped.generation();
        let nix_tid = Pid::from_raw(tid);

        let reason = match self.threads.get(&tid) {
            Some(ThreadState::Stopped {
                reason,
                generation: current_generation,
            }) if *current_generation == generation => *reason,
            _ => {
                return Err(Error::StaleThreadStopToken { tid: tid as u64 });
            }
        };

        let resume_result = if matches!(reason, StopReason::GroupStop) {
            // PTRACE_LISTEN keeps a group-stopped tracee from executing while it
            // waits for SIGCONT.
            trace!(target: "chronon::ptrace::thread", tid, "resuming group-stopped thread with PTRACE_LISTEN");
            ptrace_listen(nix_tid)
        } else {
            let resume_signal = signal.or(match reason {
                StopReason::Signal(sig) => Some(sig),
                _ => None,
            });

            trace!(target: "chronon::ptrace::thread", tid, ?resume_signal, "resuming thread with PTRACE_CONT");
            #[cfg(test)]
            self.test_continue_calls.push((tid, resume_signal));
            #[cfg(test)]
            let result = self
                .test_continue_errno
                .remove(&tid)
                .map_or_else(|| ptrace::cont(nix_tid, resume_signal), Err);
            #[cfg(not(test))]
            let result = ptrace::cont(nix_tid, resume_signal);
            result
        };

        match resume_result {
            Ok(()) => {
                self.threads
                    .insert(tid, ThreadState::Running { generation });
                Ok(())
            }
            Err(nix::errno::Errno::ESRCH) => {
                self.finish_resume_after_esrch(tid, native_tid, generation)
            }
            Err(error) => {
                let operation = if matches!(reason, StopReason::GroupStop) {
                    "listen on thread"
                } else {
                    "continue thread"
                };
                Err(ptrace_error(format!("{operation} {tid}"), error))
            }
        }
    }

    /// Drain pending ptrace events and terminal wait statuses.
    ///
    /// Uses non-blocking, exact-TID `waitpid` calls to preserve status ownership.
    /// # Errors
    ///
    /// Returns an error if the underlying `waitpid` call fails with an
    /// unrecoverable errno (anything other than `EINTR` or `ECHILD`).
    fn drain_events_internal(&mut self) -> Result<()> {
        // Poll each known thread individually to avoid stealing events from
        // other ProcessController instances sharing the same tracer process
        // (e.g. parallel tests). Using waitpid(-pgid) can consume ptrace stops
        // belonging to a different controller and resume threads it shouldn't.
        let mut tids = std::mem::take(&mut self.poll_tids);
        tids.extend(self.threads.keys().copied());
        let mut first_error = None;
        for &tid in &tids {
            if let Err(error) = self.drain_one_thread(tid) {
                first_error.get_or_insert(error);
            }
        }
        // A non-leader exec reports its event under the leader TID even if
        // that leader was no longer tracked when the worker entered execve.
        if !self.threads.contains_key(&self.pid) {
            if let Err(error) = self.drain_one_thread(self.pid) {
                first_error.get_or_insert(error);
            }
        }

        tids.clear();
        self.poll_tids = tids;
        first_error.map_or(Ok(()), Err)
    }

    fn drain_one_thread(&mut self, tid: i32) -> Result<()> {
        loop {
            let status = match self
                .waitpid_observed_tid(tid, Some(WaitPidFlag::WNOHANG | WaitPidFlag::__WALL))
            {
                Ok(WaitStatus::StillAlive) => return Ok(()),
                Err(nix::errno::Errno::ECHILD) => {
                    self.threads.remove(&tid);
                    return Ok(());
                }
                Ok(status) => status,
                Err(nix::errno::Errno::EINTR) => continue,
                Err(error) => {
                    return Err(ptrace_error(format!("wait for thread {tid}"), error));
                }
            };

            return self.dispatch_drain_status(tid, status);
        }
    }

    /// Consume pending ptrace events and periodically discover new threads.
    pub fn drain_events(&mut self) -> Result<()> {
        self.drain_events_internal()?;
        if self
            .next_thread_discovery
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            return match self.discover_new_threads() {
                Ok(()) => Ok(()),
                Err(error) => {
                    debug!(
                        target: "chronon::ptrace::discover",
                        pid = self.pid,
                        %error,
                        "periodic thread discovery failed"
                    );
                    Ok(())
                }
            };
        }
        Ok(())
    }

    fn dispatch_drain_status(&mut self, tid: i32, status: WaitStatus) -> Result<()> {
        self.observe_exec_event(tid, status)?;
        let pending_generation = self.pending_stop_generation(tid);

        match self.classify_wait_status(tid, status) {
            WaitStatusKind::Stop { pid, reason } => {
                if let Some(generation) = pending_generation {
                    self.transition_to_stopped(tid, generation, reason)?;
                    return Ok(());
                }
                if matches!(status, WaitStatus::PtraceEvent(_, _, PTRACE_EVENT_STOP)) {
                    trace!(target: "chronon::ptrace::drain", tid, ?reason, "PTRACE_EVENT_STOP");
                }
                self.resume_unsolicited_stop(tid, pid, reason)
            }
            WaitStatusKind::Terminal {
                tid: exited_tid,
                exit,
            } => {
                self.record_root_process_exit(exited_tid, exit);
                trace!(target: "chronon::ptrace::drain", tid = exited_tid, ?status, "thread exited");
                self.threads.remove(&exited_tid);
                Ok(())
            }
            WaitStatusKind::Ignored => Ok(()),
        }
    }

    /// Return the number of observed process image transitions.
    pub fn exec_generation(&self) -> u64 {
        self.exec_generation
    }

    fn observe_exec_event(&mut self, waited_tid: i32, status: WaitStatus) -> Result<()> {
        let WaitStatus::PtraceEvent(pid, _, libc::PTRACE_EVENT_EXEC) = status else {
            return Ok(());
        };
        if pid.as_raw() != waited_tid {
            return Ok(());
        }
        let old_tid = ptrace::getevent(pid)
            .map_err(|error| ptrace_error(format!("read exec event for thread {pid}"), error))?;
        let old_tid =
            i32::try_from(old_tid).map_err(|_| Error::IntegerOverflow("exec thread ID"))?;
        self.exec_generation = self
            .exec_generation
            .checked_add(1)
            .ok_or(Error::IntegerOverflow("exec generation"))?;
        if old_tid != pid.as_raw() {
            self.threads.remove(&old_tid);
        }
        if !matches!(
            self.threads.get(&pid.as_raw()),
            Some(ThreadState::Running { .. } | ThreadState::PendingStop { .. })
        ) {
            let generation = self.next_stop_generation;
            self.next_stop_generation = generation
                .checked_add(1)
                .ok_or(Error::IntegerOverflow("thread stop generation"))?;
            self.threads
                .insert(pid.as_raw(), ThreadState::Running { generation });
        }
        debug!(target: "chronon::ptrace::thread", pid = pid.as_raw(), old_tid, "thread exec transition");
        Ok(())
    }

    fn reconcile_resume_esrch(&mut self, tid: i32, generation: u64) -> Result<ResumeAfterEsrch> {
        self.drain_one_thread(tid)?;
        match self.threads.get(&tid) {
            None => Ok(ResumeAfterEsrch::Gone),
            Some(ThreadState::Running {
                generation: current_generation,
            }) if *current_generation == generation => Ok(ResumeAfterEsrch::Resumed),
            Some(_) => Err(ptrace_error(
                format!("resume thread {tid}"),
                nix::errno::Errno::ESRCH,
            )),
        }
    }

    fn finish_resume_after_esrch(
        &mut self,
        tid: i32,
        native_tid: NativeThreadId,
        generation: u64,
    ) -> Result<()> {
        match self.reconcile_resume_esrch(tid, generation)? {
            ResumeAfterEsrch::Resumed => Ok(()),
            ResumeAfterEsrch::Gone => Err(Error::ThreadNotFound { tid: native_tid }),
        }
    }

    fn resume_unsolicited_stop(&mut self, tid: i32, pid: Pid, reason: StopReason) -> Result<()> {
        let generation = match self.threads.get(&tid) {
            Some(ThreadState::Running { generation })
            | Some(ThreadState::PendingStop { generation })
            | Some(ThreadState::Stopped { generation, .. }) => *generation,
            None => return Ok(()),
        };
        let result = match reason {
            StopReason::GroupStop => ptrace_listen(pid),
            StopReason::Signal(signal) => ptrace::cont(pid, Some(signal)),
            StopReason::Interrupted | StopReason::Trap => ptrace::cont(pid, None),
        };
        match result {
            Ok(()) => {
                self.threads
                    .insert(tid, ThreadState::Running { generation });
                Ok(())
            }
            Err(nix::errno::Errno::ESRCH) => {
                self.threads
                    .insert(tid, ThreadState::Stopped { reason, generation });
                self.reconcile_resume_esrch(tid, generation).map(|_| ())
            }
            Err(nix::errno::Errno::ECHILD) => {
                self.threads.remove(&tid);
                Ok(())
            }
            Err(error) => {
                self.threads
                    .insert(tid, ThreadState::Stopped { reason, generation });
                Err(ptrace_error(
                    format!("resume thread {tid} after unsolicited stop"),
                    error,
                ))
            }
        }
    }

    fn classify_wait_status(&self, tid: i32, status: WaitStatus) -> WaitStatusKind {
        match status {
            WaitStatus::PtraceEvent(pid, sig, PTRACE_EVENT_STOP) => WaitStatusKind::Stop {
                pid,
                reason: self.classify_ptrace_event_stop(tid, sig),
            },
            WaitStatus::Stopped(pid, sig) => WaitStatusKind::Stop {
                pid,
                reason: self.classify_stop(sig),
            },
            WaitStatus::PtraceEvent(pid, _, _) => WaitStatusKind::Stop {
                pid,
                reason: StopReason::Trap,
            },
            status => ProcessExit::from_wait_status_with_pid(status)
                .map_or(WaitStatusKind::Ignored, |(tid, exit)| {
                    WaitStatusKind::Terminal { tid, exit }
                }),
        }
    }

    fn wait_for_owned_stop(
        &mut self,
        target: i32,
        generation: u64,
        timeout: Duration,
    ) -> Result<DeferredThreadStop> {
        let deadline = Instant::now() + timeout;

        loop {
            let status = match self
                .waitpid_observed_tid(target, Some(WaitPidFlag::WNOHANG | WaitPidFlag::__WALL))
            {
                Ok(WaitStatus::StillAlive) => {
                    if Instant::now() >= deadline {
                        if timeout.is_zero() {
                            return Ok(DeferredThreadStop::Pending(generation));
                        }
                        // A delayed-zombie leader cannot report the requested
                        // stop while other threads remain alive. Draining polls
                        // the leader separately; workers must stay tracked until
                        // their terminal wait status has been consumed.
                        if target == self.pid && thread_is_zombie(self.pid, target) {
                            self.threads.remove(&target);
                            return Err(Error::ThreadNotFound {
                                tid: NativeThreadId::try_from(target)?,
                            });
                        }
                        if chronon_process::state::process_liveness(nix::unistd::Pid::from_raw(
                            self.pid,
                        ))? == chronon_process::state::ProcessLiveness::Gone
                        {
                            debug!(
                                target: "chronon::ptrace::thread",
                                pid = self.pid,
                                tid = target,
                                "target process exited while waiting for thread stop"
                            );
                            self.drain_threads_after_process_exit();
                            return Err(
                                chronon_process::Error::ProcessNotFound { pid: self.pid }.into()
                            );
                        }
                        self.threads
                            .insert(target, ThreadState::PendingStop { generation });
                        return Ok(DeferredThreadStop::Pending(generation));
                    }
                    std::thread::yield_now();
                    continue;
                }
                Ok(s) => s,
                Err(nix::errno::Errno::EINTR) => continue,
                Err(nix::errno::Errno::ECHILD) => {
                    self.threads.remove(&target);
                    return Err(Error::ThreadNotFound {
                        tid: NativeThreadId::try_from(target)?,
                    });
                }
                Err(error) => {
                    return Err(ptrace_error(
                        format!("wait for stopped thread {target}"),
                        error,
                    ));
                }
            };

            self.observe_exec_event(target, status)?;
            match self.classify_wait_status(target, status) {
                WaitStatusKind::Stop { reason, .. } => {
                    return self
                        .transition_to_stopped(target, generation, reason)
                        .map(DeferredThreadStop::Stopped);
                }
                WaitStatusKind::Ignored => continue,
                WaitStatusKind::Terminal {
                    tid: exited_tid,
                    exit,
                } => {
                    self.record_root_process_exit(exited_tid, exit);
                    self.threads.remove(&exited_tid);
                    return Err(Error::ThreadNotFound {
                        tid: NativeThreadId::try_from(exited_tid)?,
                    });
                }
            }
        }
    }

    fn log_pending_task_state(&self, tid: i32) {
        let path = format!("/proc/{}/task/{tid}/stat", self.pid);
        let state = std::fs::read(path)
            .ok()
            .and_then(|stat| chronon_process::state::proc_stat_state(&stat));
        if state == Some(b'D') {
            debug!(
                target: "chronon::ptrace::thread",
                tid,
                "thread remains in D state after the sampling stop timeout"
            );
        }
    }

    fn classify_ptrace_event_stop(&self, tid: i32, sig: Signal) -> StopReason {
        if sig == Signal::SIGTRAP {
            return StopReason::Interrupted;
        }
        if matches!(
            sig,
            Signal::SIGSTOP | Signal::SIGTSTP | Signal::SIGTTIN | Signal::SIGTTOU
        ) {
            trace!(target: "chronon::ptrace::event", tid, ?sig, "group-stop detected");
            return StopReason::GroupStop;
        }
        StopReason::Signal(sig)
    }

    fn classify_stop(&self, sig: Signal) -> StopReason {
        if sig == Signal::SIGTRAP {
            // PTRACE_SEIZE suppresses the legacy exec trap. Interrupts and
            // other ptrace events are classified separately, so an ordinary
            // SIGTRAP stop must reach the tracee, including breakpoint traps.
            return StopReason::Signal(sig);
        }

        StopReason::Signal(sig)
    }
}

impl Drop for ProcessController {
    fn drop(&mut self) {
        if !self.threads.is_empty() {
            self.detach_all_on_drop();
        }
    }
}

#[cfg(test)]
#[path = "linux_tests.rs"]
mod tests;

#[cfg(all(feature = "bench-stop-wait", not(test)))]
mod benchmark_wait;
#[cfg(feature = "experimental-event-wait")]
mod event_wait;

impl ProcessController {
    fn wait_for_owned_stop_configured(
        &mut self,
        target: i32,
        generation: u64,
        timeout: Duration,
    ) -> Result<DeferredThreadStop> {
        #[cfg(feature = "experimental-event-wait")]
        if crate::experimental_event_wait::enabled() {
            return self.wait_for_owned_stop_event(target, generation, timeout);
        }
        self.wait_for_owned_stop(target, generation, timeout)
    }
}
