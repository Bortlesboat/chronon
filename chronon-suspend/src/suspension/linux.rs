//! Process controller with seize-once pattern for efficient ptrace control.
//!
//! `ProcessController` seizes threads once at startup and uses
//! `PTRACE_INTERRUPT` for subsequent stops, eliminating the repeated
//! seize/detach overhead of the per-sample approach.
//!
//! Initial threads are discovered by reading `/proc/PID/task` at startup.
//! Subsequent thread creation is detected via `PTRACE_O_TRACECLONE` events:
//! when a traced thread calls `clone()`, the kernel reports a
//! `PTRACE_EVENT_CLONE` and stops the parent. Call `drain_events()` before
//! sampling to process these events, resume both parent and child, and update
//! the internal thread map.
//!
//! `PTRACE_O_TRACEEXIT` is also enabled so exit-in-progress threads surface a
//! `PTRACE_EVENT_EXIT` before dying. The wait paths below must resume that
//! event and then wait for the terminal exit status.
//!
//! Group-stops (from SIGSTOP/SIGTSTP/SIGTTIN/SIGTTOU) require `PTRACE_LISTEN`
//! instead of `PTRACE_CONT` for seized threads. We detect them via `getsiginfo`
//! returning `EINVAL` (per ptrace(2): group-stop has no siginfo).

use chronon_process::{Error, Result};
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

/// `PTRACE_EVENT_CLONE` (value 3) - thread creation via clone.
const PTRACE_EVENT_CLONE: i32 = libc::PTRACE_EVENT_CLONE;

/// `PTRACE_EVENT_EXIT` (value 6) - tracee is about to exit.
const PTRACE_EVENT_EXIT: i32 = libc::PTRACE_EVENT_EXIT;

/// `PTRACE_EVENT_STOP` (value 128) - not exposed in libc.
const PTRACE_EVENT_STOP: i32 = 128;

/// `PTRACE_LISTEN` request - not exposed in nix.
const PTRACE_LISTEN: libc::c_uint = 0x4208;

/// Upper bound for waiting a specific thread to stop after `PTRACE_INTERRUPT`.
const STOP_WAIT_TIMEOUT: Duration = Duration::from_millis(250);

/// Upper bound for waiting an auto-traced clone child initial stop.
const CLONE_CHILD_WAIT_TIMEOUT: Duration = Duration::from_millis(100);

/// Upper bound for waiting a running thread to stop before detach.
const DETACH_WAIT_TIMEOUT: Duration = Duration::from_millis(250);

/// Poll interval for reaping a thread after `PTRACE_EVENT_EXIT`.
/// Kept short (1ms) because the terminal exit status typically arrives almost
/// immediately after resuming from the exit-stop.
const EXIT_REAP_POLL_INTERVAL: Duration = Duration::from_millis(1);

/// Poll interval for reaping a whole process via `reap_process`.
/// Longer than the per-thread interval since this runs on a teardown path
/// where latency is less critical.
const PROCESS_REAP_POLL_INTERVAL: Duration = Duration::from_millis(50);

