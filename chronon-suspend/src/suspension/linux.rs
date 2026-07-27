//! Process controller with seize-once pattern for efficient ptrace control.
//!
//! `ProcessController` seizes threads once at startup and uses
//! `PTRACE_INTERRUPT` for subsequent stops.
//!
//! Threads are discovered structurally from `/proc/PID/task`. New threads are
//! explicitly seized at a bounded cadence while sampling.
//!
//! Group-stops (from SIGSTOP/SIGTSTP/SIGTTIN/SIGTTOU) require `PTRACE_LISTEN`
//! instead of `PTRACE_CONT` for seized threads. We detect them via `getsiginfo`
//! returning `EINVAL` (per ptrace(2): group-stop has no siginfo).

use crate::ProcessExit;
use chronon_process::{Error, NativeThreadId, PermissionDeniedCause, Result};
use nix::libc;
use nix::sys::ptrace;
use nix::sys::signal::Signal;
use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};
use nix::unistd::Pid;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use tracing::{debug, trace};

use super::{
    ControllerLivenessHint, DetachReport, EventKind, EventQueue, PollResult, StopReason,
    ThreadResumed, ThreadStopped,
};

/// `PTRACE_EVENT_STOP` (value 128) - not exposed in libc.
const PTRACE_EVENT_STOP: i32 = 128;

/// `PTRACE_LISTEN` request - not exposed in nix.
const PTRACE_LISTEN: libc::c_uint = 0x4208;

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

const THREAD_DISCOVERY_INTERVAL: Duration = Duration::from_millis(10);

/// Upper bound for waiting a running thread to stop before detach.
const DETACH_WAIT_TIMEOUT: Duration = Duration::from_millis(250);

/// Poll interval for reaping a whole process via `reap_process`.
/// Longer than the per-thread interval since this runs on a teardown path
/// where latency is less critical.
const PROCESS_REAP_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Upper bound on the total time `detach_all` will spend waiting for
/// threads to reach a detachable state. The per-thread budget
/// (`DETACH_WAIT_TIMEOUT × thread_count`) is capped at this value.
const DETACH_TOTAL_TIMEOUT_CAP: Duration = Duration::from_secs(10);

/// Number of idle iterations in the detach convergence loop before
/// escalating from `yield_now()` to `sleep(1ms)` backoff.
const DETACH_YIELD_BEFORE_SLEEP: u32 = 16;

/// Short grace window for the timeout fallback retry loop.
///
/// `detach_all()` already spent the full detach convergence budget. The
/// final pass gets a smaller retry window so it can recover stops that land
/// just after the main deadline without paying the whole wait again.
const DETACH_FINAL_RETRY_TIMEOUT: Duration = Duration::from_millis(100);

fn detach_timeout_for_thread_count(thread_count: usize) -> Duration {
    let thread_count = u32::try_from(thread_count).unwrap_or(u32::MAX);
    DETACH_WAIT_TIMEOUT
        .checked_mul(thread_count.max(1))
        .unwrap_or(DETACH_TOTAL_TIMEOUT_CAP)
        .min(DETACH_TOTAL_TIMEOUT_CAP)
}

fn map_proc_task_read_error(pid: i32, path: &str, err: std::io::Error) -> Error {
    match err.kind() {
        std::io::ErrorKind::NotFound => Error::ProcessNotFound { pid },
        std::io::ErrorKind::PermissionDenied => {
            Error::permission_denied(format!("cannot read {path}: {err}"))
        }
        _ => Error::Io(err).with_context(format!("cannot read {path}")),
    }
}

fn ptrace_error(operation: impl Into<String>, error: nix::errno::Errno) -> Error {
    Error::Io(std::io::Error::from_raw_os_error(error as i32)).with_context(operation)
}

/// `PTRACE_LISTEN` syscall wrapper.
fn ptrace_listen(pid: Pid) -> nix::Result<()> {
    let ret = unsafe {
        libc::ptrace(
            PTRACE_LISTEN,
            pid.as_raw(),
            std::ptr::null_mut::<libc::c_void>(),
            std::ptr::null_mut::<libc::c_void>(),
        )
    };
    if ret == -1 {
        Err(nix::errno::Errno::last())
    } else {
        Ok(())
    }
}

/// waitpid helper: always use a specific TID (never `-1`).
///
/// Using `waitpid(-1, ...)` can steal events from other threads or processes,
/// causing state corruption. This wrapper enforces that we always wait for a
/// specific thread.
fn waitpid_tid_only(tid: Pid, flags: Option<WaitPidFlag>) -> nix::Result<WaitStatus> {
    debug_assert!(
        tid.as_raw() > 0,
        "waitpid_tid_only called with non-positive tid: {tid}"
    );
    waitpid(tid, flags)
}

/// Check if signal is a group-stop (requires `PTRACE_LISTEN` to resume).
fn is_group_stop(tid: i32, sig: Signal) -> bool {
    let is_stopping_signal = matches!(
        sig,
        Signal::SIGSTOP | Signal::SIGTSTP | Signal::SIGTTIN | Signal::SIGTTOU
    );
    if !is_stopping_signal {
        return false;
    }
    matches!(
        ptrace::getsiginfo(Pid::from_raw(tid)),
        Err(nix::errno::Errno::EINVAL)
    )
}

/// Per-thread ptrace state.
///
/// ```text
/// Running --(PTRACE_INTERRUPT)--> PendingStop
/// PendingStop --(waitpid stop)--> Stopped
/// Stopped --(continue_thread)--> Running
/// Running/PendingStop/Stopped --(terminal wait)--> [removed from map]
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ThreadState {
    Running { generation: u64 },
    PendingStop { generation: u64 },
    Stopped { reason: StopReason, generation: u64 },
}

enum WaitStatusOutcome {
    Transitioned(ThreadStopped),
    Reaped(i32),
    Retry,
    InvalidThreadId(Error),
}

enum DetachOutcome {
    Detached,
    Reaped,
    Failed,
    InvalidThreadId(Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SeizeOutcome {
    Seized,
    Gone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ThreadScan {
    Initial,
    Refresh,
}

enum ResumeAfterEsrch {
    Resumed,
    Gone,
}

/// Result of one iteration of the detach convergence loop.
#[derive(Default)]
struct DetachIterationResult {
    made_progress: bool,
    detached_count: usize,
    reaped_count: usize,
}

/// Backoff strategy for idle iterations in detach convergence loops.
fn detach_idle_backoff(idle_iterations: &mut u32, made_progress: bool) {
    if made_progress {
        *idle_iterations = 0;
    } else {
        *idle_iterations = idle_iterations.saturating_add(1);
        if *idle_iterations > DETACH_YIELD_BEFORE_SLEEP {
            std::thread::sleep(Duration::from_millis(1));
        } else {
            std::thread::yield_now();
        }
    }
}

#[must_use]
pub struct ProcessController {
    pid: i32,
    threads: BTreeMap<i32, ThreadState>,
    next_thread_discovery: Option<Instant>,
    event_queue: Option<EventQueue>,
    detach_timed_out: bool,
    root_process_exit: Option<ProcessExit>,
    #[cfg(test)]
    test_detach_errno: BTreeMap<i32, nix::errno::Errno>,
    #[cfg(test)]
    test_continue_errno: BTreeMap<i32, nix::errno::Errno>,
    #[cfg(test)]
    test_continue_calls: Vec<(i32, Option<Signal>)>,
    #[cfg(test)]
    test_stop_delay: BTreeMap<i32, Instant>,
}

impl ProcessController {
    pub fn new(pid: i32) -> Self {
        Self {
            pid,
            threads: BTreeMap::new(),
            next_thread_discovery: None,
            event_queue: None,
            detach_timed_out: false,
            root_process_exit: None,
            #[cfg(test)]
            test_detach_errno: BTreeMap::new(),
            #[cfg(test)]
            test_continue_errno: BTreeMap::new(),
            #[cfg(test)]
            test_continue_calls: Vec::new(),
            #[cfg(test)]
            test_stop_delay: BTreeMap::new(),
        }
    }

    pub fn enable_event_recording(&mut self) -> EventQueue {
        let queue = EventQueue::new();
        self.event_queue = Some(queue.clone());
        queue
    }

    fn record_event(&self, thread_id: Option<i32>, kind: EventKind) -> Result<()> {
        if let Some(ref queue) = self.event_queue {
            queue.record(thread_id.map(NativeThreadId::try_from).transpose()?, kind);
        }
        Ok(())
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

    pub fn detach_and_take_root_process_exit(&mut self) -> Result<Option<ProcessExit>> {
        self.detach_all()?;
        Ok(self.root_process_exit.take())
    }

    fn waitpid_observed_tid(
        &self,
        tid: i32,
        flags: Option<WaitPidFlag>,
    ) -> nix::Result<WaitStatus> {
        #[cfg(test)]
        if let Some(until) = self.test_stop_delay.get(&tid) {
            if Instant::now() < *until {
                return Ok(WaitStatus::StillAlive);
            }
        }

        waitpid_tid_only(Pid::from_raw(tid), flags)
    }

    #[cfg(test)]
    fn set_pending_stop_delay_for_test(&mut self, tid: i32, delay: Duration) {
        self.test_stop_delay.insert(tid, Instant::now() + delay);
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
        Ok(ThreadStopped::new(
            NativeThreadId::try_from(tid)?,
            generation,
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
            Some(ThreadState::Running { generation }) => {
                let next_generation = generation.saturating_add(1);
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
    pub fn thread_count(&self) -> usize {
        self.threads.len()
    }

    #[must_use]
    pub fn is_process_dead(&self) -> bool {
        self.threads.is_empty()
    }

    #[must_use]
    pub fn liveness_hint(&self) -> ControllerLivenessHint {
        if self.is_process_dead() {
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
            .map(NativeThreadId::try_from)
            .collect()
    }

    pub fn seize_all_threads(&mut self) -> Result<()> {
        if self.threads.is_empty()
            && self.seize_one_thread(self.pid, EventKind::ThreadSeized)? == SeizeOutcome::Gone
        {
            return Err(Error::ProcessNotFound { pid: self.pid });
        }
        self.seize_untracked_threads(ThreadScan::Initial)?;
        self.next_thread_discovery = Some(Instant::now() + THREAD_DISCOVERY_INTERVAL);
        debug!(
            target: "chronon::ptrace::attach",
            pid = self.pid,
            tracked_threads = self.threads.len(),
            "ptrace attach thread seize complete"
        );
        Ok(())
    }
    pub fn refresh_threads(&mut self) -> Result<PollResult> {
        self.drain_events_internal()?;
        self.discover_new_threads()
    }

    fn seize_one_thread(&mut self, tid: i32, event: EventKind) -> Result<SeizeOutcome> {
        let task_path = format!("/proc/{}/task/{tid}", self.pid);
        match std::fs::metadata(&task_path) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(SeizeOutcome::Gone);
            }
            Err(error) => {
                return Err(map_proc_task_read_error(self.pid, &task_path, error));
            }
        }

        let nix_tid = Pid::from_raw(tid);

        match ptrace::seize(nix_tid, ptrace::Options::empty()) {
            Ok(()) => {
                debug!(target: "chronon::ptrace::thread", tid, "seize successful");
            }
            Err(nix::errno::Errno::ESRCH) => {
                debug!(target: "chronon::ptrace::thread", tid, "thread exited before seize, skipping");
                return Ok(SeizeOutcome::Gone);
            }
            Err(nix::errno::Errno::EPERM) => {
                let is_self = self.pid == chronon_process::process_id_from_u32(std::process::id())?;
                if is_self {
                    return Err(Error::PermissionDenied {
                        cause: PermissionDeniedCause::SelfPtrace,
                        detail: format!(
                            "cannot ptrace own process (pid {}): a process cannot ptrace \
                             its own threads. Use native=True only when profiling a \
                             different process",
                            self.pid,
                        ),
                    });
                }
                // EPERM here commonly means either ptrace policy blocked the
                // attach, or another tracer is still attached to the target.
                return Err(Error::permission_denied(format!(
                    "ptrace seize failed for tid {tid} in pid {} (EPERM). \
                     The target may already be traced, or the kernel may be \
                     denying ptrace access.\nCheck /proc/sys/kernel/yama/ptrace_scope, \
                     CAP_SYS_PTRACE / sudo, and whether another tracer is still \
                     attached.",
                    self.pid,
                )));
            }
            Err(error) => {
                return Err(ptrace_error(format!("seize thread {tid}"), error));
            }
        }
        self.threads
            .insert(tid, ThreadState::Running { generation: 0 });
        self.record_event(Some(tid), event)?;
        Ok(SeizeOutcome::Seized)
    }

    fn seize_untracked_threads(&mut self, scan: ThreadScan) -> Result<()> {
        let path = format!("/proc/{}/task", self.pid);
        let entries =
            std::fs::read_dir(&path).map_err(|e| map_proc_task_read_error(self.pid, &path, e))?;
        let event = match scan {
            ThreadScan::Initial => EventKind::ThreadSeized,
            ThreadScan::Refresh => EventKind::ThreadCreated,
        };
        for tid in entries.filter_map(|entry| {
            entry
                .ok()?
                .file_name()
                .to_str()
                .and_then(|name| name.parse().ok())
        }) {
            if self.threads.contains_key(&tid) {
                continue;
            }
            if let Err(error) = self.seize_one_thread(tid, event) {
                if scan == ThreadScan::Initial {
                    return Err(error);
                }
                debug!(target: "chronon::ptrace::attach", tid, %error, "failed to seize thread from task scan");
            }
        }
        Ok(())
    }

    fn discover_new_threads(&mut self) -> Result<PollResult> {
        if self.next_thread_discovery.is_none() {
            return Ok(PollResult::default());
        }

        if self.root_process_exit.is_some() || self.threads.is_empty() {
            self.next_thread_discovery = None;
            return Ok(PollResult::default());
        }
        self.next_thread_discovery = Some(Instant::now() + THREAD_DISCOVERY_INTERVAL);

        let previous_thread_count = self.threads.len();
        self.seize_untracked_threads(ThreadScan::Refresh)?;
        Ok(PollResult {
            new_threads: self.threads.len() - previous_thread_count,
        })
    }

    pub fn stop_thread(&mut self, native_tid: NativeThreadId) -> Result<ThreadStopped> {
        let tid = i32::try_from(native_tid.as_u64()).map_err(|_| Error::InvalidNativeThreadId {
            tid: i128::from(native_tid.as_u64()),
        })?;
        let generation = match self.threads.get(&tid).copied() {
            Some(ThreadState::Stopped { reason, generation }) => {
                trace!(target: "chronon::ptrace::thread", tid, ?reason, "thread already stopped");
                return Ok(ThreadStopped::new(native_tid, generation, reason));
            }
            Some(ThreadState::PendingStop { generation }) => generation,
            Some(ThreadState::Running { .. }) => self.request_stop_if_running(tid)?,
            None => {
                return Err(Error::ThreadNotFound { tid: native_tid });
            }
        };

        self.wait_for_owned_stop(tid, generation, STOP_WAIT_TIMEOUT)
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
    ) -> Result<ThreadResumed> {
        let native_tid = stopped.tid();
        let tid = i32::try_from(native_tid.as_u64()).map_err(|_| Error::InvalidNativeThreadId {
            tid: i128::from(native_tid.as_u64()),
        })?;
        let generation = stopped.generation();
        let nix_tid = Pid::from_raw(tid);

        if matches!(
            self.threads.get(&tid),
            Some(ThreadState::Stopped {
                reason: StopReason::GroupStop,
                generation: current_generation,
            }) if *current_generation == generation
        ) {
            trace!(target: "chronon::ptrace::thread", tid, "resuming group-stopped thread with PTRACE_LISTEN");
            return match ptrace_listen(nix_tid) {
                Ok(()) => {
                    self.threads
                        .insert(tid, ThreadState::Running { generation });
                    self.record_event(Some(tid), EventKind::ThreadResumed)?;
                    Ok(ThreadResumed::new(native_tid, generation))
                }
                Err(nix::errno::Errno::ESRCH) => {
                    self.finish_resume_after_esrch(tid, native_tid, generation)
                }
                Err(error) => Err(ptrace_error(format!("listen on thread {tid}"), error)),
            };
        }

        let resume_signal = match self.threads.get(&tid) {
            Some(ThreadState::Stopped {
                generation: current_generation,
                reason,
            }) if *current_generation == generation => signal.or(match reason {
                StopReason::Signal(sig) => Some(*sig),
                _ => None,
            }),
            _ => {
                return Err(Error::StaleThreadStopToken { tid: tid as u64 });
            }
        };

        trace!(target: "chronon::ptrace::thread", tid, ?resume_signal, "resuming thread with PTRACE_CONT");
        #[cfg(test)]
        self.test_continue_calls.push((tid, resume_signal));
        #[cfg(test)]
        let continue_result = self
            .test_continue_errno
            .remove(&tid)
            .map_or_else(|| ptrace::cont(nix_tid, resume_signal), Err);
        #[cfg(not(test))]
        let continue_result = ptrace::cont(nix_tid, resume_signal);

        match continue_result {
            Ok(()) => {
                self.threads
                    .insert(tid, ThreadState::Running { generation });
                self.record_event(Some(tid), EventKind::ThreadResumed)?;
                Ok(ThreadResumed::new(native_tid, generation))
            }
            Err(nix::errno::Errno::ESRCH) => {
                self.finish_resume_after_esrch(tid, native_tid, generation)
            }
            Err(error) => Err(ptrace_error(format!("continue thread {tid}"), error)),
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
        let tids: Vec<i32> = self.threads.keys().copied().collect();
        for tid in tids {
            self.drain_one_thread(tid)?;
        }

        Ok(())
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

    pub fn drain_events(&mut self) -> Result<PollResult> {
        self.drain_events_internal()?;
        if self
            .next_thread_discovery
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            return match self.discover_new_threads() {
                Ok(discovery) => Ok(discovery),
                Err(error) => {
                    debug!(
                        target: "chronon::ptrace::discover",
                        pid = self.pid,
                        %error,
                        "periodic thread discovery failed"
                    );
                    Ok(PollResult::default())
                }
            };
        }
        Ok(PollResult::default())
    }

    fn dispatch_drain_status(&mut self, tid: i32, status: WaitStatus) -> Result<()> {
        let pending_generation = self.pending_stop_generation(tid);

        match self.classify_wait_status(tid, status, pending_generation) {
            WaitStatusOutcome::Transitioned(_) => Ok(()),
            WaitStatusOutcome::Reaped(exited_tid) => {
                trace!(target: "chronon::ptrace::drain", tid = exited_tid, ?status, "thread exited");
                self.threads.remove(&exited_tid);
                Ok(())
            }
            WaitStatusOutcome::InvalidThreadId(error) => Err(error),
            WaitStatusOutcome::Retry => match status {
                WaitStatus::PtraceEvent(pid, sig, PTRACE_EVENT_STOP) => {
                    let reason = self.classify_ptrace_event_stop(tid, sig);
                    trace!(target: "chronon::ptrace::drain", tid, ?reason, "PTRACE_EVENT_STOP");
                    self.resume_unsolicited_stop(tid, pid, reason)
                }

                WaitStatus::Stopped(pid, sig) => {
                    let reason = self.classify_stop(tid, sig);
                    self.resume_unsolicited_stop(tid, pid, reason)
                }

                WaitStatus::PtraceEvent(pid, _, _) => {
                    self.resume_unsolicited_stop(tid, pid, StopReason::Trap)
                }

                _ => Ok(()),
            },
        }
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
    ) -> Result<ThreadResumed> {
        match self.reconcile_resume_esrch(tid, generation)? {
            ResumeAfterEsrch::Resumed => Ok(ThreadResumed::new(native_tid, generation)),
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

    fn classify_wait_status(
        &mut self,
        tid: i32,
        status: WaitStatus,
        pending_generation: Option<u64>,
    ) -> WaitStatusOutcome {
        match status {
            WaitStatus::PtraceEvent(_, sig, PTRACE_EVENT_STOP) => {
                let Some(generation) = pending_generation else {
                    return WaitStatusOutcome::Retry;
                };
                let reason = self.classify_ptrace_event_stop(tid, sig);
                self.transition_to_stopped(tid, generation, reason)
                    .map_or_else(
                        WaitStatusOutcome::InvalidThreadId,
                        WaitStatusOutcome::Transitioned,
                    )
            }
            WaitStatus::Stopped(_, sig) => {
                let Some(generation) = pending_generation else {
                    return WaitStatusOutcome::Retry;
                };
                let reason = self.classify_stop(tid, sig);
                self.transition_to_stopped(tid, generation, reason)
                    .map_or_else(
                        WaitStatusOutcome::InvalidThreadId,
                        WaitStatusOutcome::Transitioned,
                    )
            }
            WaitStatus::PtraceEvent(_, _, _) => {
                let Some(generation) = pending_generation else {
                    return WaitStatusOutcome::Retry;
                };
                self.transition_to_stopped(tid, generation, StopReason::Trap)
                    .map_or_else(
                        WaitStatusOutcome::InvalidThreadId,
                        WaitStatusOutcome::Transitioned,
                    )
            }
            status => self
                .record_terminal_wait_status(status)
                .map_or(WaitStatusOutcome::Retry, |(tid, _)| {
                    WaitStatusOutcome::Reaped(tid)
                }),
        }
    }

    fn detach_outcome_from_result(&mut self, tid: i32, result: nix::Result<()>) -> DetachOutcome {
        match result {
            Ok(()) => {
                self.threads.remove(&tid);
                if let Err(error) = self.record_event(Some(tid), EventKind::ThreadDetached) {
                    return DetachOutcome::InvalidThreadId(error);
                }
                DetachOutcome::Detached
            }
            Err(nix::errno::Errno::ECHILD) => {
                self.threads.remove(&tid);
                DetachOutcome::Reaped
            }
            Err(nix::errno::Errno::ESRCH) => {
                if self.reap_detach_race(tid) {
                    self.threads.remove(&tid);
                    DetachOutcome::Reaped
                } else {
                    debug!(
                        target: "chronon::ptrace::detach",
                        tid,
                        "detach reported ESRCH without a terminal wait status; keeping it tracked"
                    );
                    DetachOutcome::Failed
                }
            }
            Err(e) => {
                debug!(target: "chronon::ptrace::detach", tid, "failed to detach thread: {}", e);
                DetachOutcome::Failed
            }
        }
    }

    fn detach_single_thread(&mut self, tid: i32) -> DetachOutcome {
        #[cfg(test)]
        if let Some(errno) = self.test_detach_errno.remove(&tid) {
            return self.detach_outcome_from_result(tid, Err(errno));
        }

        let nix_tid = Pid::from_raw(tid);
        self.detach_outcome_from_result(tid, ptrace::detach(nix_tid, None))
    }

    fn detach_convergence_iteration(
        &mut self,
        pending_stop_deadline: Option<Instant>,
    ) -> Result<DetachIterationResult> {
        let before_drain = self.threads.len();
        self.drain_events_internal()?;
        let reaped_count = before_drain - self.threads.len();
        let mut result = DetachIterationResult {
            made_progress: self.threads.len() != before_drain,
            reaped_count,
            ..Default::default()
        };

        let tids: Vec<i32> = self.threads.keys().copied().collect();
        for tid in tids {
            let Some(state) = self.threads.get(&tid).copied() else {
                continue;
            };

            match state {
                ThreadState::Running { .. } => match self.request_stop_if_running(tid) {
                    Ok(_) => {
                        result.made_progress = true;
                    }
                    Err(Error::ThreadNotFound { .. }) => {
                        result.reaped_count += 1;
                        result.made_progress = true;
                    }
                    Err(e) => {
                        debug!(
                            target: "chronon::ptrace::detach",
                            tid,
                            error = %e,
                            "failed to request stop during detach"
                        );
                    }
                },
                ThreadState::PendingStop { generation } => {
                    if let Some(deadline) = pending_stop_deadline {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        let per_thread_timeout = remaining.min(DETACH_WAIT_TIMEOUT);
                        if per_thread_timeout.is_zero() {
                            continue;
                        }
                        match self.wait_for_owned_stop(tid, generation, per_thread_timeout) {
                            Ok(_) => {
                                result.made_progress = true;
                            }
                            Err(Error::ThreadNotFound { .. }) => {
                                result.reaped_count += 1;
                                result.made_progress = true;
                            }
                            Err(Error::OperationTimedOut { .. }) => {
                                // Timeout: thread stays PendingStop, will retry next iteration.
                            }
                            Err(e) => {
                                debug!(
                                    target: "chronon::ptrace::detach",
                                    tid,
                                    error = %e,
                                    "failed while waiting for pending stop during detach"
                                );
                            }
                        }
                    }
                    // else: skip PendingStop in best-effort mode
                }
                ThreadState::Stopped { .. } => match self.detach_single_thread(tid) {
                    DetachOutcome::Detached => {
                        result.detached_count += 1;
                        result.made_progress = true;
                    }
                    DetachOutcome::Reaped => {
                        result.reaped_count += 1;
                        result.made_progress = true;
                    }
                    DetachOutcome::Failed => {}
                    DetachOutcome::InvalidThreadId(error) => return Err(error),
                },
            }
        }

        Ok(result)
    }

    pub fn detach_all(&mut self) -> Result<DetachReport> {
        self.next_thread_discovery = None;
        self.detach_timed_out = false;
        let mut report = DetachReport::default();
        if self.threads.is_empty() {
            return Ok(report);
        }

        let deadline = Instant::now() + detach_timeout_for_thread_count(self.threads.len());
        let mut idle_iterations: u32 = 0;

        loop {
            let step = self.detach_convergence_iteration(Some(deadline))?;

            report.detached_threads += step.detached_count;
            report.reaped_threads += step.reaped_count;

            if self.threads.is_empty() {
                return Ok(report);
            }

            if Instant::now() >= deadline {
                self.detach_timed_out = true;
                return Err(Error::OperationTimedOut {
                    operation: "detach threads",
                    target: format!(
                        "pid {} with {} thread(s) remaining",
                        self.pid,
                        self.threads.len()
                    ),
                });
            }

            detach_idle_backoff(&mut idle_iterations, step.made_progress);
        }
    }

    fn detach_all_best_effort(&mut self) {
        if self.detach_timed_out {
            self.best_effort_final_detach_pass();
            return;
        }

        if let Err(error) = self.detach_all() {
            debug!(
                target: "chronon::ptrace::detach",
                pid = self.pid,
                error = %error,
                "best-effort detach failed"
            );
            self.best_effort_final_detach_pass();
        }
    }

    fn best_effort_final_detach_pass(&mut self) {
        if self.threads.is_empty() {
            self.detach_timed_out = false;
            return;
        }

        let retry_deadline = Instant::now() + DETACH_FINAL_RETRY_TIMEOUT;
        let mut idle_iterations: u32 = 0;

        while !self.threads.is_empty() {
            let step = match self.detach_convergence_iteration(None) {
                Ok(step) => step,
                Err(error) => {
                    debug!(
                        target: "chronon::ptrace::detach",
                        pid = self.pid,
                        error = %error,
                        "best-effort final drain failed"
                    );
                    DetachIterationResult::default()
                }
            };

            if self.threads.is_empty() || Instant::now() >= retry_deadline {
                break;
            }

            detach_idle_backoff(&mut idle_iterations, step.made_progress);
        }

        self.detach_timed_out = !self.threads.is_empty();
    }

    fn reap_detach_race(&mut self, tid: i32) -> bool {
        let nix_tid = Pid::from_raw(tid);
        match waitpid_tid_only(nix_tid, Some(WaitPidFlag::__WALL | WaitPidFlag::WNOHANG)) {
            Ok(status) => self.record_terminal_wait_status(status).is_some(),
            Err(nix::errno::Errno::ECHILD) => true,
            Err(_) => false,
        }
    }

    fn wait_for_owned_stop(
        &mut self,
        target: i32,
        generation: u64,
        timeout: Duration,
    ) -> Result<ThreadStopped> {
        let deadline = Instant::now() + timeout;

        loop {
            let status = match self
                .waitpid_observed_tid(target, Some(WaitPidFlag::WNOHANG | WaitPidFlag::__WALL))
            {
                Ok(WaitStatus::StillAlive) => {
                    if Instant::now() >= deadline {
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
                            return Err(Error::ProcessNotFound { pid: self.pid });
                        }
                        self.threads
                            .insert(target, ThreadState::PendingStop { generation });
                        return Err(Error::OperationTimedOut {
                            operation: "wait for PTRACE_INTERRUPT",
                            target: format!("thread {target}"),
                        });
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

            match self.classify_wait_status(target, status, Some(generation)) {
                WaitStatusOutcome::Transitioned(stopped) => return Ok(stopped),
                WaitStatusOutcome::Retry => continue,
                WaitStatusOutcome::Reaped(exited_tid) => {
                    self.threads.remove(&exited_tid);
                    return Err(Error::ThreadNotFound {
                        tid: NativeThreadId::try_from(exited_tid)?,
                    });
                }
                WaitStatusOutcome::InvalidThreadId(error) => return Err(error),
            }
        }
    }

    fn classify_ptrace_event_stop(&self, tid: i32, sig: Signal) -> StopReason {
        if sig == Signal::SIGTRAP {
            return StopReason::Interrupted;
        }

        self.classify_stop(tid, sig)
    }

    fn classify_stop(&self, tid: i32, sig: Signal) -> StopReason {
        if sig == Signal::SIGTRAP {
            return StopReason::Trap;
        }

        if is_group_stop(tid, sig) {
            trace!(target: "chronon::ptrace::event", tid, ?sig, "group-stop detected");
            if let Err(error) = self.record_event(Some(tid), EventKind::GroupStopDetected) {
                tracing::warn!(
                    target: "chronon::ptrace::event",
                    tid,
                    %error,
                    "could not record group-stop event"
                );
            }
            return StopReason::GroupStop;
        }

        if sig == Signal::SIGSTOP {
            return StopReason::Interrupted;
        }

        StopReason::Signal(sig)
    }
}

impl Drop for ProcessController {
    fn drop(&mut self) {
        if !self.threads.is_empty() {
            self.detach_all_best_effort();
        }
    }
}

/// Reap a previously-ptraced process using an exact-TID `__WALL` wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReapProcessOutcome {
    Reaped,
    TimedOut,
}

fn detach_reaped_stop(pid: Pid, signal: Option<Signal>) -> Result<()> {
    match ptrace::detach(pid, signal) {
        Ok(()) | Err(nix::errno::Errno::ESRCH) | Err(nix::errno::Errno::ECHILD) => Ok(()),
        Err(error) => Err(ptrace_error(
            format!("detach stopped process {pid} while reaping"),
            error,
        )),
    }
}

pub fn reap_process(pid: i32, timeout: Duration) -> Result<ReapProcessOutcome> {
    let pid = Pid::from_raw(pid);
    let deadline = Instant::now() + timeout;
    loop {
        match waitpid_tid_only(pid, Some(WaitPidFlag::WNOHANG | WaitPidFlag::__WALL)) {
            Err(nix::errno::Errno::ECHILD) => return Ok(ReapProcessOutcome::Reaped),
            Ok(WaitStatus::StillAlive) if Instant::now() >= deadline => {
                return Ok(ReapProcessOutcome::TimedOut);
            }
            Ok(WaitStatus::StillAlive) => std::thread::sleep(PROCESS_REAP_POLL_INTERVAL),
            Err(nix::errno::Errno::EINTR) => {}
            Ok(status) if ProcessExit::from_wait_status_with_pid(status).is_some() => {
                return Ok(ReapProcessOutcome::Reaped);
            }
            Ok(WaitStatus::Stopped(_, signal)) => detach_reaped_stop(pid, Some(signal))?,
            Ok(WaitStatus::PtraceEvent(_, signal, event)) => {
                let signal =
                    (event == PTRACE_EVENT_STOP && signal != Signal::SIGTRAP).then_some(signal);
                detach_reaped_stop(pid, signal)?;
            }
            Ok(status) => {
                return Err(Error::InvalidData(format!(
                    "unexpected wait status while reaping process {pid}: {status:?}"
                )));
            }
            Err(error) => {
                return Err(ptrace_error(format!("reap process {pid}"), error));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Child, Command};
    use std::sync::{Mutex, MutexGuard, OnceLock};

    static TEST_SERIAL_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

    fn native_tid(raw: i32) -> NativeThreadId {
        let Ok(tid) = NativeThreadId::try_from(raw) else {
            panic!("test native thread id must be positive");
        };
        tid
    }

    fn test_serial_guard() -> MutexGuard<'static, ()> {
        TEST_SERIAL_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .expect("test serialization lock poisoned")
    }

    fn can_ptrace() -> bool {
        if let Ok(scope) = std::fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope") {
            if let Ok(level) = scope.trim().parse::<i32>() {
                return level <= 1;
            }
        }
        true
    }

    struct ChildGuard {
        child: Child,
    }

    impl ChildGuard {
        fn spawn_sleep() -> Self {
            let child = Command::new("/bin/sleep")
                .arg("30")
                .spawn()
                .expect("failed to spawn sleep fixture");
            Self { child }
        }

        fn pid(&self) -> i32 {
            i32::try_from(self.child.id()).expect("child pid should fit in i32")
        }
    }

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn assert_stop_timeout(err: Error, tid: i32) {
        match err {
            Error::OperationTimedOut { operation, target } => {
                assert_eq!(operation, "wait for PTRACE_INTERRUPT");
                assert_eq!(target, format!("thread {tid}"));
            }
            other => panic!("expected stop timeout error, got {other:?}"),
        }
    }

    /// Shared setup: spawn a sleep child, seize it, inject a simulated slow
    /// stop, and verify the first stop_thread call times out. Returns the
    /// fixture guard (keeps child alive), the controller, and the pid.
    fn setup_slow_stop_fixture() -> Option<(ChildGuard, ProcessController, i32)> {
        if !can_ptrace() {
            eprintln!("Skipping test: ptrace not available (check ptrace_scope)");
            return None;
        }

        let fixture = ChildGuard::spawn_sleep();
        let pid = fixture.pid();
        let mut controller = ProcessController::new(pid);
        controller
            .seize_all_threads()
            .expect("failed to seize sleep fixture threads");

        controller
            .set_pending_stop_delay_for_test(pid, STOP_WAIT_TIMEOUT + Duration::from_millis(25));

        let err = controller
            .stop_thread(native_tid(pid))
            .expect_err("first stop should time out under simulated slow delivery");
        assert_stop_timeout(err, pid);

        Some((fixture, controller, pid))
    }

    #[test]
    fn simulated_slow_stop_times_out_then_second_stop_recovers() {
        let _serial = test_serial_guard();
        let Some((_fixture, mut controller, pid)) = setup_slow_stop_fixture() else {
            return;
        };

        let token = controller
            .stop_thread(native_tid(pid))
            .expect("second stop should recover the late stop");
        assert_eq!(token.tid(), native_tid(pid));
        assert_eq!(
            token.generation(),
            1,
            "late-stop recovery should reuse original interrupt generation"
        );
        assert_eq!(token.reason(), StopReason::Interrupted);

        controller
            .continue_thread(token, None)
            .expect("recovered late stop should still be resumable");
    }

    #[test]
    fn stopped_thread_guard_preserves_explicit_signal_on_retry() {
        let _serial = test_serial_guard();
        if !can_ptrace() {
            eprintln!("Skipping test: ptrace not available (check ptrace_scope)");
            return;
        }

        let fixture = ChildGuard::spawn_sleep();
        let pid = fixture.pid();
        let mut controller = ProcessController::new(pid);
        controller
            .seize_all_threads()
            .expect("failed to seize sleep fixture threads");
        controller.set_continue_errno_for_test(pid, nix::errno::Errno::EPERM);

        let error = controller
            .stop_thread_scoped(native_tid(pid))
            .expect("thread should stop")
            .resume(Some(Signal::SIGCONT))
            .expect_err("injected resume failure should be returned");

        assert!(error.to_string().contains("continue thread"));
        assert_eq!(error.os_error_code(), Some(libc::EPERM));
        assert_eq!(
            controller.test_continue_calls,
            vec![(pid, Some(Signal::SIGCONT)), (pid, Some(Signal::SIGCONT))]
        );
        assert!(matches!(
            controller.threads.get(&pid),
            Some(ThreadState::Running { .. })
        ));
    }

    #[test]
    fn simulated_slow_stop_timeout_then_drain_recovers_late_stop() {
        let _serial = test_serial_guard();
        let Some((_fixture, mut controller, pid)) = setup_slow_stop_fixture() else {
            return;
        };

        std::thread::sleep(Duration::from_millis(50));
        controller
            .drain_events()
            .expect("drain should claim late stop instead of resuming it");

        let token = controller
            .stop_thread(native_tid(pid))
            .expect("second stop should reuse stop claimed by drain");
        assert_eq!(token.tid(), native_tid(pid));
        assert_eq!(token.generation(), 1);
        assert_eq!(token.reason(), StopReason::Interrupted);

        controller
            .continue_thread(token, None)
            .expect("drain-recovered stop should be resumable");
    }

    #[test]
    fn simulated_slow_stop_timeout_does_not_break_detach() {
        let _serial = test_serial_guard();
        let Some((_fixture, mut controller, _pid)) = setup_slow_stop_fixture() else {
            return;
        };

        let report = controller
            .detach_all()
            .expect("detach should recover once delayed stop becomes visible");
        assert_eq!(
            controller.thread_count(),
            0,
            "all traced threads should be gone after detach"
        );
        assert_eq!(report.detached_threads + report.reaped_threads, 1);
    }

    #[test]
    fn request_stop_if_running_on_missing_tid_returns_not_found() {
        let _serial = test_serial_guard();
        if !can_ptrace() {
            eprintln!("Skipping test: ptrace not available (check ptrace_scope)");
            return;
        }

        let fixture = ChildGuard::spawn_sleep();
        let pid = fixture.pid();
        let mut controller = ProcessController::new(pid);

        // Call request_stop_if_running on a tid that was never seized.
        let result = controller.request_stop_if_running(pid);
        assert!(
            matches!(result, Err(Error::ThreadNotFound { .. })),
            "request_stop_if_running on unseized tid should return ThreadNotFound, got: {result:?}"
        );
    }

    #[test]
    fn detach_all_with_already_stopped_thread() {
        let _serial = test_serial_guard();
        if !can_ptrace() {
            eprintln!("Skipping test: ptrace not available (check ptrace_scope)");
            return;
        }

        let fixture = ChildGuard::spawn_sleep();
        let pid = fixture.pid();
        let mut controller = ProcessController::new(pid);
        controller
            .seize_all_threads()
            .expect("failed to seize threads");

        // Stop the thread normally (no simulated delay).
        let token = controller
            .stop_thread(native_tid(pid))
            .expect("stop_thread should succeed");
        assert_eq!(token.tid(), native_tid(pid));

        // Thread is now Stopped. detach_all should detach in a single
        // pass without any wait_for_owned_stop call.
        let report = controller
            .detach_all()
            .expect("detach_all with Stopped thread should succeed");
        assert_eq!(
            report.detached_threads, 1,
            "already-stopped thread should be detached"
        );
        assert_eq!(
            controller.thread_count(),
            0,
            "thread map should be empty after detach"
        );
    }

    #[test]
    fn timed_detach_falls_back_to_final_detach_pass() {
        let _serial = test_serial_guard();
        if !can_ptrace() {
            eprintln!("Skipping test: ptrace not available (check ptrace_scope)");
            return;
        }

        let fixture = ChildGuard::spawn_sleep();
        let pid = fixture.pid();
        let mut controller = ProcessController::new(pid);
        controller
            .seize_all_threads()
            .expect("failed to seize sleep fixture threads");
        controller.set_pending_stop_delay_for_test(
            pid,
            STOP_WAIT_TIMEOUT + DETACH_WAIT_TIMEOUT + Duration::from_millis(50),
        );

        let err = controller
            .stop_thread(native_tid(pid))
            .expect_err("first stop should time out under simulated slow delivery");
        assert_stop_timeout(err, pid);

        controller.detach_all_best_effort();
        assert_eq!(
            controller.thread_count(),
            0,
            "final detach pass should keep retrying until the late stop becomes detachable"
        );
        assert!(
            !controller.detach_timed_out,
            "successful final detach retry should clear the timed-out flag"
        );
    }

    #[test]
    fn timed_try_detach_does_not_force_second_full_wait() {
        let _serial = test_serial_guard();
        if !can_ptrace() {
            eprintln!("Skipping test: ptrace not available (check ptrace_scope)");
            return;
        }

        let fixture = ChildGuard::spawn_sleep();
        let pid = fixture.pid();
        let mut controller = ProcessController::new(pid);
        controller
            .seize_all_threads()
            .expect("failed to seize sleep fixture threads");
        controller.set_pending_stop_delay_for_test(pid, Duration::from_secs(1));

        let err = controller
            .stop_thread(native_tid(pid))
            .expect_err("first stop should time out under simulated slow delivery");
        assert_stop_timeout(err, pid);

        let err = controller
            .detach_all()
            .expect_err("timed detach should fail before the delayed stop becomes visible");
        assert!(matches!(
            err,
            Error::OperationTimedOut {
                operation: "detach threads",
                ..
            }
        ));

        let second_started_at = Instant::now();
        controller.detach_all_best_effort();
        assert!(
            second_started_at.elapsed() < DETACH_FINAL_RETRY_TIMEOUT + Duration::from_millis(75),
            "best-effort detach should not pay a second full convergence wait"
        );
        assert_eq!(
            controller.thread_count(),
            1,
            "best-effort detach should keep timed-out threads tracked for a later retry"
        );
        assert!(
            controller.detach_timed_out,
            "final retry timeout should remain armed while threads are still tracked"
        );

        std::thread::sleep(Duration::from_millis(450));
        controller.detach_all_best_effort();
        assert_eq!(
            controller.thread_count(),
            0,
            "a later final detach retry should recover the delayed stop"
        );
        assert!(
            !controller.detach_timed_out,
            "successful later retry should clear the timed-out flag"
        );
    }

    #[test]
    fn final_detach_pass_stops_and_detaches_running_threads() {
        let _serial = test_serial_guard();
        if !can_ptrace() {
            eprintln!("Skipping test: ptrace not available (check ptrace_scope)");
            return;
        }

        let fixture = ChildGuard::spawn_sleep();
        let pid = fixture.pid();
        let mut controller = ProcessController::new(pid);
        controller
            .seize_all_threads()
            .expect("failed to seize sleep fixture threads");

        controller.detach_timed_out = true;
        controller.detach_all_best_effort();

        assert_eq!(
            controller.thread_count(),
            0,
            "final detach pass should interrupt and detach running threads instead of dropping them"
        );
        assert!(
            !controller.detach_timed_out,
            "successful final detach pass should clear the timed-out flag"
        );
    }

    #[test]
    fn detach_single_thread_keeps_live_thread_on_ambiguous_esrch() {
        let _serial = test_serial_guard();
        if !can_ptrace() {
            eprintln!("Skipping test: ptrace not available (check ptrace_scope)");
            return;
        }

        let fixture = ChildGuard::spawn_sleep();
        let pid = fixture.pid();
        let mut controller = ProcessController::new(pid);
        controller
            .seize_all_threads()
            .expect("failed to seize sleep fixture threads");

        controller
            .threads
            .insert(pid, ThreadState::PendingStop { generation: 1 });
        controller.set_detach_errno_for_test(pid, nix::errno::Errno::ESRCH);

        let outcome = controller.detach_single_thread(pid);
        assert!(
            matches!(outcome, DetachOutcome::Failed),
            "ambiguous ESRCH should keep the live thread tracked"
        );
        assert_eq!(
            controller.thread_count(),
            1,
            "live threads must stay tracked after ambiguous detach failures"
        );
        assert!(std::fs::metadata(format!("/proc/{pid}/task/{pid}")).is_ok());

        controller
            .threads
            .insert(pid, ThreadState::Running { generation: 0 });
        controller
            .detach_all()
            .expect("controller should still be able to detach the live thread later");
        assert_eq!(controller.thread_count(), 0);
    }

    #[test]
    fn detach_all_counts_reaps_done_during_initial_drain() {
        let _serial = test_serial_guard();
        if !can_ptrace() {
            eprintln!("Skipping test: ptrace not available (check ptrace_scope)");
            return;
        }

        let fixture = ChildGuard::spawn_sleep();
        let pid = fixture.pid();
        let mut controller = ProcessController::new(pid);
        controller
            .seize_all_threads()
            .expect("failed to seize sleep fixture threads");

        let killed = unsafe { libc::kill(pid, libc::SIGKILL) };
        assert_eq!(killed, 0, "failed to kill sleep fixture");
        std::thread::sleep(Duration::from_millis(25));

        let report = controller
            .detach_all()
            .expect("initial drain should reap the exiting tracee");
        assert_eq!(report.detached_threads, 0);
        assert_eq!(
            report.reaped_threads, 1,
            "threads removed during the initial drain should be counted"
        );
        assert_eq!(controller.thread_count(), 0);
    }
}