fn map_proc_task_read_error(pid: i32, path: &str, err: std::io::Error) -> Error {
    match err.kind() {
        std::io::ErrorKind::NotFound => Error::ProcessNotFound(format!("pid {pid}")),
        std::io::ErrorKind::PermissionDenied => {
            Error::PermissionDenied(format!("cannot read {path}: {err}"))
        }
        _ => Error::RuntimeError(format!("cannot read {path}: {err}")),
    }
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

/// Wait for a traced thread to report a stop status, bounded by timeout.
///
/// This is used during detach to avoid indefinite hangs if a thread does not
/// promptly transition into a ptrace-stop after `PTRACE_INTERRUPT`.
fn waitpid_tid_stop_with_timeout(tid: Pid, timeout: Duration) -> nix::Result<Option<WaitStatus>> {
    let deadline = Instant::now() + timeout;
    loop {
        match waitpid_tid_only(tid, Some(WaitPidFlag::WNOHANG | WaitPidFlag::__WALL)) {
            Ok(WaitStatus::StillAlive) => {
                if Instant::now() >= deadline {
                    return Ok(None);
                }
                std::thread::yield_now();
            }
            Ok(status) => return Ok(Some(status)),
            Err(nix::errno::Errno::EINTR) => {}
            Err(e) => return Err(e),
        }
    }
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

fn resume_after_exit_event(pid: Pid, context: &str) -> nix::Result<()> {
    match ptrace::cont(pid, None) {
        Ok(()) | Err(nix::errno::Errno::ESRCH) | Err(nix::errno::Errno::ECHILD) => Ok(()),
        Err(err) => {
            debug!(
                target: "chronon::ptrace::exit",
                tid = pid.as_raw(),
                error = %err,
                "{context}"
            );
            Err(err)
        }
    }
}

/// Resume from `PTRACE_EVENT_EXIT` and wait for the terminal exit status.
fn handle_exit_and_reap(pid: Pid, timeout: Duration, context: &str) -> bool {
    resume_after_exit_event(pid, context).is_ok()
        && reap_waitpid_loop(pid, timeout, EXIT_REAP_POLL_INTERVAL)
}

/// Shared poll loop for reaping a ptraced thread/process.
///
/// Handles `PTRACE_EVENT_EXIT` transparently, sleeping `poll_interval` between
/// non-blocking `waitpid` probes. Returns `true` once a terminal status
/// (`Exited` / `Signaled` / `ECHILD`) is observed.
fn reap_waitpid_loop(pid: Pid, timeout: Duration, poll_interval: Duration) -> bool {
    let deadline = Instant::now() + timeout;

    loop {
        match waitpid_tid_only(pid, Some(WaitPidFlag::WNOHANG | WaitPidFlag::__WALL)) {
            Ok(WaitStatus::PtraceEvent(_, _, event)) if event == PTRACE_EVENT_EXIT => {
                if resume_after_exit_event(pid, "failed to resume exiting tracee").is_err() {
                    return false;
                }
            }
            Ok(WaitStatus::Exited(_, _) | WaitStatus::Signaled(_, _, _)) => return true,
            Err(nix::errno::Errno::ECHILD) => return true,
            Ok(WaitStatus::StillAlive) => {
                if Instant::now() >= deadline {
                    debug!(
                        target: "chronon::ptrace::reap",
                        tid = pid.as_raw(),
                        "timed out reaping tracee"
                    );
                    return false;
                }
                std::thread::sleep(poll_interval);
            }
            Err(nix::errno::Errno::EINTR) => {}
            Ok(status) => {
                debug!(
                    target: "chronon::ptrace::reap",
                    tid = pid.as_raw(),
                    ?status,
                    "unexpected wait status while reaping tracee"
                );
                return false;
            }
            Err(err) => {
                debug!(
                    target: "chronon::ptrace::reap",
                    tid = pid.as_raw(),
                    error = %err,
                    "waitpid failed while reaping tracee"
                );
                return false;
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ThreadState {
    Running { generation: u64 },
    Stopped { reason: StopReason, generation: u64 },
}

impl ThreadState {
    fn generation(self) -> u64 {
        match self {
            Self::Running { generation } | Self::Stopped { generation, .. } => generation,
        }
    }
}

enum DrainAction {
    Done(usize),
    Retry,
}

pub struct ProcessController {
    pid: i32,
    threads: BTreeMap<i32, ThreadState>,
    event_queue: Option<EventQueue>,
}

impl ProcessController {
    #[must_use]
    pub fn new(pid: i32) -> Self {
        Self {
            pid,
            threads: BTreeMap::new(),
            event_queue: None,
        }
    }

    pub fn enable_event_recording(&mut self) -> EventQueue {
        let queue = EventQueue::new();
        self.event_queue = Some(queue.clone());
        queue
    }

    #[must_use]
    pub fn event_queue(&self) -> Option<&EventQueue> {
        self.event_queue.as_ref()
    }

    fn record_event(&self, thread_id: Option<i32>, kind: EventKind) {
        if let Some(ref queue) = self.event_queue {
            queue.record(thread_id, kind);
        }
    }

    #[must_use]
    pub fn pid(&self) -> i32 {
        self.pid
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
    pub fn enumerate_threads(&self) -> Result<Vec<i32>> {
        Ok(self.threads.keys().copied().collect())
    }

    fn discover_threads_from_proc(&self) -> Result<Vec<i32>> {
        let path = format!("/proc/{}/task", self.pid);
        let entries =
            std::fs::read_dir(&path).map_err(|e| map_proc_task_read_error(self.pid, &path, e))?;

        Ok(entries
            .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
            .collect())
    }
    pub fn seize_all_threads(&mut self) -> Result<()> {
        let tids = self.discover_threads_from_proc()?;
        debug!(
            target: "chronon::ptrace::attach",
            pid = self.pid,
            thread_count = tids.len(),
            "discovered threads for ptrace attach"
        );
        for tid in tids {
            if !self.threads.contains_key(&tid) {
                self.seize_one_thread(tid)?;
            }
        }
        debug!(
            target: "chronon::ptrace::attach",
            pid = self.pid,
            tracked_threads = self.threads.len(),
            "ptrace attach thread seize complete"
        );
        Ok(())
    }
    pub fn refresh_threads(&mut self) -> Result<PollResult> {
        self.drain_events()
    }

    fn seize_one_thread(&mut self, tid: i32) -> Result<()> {
        let nix_tid = Pid::from_raw(tid);

        // Enable clone and exit ptrace events for the whole traced thread group.
        match ptrace::seize(
            nix_tid,
            ptrace::Options::PTRACE_O_TRACECLONE | ptrace::Options::PTRACE_O_TRACEEXIT,
        ) {
            Ok(()) => {
                debug!(target: "chronon::ptrace::thread", tid, "seize successful");
            }
            Err(nix::errno::Errno::ESRCH) => {
                debug!(target: "chronon::ptrace::thread", tid, "thread exited before seize, skipping");
                return Ok(());
            }
            Err(nix::errno::Errno::EPERM) => {
                if self.threads.contains_key(&tid) {
                    // Thread was auto-traced via PTRACE_O_TRACECLONE and is
                    // already in our map — this is the expected case.
                    debug!(target: "chronon::ptrace::thread", tid, "already traced via TRACECLONE, skipping seize");
                    return Ok(());
                }
                // Not in our thread map — real permission error.
                let is_self = self.pid == std::process::id() as i32;
                if is_self {
                    return Err(Error::PermissionDenied(format!(
                        "cannot ptrace own process (pid {}): a process cannot ptrace \
                         its own threads. Use native=True only when profiling a \
                         different process",
                        self.pid,
                    )));
                }
                // EPERM here commonly means either ptrace policy blocked the
                // attach, or another tracer is still attached to the target.
                return Err(Error::PermissionDenied(format!(
                    "ptrace seize failed for tid {tid} in pid {} (EPERM). \
                     The target may already be traced, or the kernel may be \
                     denying ptrace access.\nCheck /proc/sys/kernel/yama/ptrace_scope, \
                     CAP_SYS_PTRACE / sudo, and whether another tracer is still \
                     attached.",
                    self.pid,
                )));
            }
            Err(e) => {
                return Err(Error::RuntimeError(format!("seize {tid}: {e}")));
            }
        }
        self.threads
            .insert(tid, ThreadState::Running { generation: 0 });
        self.record_event(Some(tid), EventKind::ThreadSeized);
        Ok(())
    }
    pub fn stop_thread(&mut self, tid: i32) -> Result<ThreadStopped> {
        if let Some(ThreadState::Stopped { reason, generation }) = self.threads.get(&tid) {
            trace!(target: "chronon::ptrace::thread", tid, ?reason, "thread already stopped");
            return Ok(ThreadStopped::new(tid, *generation, *reason));
        }

        if !self.threads.contains_key(&tid) {
            self.seize_one_thread(tid)?;
            if !self.threads.contains_key(&tid) {
                return Err(Error::ProcessNotFound(format!("{tid} exited")));
            }
        }

        let nix_tid = Pid::from_raw(tid);
        trace!(target: "chronon::ptrace::thread", tid, "sending PTRACE_INTERRUPT");
        let generation = self
            .threads
            .get(&tid)
            .map(|state| state.generation().saturating_add(1))
            .unwrap_or(1);

        match ptrace::interrupt(nix_tid) {
            Ok(()) => self.wait_for_thread(tid, generation, STOP_WAIT_TIMEOUT),
            Err(nix::errno::Errno::ESRCH) => {
                self.threads.remove(&tid);
                Err(Error::ProcessNotFound(format!("{tid} exited")))
            }
            Err(e) => Err(Error::RuntimeError(format!("interrupt {tid}: {e}"))),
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
    ) -> Result<ThreadResumed> {
        let tid = stopped.tid();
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
                    self.record_event(Some(tid), EventKind::ThreadResumed);
                    Ok(ThreadResumed::new(tid, generation))
                }
                Err(nix::errno::Errno::ESRCH) => {
                    self.threads.remove(&tid);
                    Ok(ThreadResumed::new(tid, generation))
                }
                Err(e) => Err(Error::RuntimeError(format!("listen {tid}: {e}"))),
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
                return Err(Error::RuntimeError(format!(
                    "stale or mismatched stop token for tid {tid}"
                )));
            }
        };

        trace!(target: "chronon::ptrace::thread", tid, ?resume_signal, "resuming thread with PTRACE_CONT");
        match ptrace::cont(nix_tid, resume_signal) {
            Ok(()) => {
                self.threads
                    .insert(tid, ThreadState::Running { generation });
                self.record_event(Some(tid), EventKind::ThreadResumed);
                Ok(ThreadResumed::new(tid, generation))
            }
            Err(nix::errno::Errno::ESRCH) => {
                self.threads.remove(&tid);
                Ok(ThreadResumed::new(tid, generation))
            }
            Err(e) => Err(Error::RuntimeError(format!("cont {tid}: {e}"))),
        }
    }

    /// Drain pending ptrace events (clone, exit, signals).
    ///
    /// Uses non-blocking per-thread `waitpid` calls to discover new threads via
    /// `PTRACE_EVENT_CLONE` and detect dead threads. Both parent and child are
    /// resumed after a clone event so execution continues.
    /// # Errors
    ///
    /// Returns an error if the underlying `waitpid` call fails with an
    /// unrecoverable errno (anything other than `EINTR` or `ECHILD`).
    pub fn drain_events(&mut self) -> Result<PollResult> {
        let mut new_threads = 0;

        // Poll each known thread individually to avoid stealing events from
        // other ProcessController instances sharing the same tracer process
        // (e.g. parallel tests). Using waitpid(-pgid) can consume ptrace stops
        // belonging to a different controller and resume threads it shouldn't.
        let tids: Vec<i32> = self.threads.keys().copied().collect();
        for tid in tids {
            loop {
                let status = match waitpid_tid_only(
                    Pid::from_raw(tid),
                    Some(WaitPidFlag::WNOHANG | WaitPidFlag::__WALL),
                ) {
                    Ok(WaitStatus::StillAlive) => break,
                    Err(nix::errno::Errno::ECHILD) => {
                        self.threads.remove(&tid);
                        break;
                    }
                    Ok(s) => s,
                    Err(nix::errno::Errno::EINTR) => continue,
                    Err(e) => {
                        debug!(target: "chronon::ptrace::drain", tid, "waitpid error: {}", e);
                        break;
                    }
                };

                match self.dispatch_drain_status(status) {
                    DrainAction::Done(n) => {
                        new_threads += n;
                        break;
                    }
                    DrainAction::Retry => continue,
                }
            }
        }

        Ok(PollResult { new_threads })
    }

    fn dispatch_drain_status(&mut self, status: WaitStatus) -> DrainAction {
        match status {
            WaitStatus::PtraceEvent(pid, _, event) if event == PTRACE_EVENT_CLONE => {
                self.handle_clone_in_drain(pid)
            }

            WaitStatus::PtraceEvent(pid, _, event) if event == PTRACE_EVENT_EXIT => {
                let tid = pid.as_raw();
                trace!(
                    target: "chronon::ptrace::drain",
                    tid,
                    "PTRACE_EVENT_EXIT, resuming to terminal exit"
                );
                match resume_after_exit_event(
                    pid,
                    "failed to resume tracee after PTRACE_EVENT_EXIT",
                ) {
                    Ok(()) => DrainAction::Retry,
                    Err(_) => DrainAction::Done(0),
                }
            }

            WaitStatus::PtraceEvent(pid, sig, event) if event == PTRACE_EVENT_STOP => {
                let tid = pid.as_raw();
                let reason = self.classify_ptrace_event_stop(tid, sig);
                trace!(target: "chronon::ptrace::drain", tid, ?reason, "PTRACE_EVENT_STOP");
                let result = match reason {
                    StopReason::GroupStop => ptrace_listen(pid),
                    StopReason::Signal(signal) => ptrace::cont(pid, Some(signal)),
                    _ => ptrace::cont(pid, None),
                };
                if let Err(e) = result {
                    debug!(
                        target: "chronon::ptrace::drain",
                        tid,
                        ?reason,
                        "failed to resume after PTRACE_EVENT_STOP: {}",
                        e
                    );
                }
                DrainAction::Done(0)
            }

            WaitStatus::Stopped(pid, sig) => {
                let tid = pid.as_raw();
                if is_group_stop(tid, sig) {
                    trace!(target: "chronon::ptrace::drain", tid, ?sig, "group-stop, using PTRACE_LISTEN");
                    if let Err(e) = ptrace_listen(pid) {
                        tracing::warn!(target: "chronon::ptrace::drain", tid, ?sig, "PTRACE_LISTEN failed for group-stopped thread, thread may remain stopped: {}", e);
                    }
                } else {
                    trace!(target: "chronon::ptrace::drain", tid, ?sig, "signal-delivery stop, forwarding");
                    if let Err(e) = ptrace::cont(pid, Some(sig)) {
                        debug!(target: "chronon::ptrace::drain", tid, ?sig, "failed to forward signal: {}", e);
                    }
                }
                DrainAction::Done(0)
            }

            WaitStatus::PtraceEvent(pid, _, _) => {
                if let Err(e) = ptrace::cont(pid, None) {
                    debug!(target: "chronon::ptrace::drain", "failed to resume after ptrace event: {}", e);
                }
                DrainAction::Done(0)
            }

            WaitStatus::Exited(pid, code) => {
                let tid = pid.as_raw();
                trace!(target: "chronon::ptrace::drain", tid, code, "thread exited");
                self.threads.remove(&tid);
                DrainAction::Done(0)
            }

            WaitStatus::Signaled(pid, sig, _) => {
                let tid = pid.as_raw();
                trace!(target: "chronon::ptrace::drain", tid, ?sig, "thread killed by signal");
                self.threads.remove(&tid);
                DrainAction::Done(0)
            }

            _ => DrainAction::Done(0),
        }
    }

    fn handle_clone_in_drain(&mut self, pid: Pid) -> DrainAction {
        let parent_tid = pid.as_raw();
        trace!(target: "chronon::ptrace::drain", parent_tid, "PTRACE_EVENT_CLONE");

        let new_tid = match ptrace::getevent(pid)
            .and_then(|t| i32::try_from(t).map_err(|_| nix::errno::Errno::ERANGE))
        {
            Ok(t) => t,
            Err(e) => {
                debug!(target: "chronon::ptrace::drain", parent_tid, "getevent failed: {}", e);
                if let Err(cont_err) = ptrace::cont(pid, None) {
                    debug!(target: "chronon::ptrace::drain", parent_tid, "cont after getevent failure also failed: {}", cont_err);
                }
                return DrainAction::Retry;
            }
        };

        if let Err(e) = ptrace::cont(pid, None) {
            debug!(target: "chronon::ptrace::drain", parent_tid, "failed to resume parent after clone: {}", e);
        }

        let new_nix_tid = Pid::from_raw(new_tid);
        match waitpid_tid_stop_with_timeout(new_nix_tid, CLONE_CHILD_WAIT_TIMEOUT) {
            Ok(Some(WaitStatus::PtraceEvent(_, _, event))) if event == PTRACE_EVENT_EXIT => {
                trace!(
                    target: "chronon::ptrace::drain",
                    new_tid,
                    parent_tid,
                    "clone child hit PTRACE_EVENT_EXIT before tracking"
                );
                let _ = handle_exit_and_reap(
                    new_nix_tid,
                    CLONE_CHILD_WAIT_TIMEOUT,
                    "failed to resume exiting clone child in drain path",
                );
                DrainAction::Done(0)
            }
            Ok(Some(WaitStatus::Exited(_, _) | WaitStatus::Signaled(_, _, _))) => {
                debug!(target: "chronon::ptrace::drain", new_tid, "child exited before we could resume");
                DrainAction::Done(0)
            }
            Ok(Some(_)) => {
                if let Err(e) = ptrace::cont(new_nix_tid, None) {
                    debug!(target: "chronon::ptrace::drain", new_tid, "failed to resume clone child: {}", e);
                }
                self.threads
                    .insert(new_tid, ThreadState::Running { generation: 0 });
                trace!(target: "chronon::ptrace::drain", new_tid, parent_tid, "new thread added");
                self.record_event(
                    Some(new_tid),
                    EventKind::ThreadCreated {
                        parent_tid: Some(parent_tid),
                    },
                );
                DrainAction::Done(1)
            }
            Ok(None) => {
                debug!(
                    target: "chronon::ptrace::drain",
                    new_tid,
                    "timed out waiting for clone child initial stop"
                );
                DrainAction::Done(0)
            }
            Err(e) => {
                debug!(target: "chronon::ptrace::drain", new_tid, "waitpid for child failed: {}", e);
                DrainAction::Done(0)
            }
        }
    }

    pub fn try_detach_all(&mut self) -> Result<DetachReport> {
        let tracked_before = self.threads.len();
        self.detach_all();
        Ok(DetachReport {
            detached_threads: tracked_before.saturating_sub(self.threads.len()),
            reaped_threads: 0,
        })
    }

    pub fn detach_all(&mut self) {
        // Drain any pending auto-traced children before detaching
        if let Err(e) = self.drain_events() {
            debug!(target: "chronon::ptrace::detach", "drain_events failed during detach: {}", e);
        }

        let tids: Vec<_> = self.threads.keys().copied().collect();

        for tid in tids {
            let nix_tid = Pid::from_raw(tid);
            if matches!(self.threads.get(&tid), Some(ThreadState::Running { .. }))
                && ptrace::interrupt(nix_tid).is_ok()
            {
                // The waitpid might return a CLONE event if the thread was
                // mid-clone when we interrupted it. We must handle this to
                // avoid orphaning the auto-traced child thread.
                match waitpid_tid_stop_with_timeout(nix_tid, DETACH_WAIT_TIMEOUT) {
                    Ok(Some(WaitStatus::PtraceEvent(_, _, event)))
                        if event == PTRACE_EVENT_CLONE =>
                    {
                        if let Ok(new_tid_raw) = ptrace::getevent(nix_tid)
                            .and_then(|t| i32::try_from(t).map_err(|_| nix::errno::Errno::ERANGE))
                        {
                            let new_nix_tid = Pid::from_raw(new_tid_raw);
                            // The child is usually already stopped (kernel guarantee), but keep
                            // this bounded to avoid hanging teardown if the wait is delayed.
                            let child_exited = match waitpid_tid_stop_with_timeout(
                                new_nix_tid,
                                DETACH_WAIT_TIMEOUT,
                            ) {
                                Ok(Some(WaitStatus::PtraceEvent(_, _, event)))
                                    if event == PTRACE_EVENT_EXIT =>
                                {
                                    handle_exit_and_reap(
                                        new_nix_tid,
                                        DETACH_WAIT_TIMEOUT,
                                        "failed to resume exiting clone child during detach",
                                    )
                                }
                                _ => false,
                            };
                            if !child_exited {
                                if let Err(e) = ptrace::detach(new_nix_tid, None) {
                                    debug!(target: "chronon::ptrace::detach", new_tid_raw, "failed to detach clone child: {}", e);
                                }
                            }
                        }
                    }
                    Ok(Some(WaitStatus::PtraceEvent(_, _, event)))
                        if event == PTRACE_EVENT_EXIT =>
                    {
                        if handle_exit_and_reap(
                            nix_tid,
                            DETACH_WAIT_TIMEOUT,
                            "failed to resume exiting thread during detach",
                        ) {
                            self.record_event(Some(tid), EventKind::ThreadDetached);
                            continue;
                        }
                    }
                    Ok(Some(_) | None) => {}
                    Err(e) => {
                        debug!(target: "chronon::ptrace::detach", tid, "waitpid during detach failed: {}", e);
                    }
                }
            }

            if let Err(e) = ptrace::detach(nix_tid, None) {
                if e == nix::errno::Errno::ESRCH {
                    // Thread died during the detach window (between
                    // drain_events and here). Consume the pending
                    // ptrace-exit event so the zombie is properly reaped
                    // and doesn't block a later waitpid from the caller.
                    let _ =
                        waitpid_tid_only(nix_tid, Some(WaitPidFlag::__WALL | WaitPidFlag::WNOHANG));
                }
                debug!(target: "chronon::ptrace::detach", tid, "failed to detach thread: {}", e);
            }
            self.record_event(Some(tid), EventKind::ThreadDetached);
        }

        self.threads.clear();
    }

    fn wait_for_thread(
        &mut self,
        target: i32,
        generation: u64,
        timeout: Duration,
    ) -> Result<ThreadStopped> {
        let target_pid = Pid::from_raw(target);
        let deadline = Instant::now() + timeout;

        loop {
            let status = match waitpid_tid_only(
                target_pid,
                Some(WaitPidFlag::WNOHANG | WaitPidFlag::__WALL),
            ) {
                Ok(WaitStatus::StillAlive) => {
                    if Instant::now() >= deadline {
                        if !chronon_process::state::process_exists(self.pid) {
                            debug!(
                                target: "chronon::ptrace::thread",
                                pid = self.pid,
                                tid = target,
                                "target process exited while waiting for thread stop"
                            );
                            // Process is confirmed gone. Clear all tracked threads to
                            // prevent later ptrace calls on dead TIDs.
                            self.threads.clear();
                            return Err(Error::ProcessNotFound(format!(
                                "process {} exited while waiting for tid {}",
                                self.pid, target
                            )));
                        }
                        return Err(Error::RuntimeError(format!(
                            "waitpid timeout for tid {target} after PTRACE_INTERRUPT"
                        )));
                    }
                    std::thread::yield_now();
                    continue;
                }
                Ok(s) => s,
                Err(nix::errno::Errno::EINTR) => continue,
                Err(nix::errno::Errno::ECHILD) => {
                    self.threads.remove(&target);
                    return Err(Error::ProcessNotFound(format!("{target} exited")));
                }
                Err(e) => return Err(Error::RuntimeError(format!("waitpid: {e}"))),
            };

            match status {
                WaitStatus::Stopped(_, sig) => {
                    let reason = self.classify_stop(target, sig);
                    self.threads
                        .insert(target, ThreadState::Stopped { reason, generation });
                    return Ok(ThreadStopped::new(target, generation, reason));
                }
                WaitStatus::PtraceEvent(_, _, event) if event == PTRACE_EVENT_CLONE => {
                    // Thread cloned between our PTRACE_INTERRUPT and waitpid.
                    // Process the child, then return the parent as stopped.
                    trace!(target: "chronon::ptrace::thread", target, "PTRACE_EVENT_CLONE during stop");

                    if let Ok(new_tid) = ptrace::getevent(target_pid)
                        .and_then(|t| i32::try_from(t).map_err(|_| nix::errno::Errno::ERANGE))
                    {
                        let new_nix_tid = Pid::from_raw(new_tid);

                        // Wait for child's initial stop. The child is guaranteed
                        // to already be stopped — ptrace auto-attaches and stops
                        // it before reporting the clone event to the tracer.
                        // See ptrace(2): "Automatically attached children stop
                        // with PTRACE_EVENT_STOP"
                        match waitpid_tid_stop_with_timeout(new_nix_tid, CLONE_CHILD_WAIT_TIMEOUT) {
                            Ok(Some(WaitStatus::PtraceEvent(_, _, event)))
                                if event == PTRACE_EVENT_EXIT =>
                            {
                                let _ = handle_exit_and_reap(new_nix_tid, CLONE_CHILD_WAIT_TIMEOUT, "failed to resume exiting clone child while interrupting parent");
                            }
                            Ok(Some(WaitStatus::Exited(_, _) | WaitStatus::Signaled(_, _, _))) => {}
                            Err(e) => {
                                debug!(target: "chronon::ptrace::thread", new_tid, "waitpid for clone child failed: {}", e);
                            }
                            Ok(Some(_)) => {
                                if let Err(e) = ptrace::cont(new_nix_tid, None) {
                                    debug!(target: "chronon::ptrace::thread", new_tid, "failed to resume clone child: {}", e);
                                }
                                self.threads
                                    .insert(new_tid, ThreadState::Running { generation: 0 });
                                self.record_event(
                                    Some(new_tid),
                                    EventKind::ThreadCreated {
                                        parent_tid: Some(target),
                                    },
                                );
                            }
                            Ok(None) => {
                                debug!(
                                    target: "chronon::ptrace::thread",
                                    new_tid,
                                    "timed out waiting for clone child stop while interrupting parent"
                                );
                            }
                        }
                    }

                    // The parent is stopped at the clone trap
                    self.threads.insert(
                        target,
                        ThreadState::Stopped {
                            reason: StopReason::Interrupted,
                            generation,
                        },
                    );
                    return Ok(ThreadStopped::new(
                        target,
                        generation,
                        StopReason::Interrupted,
                    ));
                }
                WaitStatus::PtraceEvent(_, _, event) if event == PTRACE_EVENT_EXIT => {
                    if resume_after_exit_event(
                        target_pid,
                        "failed to resume tracee after PTRACE_EVENT_EXIT while stopping thread",
                    )
                    .is_err()
                    {
                        self.threads.remove(&target);
                        return Err(Error::ProcessNotFound(format!(
                            "exiting tid {target} failed to resume"
                        )));
                    }
                    continue;
                }
                WaitStatus::PtraceEvent(_, sig, event) => {
                    let reason = if event == PTRACE_EVENT_STOP {
                        self.classify_ptrace_event_stop(target, sig)
                    } else {
                        StopReason::Trap
                    };
                    self.threads
                        .insert(target, ThreadState::Stopped { reason, generation });
                    return Ok(ThreadStopped::new(target, generation, reason));
                }
                WaitStatus::Exited(_, _) | WaitStatus::Signaled(_, _, _) => {
                    self.threads.remove(&target);
                    return Err(Error::ProcessNotFound(format!("{target} exited")));
                }
                _ => {}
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
            self.record_event(Some(tid), EventKind::GroupStopDetected);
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
        self.detach_all();
    }
}

/// Reap a previously-ptraced process using `__WALL` to handle residual
/// ptrace-exit zombies that plain `waitpid(pid, 0)` cannot see.
///
/// Non-blocking with a bounded timeout. Returns `true` if the process was
/// reaped, `false` on timeout or error.
pub fn reap_process(pid: i32, timeout: Duration) -> bool {
    reap_waitpid_loop(Pid::from_raw(pid), timeout, PROCESS_REAP_POLL_INTERVAL)
}
