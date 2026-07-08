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

use crate::ProcessExit;
use chronon_process::{Error, NativeThreadId, Result};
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

fn detach_deadline(started_at: Instant, max_tracked_threads: usize) -> Instant {
    started_at + detach_timeout_for_thread_count(max_tracked_threads)
}

fn map_proc_task_read_error(pid: i32, path: &str, err: std::io::Error) -> Error {
    match err.kind() {
        std::io::ErrorKind::NotFound => Error::ProcessNotFound { pid },
        std::io::ErrorKind::PermissionDenied => {
            Error::PermissionDenied(format!("cannot read {path}: {err}"))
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

/// Wait for a traced thread to report a stop status, bounded by timeout.
///
/// This is used during detach to avoid indefinite hangs if a thread does not
/// promptly transition into a ptrace-stop after `PTRACE_INTERRUPT`.
fn waitpid_tid_stop_with_timeout(tid: Pid, timeout: Duration) -> nix::Result<Option<WaitStatus>> {
    let deadline = Instant::now() + timeout;
    let mut idle_iterations = 0u32;
    loop {
        match waitpid_tid_only(tid, Some(WaitPidFlag::WNOHANG | WaitPidFlag::__WALL)) {
            Ok(WaitStatus::StillAlive) => {
                if Instant::now() >= deadline {
                    return Ok(None);
                }
                if idle_iterations < DETACH_YIELD_BEFORE_SLEEP {
                    std::thread::yield_now();
                } else {
                    std::thread::sleep(Duration::from_millis(1));
                }
                idle_iterations += 1;
            }
            Ok(status) => return Ok(Some(status)),
            Err(nix::errno::Errno::EINTR) => {}
            Err(e) => return Err(e),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
enum ReapWaitResult {
    #[default]
    NotReaped,
    Reaped(Option<(i32, ProcessExit)>),
}

impl ReapWaitResult {
    const fn reaped_without_status() -> Self {
        Self::Reaped(None)
    }

    const fn reaped_with(tid: i32, exit: ProcessExit) -> Self {
        Self::Reaped(Some((tid, exit)))
    }

    const fn is_reaped(self) -> bool {
        matches!(self, Self::Reaped(_))
    }

    const fn process_exit(self) -> Option<(i32, ProcessExit)> {
        match self {
            Self::Reaped(exit) => exit,
            Self::NotReaped => None,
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
fn handle_exit_and_reap(pid: Pid, timeout: Duration, context: &str) -> ReapWaitResult {
    if resume_after_exit_event(pid, context).is_err() {
        return ReapWaitResult::default();
    }
    reap_waitpid_loop(pid, timeout, EXIT_REAP_POLL_INTERVAL)
}

/// Shared poll loop for reaping a ptraced thread/process.
///
/// Handles `PTRACE_EVENT_EXIT` transparently, sleeping `poll_interval` between
/// non-blocking `waitpid` probes. Reports the terminal status when one is observed.
fn reap_waitpid_loop(pid: Pid, timeout: Duration, poll_interval: Duration) -> ReapWaitResult {
    let deadline = Instant::now() + timeout;

    loop {
        match waitpid_tid_only(pid, Some(WaitPidFlag::WNOHANG | WaitPidFlag::__WALL)) {
            Ok(WaitStatus::PtraceEvent(_, _, event)) if event == PTRACE_EVENT_EXIT => {
                if resume_after_exit_event(pid, "failed to resume exiting tracee").is_err() {
                    return ReapWaitResult::default();
                }
            }
            Err(nix::errno::Errno::ECHILD) => return ReapWaitResult::reaped_without_status(),
            Ok(WaitStatus::StillAlive) => {
                if Instant::now() >= deadline {
                    debug!(
                        target: "chronon::ptrace::reap",
                        tid = pid.as_raw(),
                        "timed out reaping tracee"
                    );
                    return ReapWaitResult::default();
                }
                std::thread::sleep(poll_interval);
            }
            Err(nix::errno::Errno::EINTR) => {}
            Ok(status) => {
                if let Some((tid, exit)) = ProcessExit::from_wait_status_with_pid(status) {
                    return ReapWaitResult::reaped_with(tid, exit);
                }
                debug!(
                    target: "chronon::ptrace::reap",
                    tid = pid.as_raw(),
                    ?status,
                    "unexpected wait status while reaping tracee"
                );
                return ReapWaitResult::default();
            }
            Err(err) => {
                debug!(
                    target: "chronon::ptrace::reap",
                    tid = pid.as_raw(),
                    error = %err,
                    "waitpid failed while reaping tracee"
                );
                return ReapWaitResult::default();
            }
        }
    }
}

/// Per-thread ptrace state.
///
/// ```text
/// Running --(PTRACE_INTERRUPT)--> PendingStop
/// PendingStop --(waitpid stop)--> Stopped
/// Stopped --(continue_thread)--> Running
/// Running/PendingStop --(exit event)--> [removed from map]
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ThreadState {
    Running { generation: u64 },
    PendingStop { generation: u64 },
    Stopped { reason: StopReason, generation: u64 },
}

enum DrainAction {
    Done(DrainSummary),
    Retry,
    Failed(Error),
}

enum WaitStatusOutcome {
    Transitioned(ThreadStopped),
    Resumed,
    Reaped(i32),
    Retry,
    Gone,
    InvalidThreadId(Error),
}

enum DetachOutcome {
    Detached,
    Reaped,
    Failed,
    InvalidThreadId(Error),
}

#[derive(Debug)]
enum ThreadLiveness {
    Alive,
    Gone,
    Unknown(std::io::Error),
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct DrainSummary {
    new_threads: usize,
    detached_threads: usize,
    reaped_threads: usize,
}

impl DrainSummary {
    const fn with_new_threads(new_threads: usize) -> Self {
        Self {
            new_threads,
            detached_threads: 0,
            reaped_threads: 0,
        }
    }

    const fn detached() -> Self {
        Self {
            new_threads: 0,
            detached_threads: 1,
            reaped_threads: 0,
        }
    }

    const fn reaped() -> Self {
        Self {
            new_threads: 0,
            detached_threads: 0,
            reaped_threads: 1,
        }
    }

    fn record_in(self, report: &mut DetachReport) {
        report.detached_threads += self.detached_threads;
        report.reaped_threads += self.reaped_threads;
    }

    const fn made_progress(self) -> bool {
        self.detached_threads > 0 || self.reaped_threads > 0
    }
}

/// Result of one iteration of the detach convergence loop.
#[derive(Default)]
struct DetachIterationResult {
    made_progress: bool,
    detached_count: usize,
    reaped_count: usize,
    drain_summary: DrainSummary,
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
    event_queue: Option<EventQueue>,
    detach_in_progress: bool,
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
            event_queue: None,
            detach_in_progress: false,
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

    fn thread_liveness(&self, tid: i32) -> ThreadLiveness {
        match std::fs::metadata(format!("/proc/{}/task/{tid}", self.pid)) {
            Ok(_) => ThreadLiveness::Alive,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => ThreadLiveness::Gone,
            Err(error) => ThreadLiveness::Unknown(error),
        }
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
                        self.threads.remove(&tid);
                        Err(Error::ThreadNotFound {
                            tid: NativeThreadId::try_from(tid)?,
                        })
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

    fn cleanup_threads_after_process_exit(&mut self) {
        let tids: Vec<i32> = self.threads.keys().copied().collect();
        for tid in tids {
            self.reap_detach_race(tid);
            self.threads.remove(&tid);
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
    pub fn enumerate_threads(&self) -> Result<Vec<NativeThreadId>> {
        self.threads
            .keys()
            .copied()
            .map(NativeThreadId::try_from)
            .collect()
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
                let is_self = self.pid == chronon_process::process_id_from_u32(std::process::id())?;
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
            Err(error) => {
                return Err(ptrace_error(format!("seize thread {tid}"), error));
            }
        }
        self.threads
            .insert(tid, ThreadState::Running { generation: 0 });
        self.record_event(Some(tid), EventKind::ThreadSeized)?;
        Ok(())
    }
    pub fn stop_thread(&mut self, native_tid: NativeThreadId) -> Result<ThreadStopped> {
        let tid = i32::try_from(native_tid.as_u64()).map_err(|_| Error::InvalidNativeThreadId {
            tid: i128::from(native_tid.as_u64()),
        })?;
        if let Some(ThreadState::Stopped { reason, generation }) = self.threads.get(&tid) {
            trace!(target: "chronon::ptrace::thread", tid, ?reason, "thread already stopped");
            return Ok(ThreadStopped::new(native_tid, *generation, *reason));
        }

        if !self.threads.contains_key(&tid) {
            self.seize_one_thread(tid)?;
            if !self.threads.contains_key(&tid) {
                return Err(Error::ThreadNotFound {
                    tid: NativeThreadId::try_from(tid)?,
                });
            }
        }

        let generation = match self.threads.get(&tid).copied() {
            Some(ThreadState::PendingStop { generation }) => generation,
            Some(ThreadState::Running { .. }) => self.request_stop_if_running(tid)?,
            _ => {
                return Err(Error::ThreadNotFound {
                    tid: NativeThreadId::try_from(tid)?,
                });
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
                    self.threads.remove(&tid);
                    Ok(ThreadResumed::new(native_tid, generation))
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
                self.threads.remove(&tid);
                Ok(ThreadResumed::new(native_tid, generation))
            }
            Err(error) => Err(ptrace_error(format!("continue thread {tid}"), error)),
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
    fn drain_events_internal(&mut self) -> Result<DrainSummary> {
        let mut summary = DrainSummary::default();

        // Poll each known thread individually to avoid stealing events from
        // other ProcessController instances sharing the same tracer process
        // (e.g. parallel tests). Using waitpid(-pgid) can consume ptrace stops
        // belonging to a different controller and resume threads it shouldn't.
        let tids: Vec<i32> = self.threads.keys().copied().collect();
        for tid in tids {
            loop {
                let status = match self
                    .waitpid_observed_tid(tid, Some(WaitPidFlag::WNOHANG | WaitPidFlag::__WALL))
                {
                    Ok(WaitStatus::StillAlive) => break,
                    Err(nix::errno::Errno::ECHILD) => {
                        self.threads.remove(&tid);
                        summary.reaped_threads += 1;
                        break;
                    }
                    Ok(s) => s,
                    Err(nix::errno::Errno::EINTR) => continue,
                    Err(e) => {
                        debug!(target: "chronon::ptrace::drain", tid, "waitpid error: {}", e);
                        break;
                    }
                };

                match self.dispatch_drain_status(tid, status) {
                    DrainAction::Done(delta) => {
                        summary.new_threads += delta.new_threads;
                        summary.detached_threads += delta.detached_threads;
                        summary.reaped_threads += delta.reaped_threads;
                        break;
                    }
                    DrainAction::Retry => continue,
                    DrainAction::Failed(error) => return Err(error),
                }
            }
        }

        Ok(summary)
    }

    pub fn drain_events(&mut self) -> Result<PollResult> {
        let summary = self.drain_events_internal()?;
        Ok(PollResult {
            new_threads: summary.new_threads,
        })
    }

    fn dispatch_drain_status(&mut self, tid: i32, status: WaitStatus) -> DrainAction {
        let pending_generation = self.pending_stop_generation(tid);

        if let WaitStatus::PtraceEvent(pid, _, PTRACE_EVENT_CLONE) = status {
            let action = self.handle_clone_in_drain(pid, pending_generation.is_some());
            if let Some(generation) = pending_generation {
                if let Err(error) =
                    self.transition_to_stopped(tid, generation, StopReason::Interrupted)
                {
                    return DrainAction::Failed(error);
                }
            }
            return action;
        }

        match self.classify_wait_status(tid, status, pending_generation) {
            WaitStatusOutcome::Transitioned(_) => DrainAction::Done(DrainSummary::default()),
            WaitStatusOutcome::Resumed => DrainAction::Retry,
            WaitStatusOutcome::Reaped(exited_tid) => {
                trace!(target: "chronon::ptrace::drain", tid = exited_tid, ?status, "thread exited");
                self.threads.remove(&exited_tid);
                DrainAction::Done(DrainSummary::reaped())
            }
            WaitStatusOutcome::Gone => {
                // The thread is exiting and resume failed, so it will not
                // produce another waitpid event before the detach deadline.
                self.threads.remove(&tid);
                DrainAction::Done(DrainSummary::reaped())
            }
            WaitStatusOutcome::InvalidThreadId(error) => DrainAction::Failed(error),
            WaitStatusOutcome::Retry => match status {
                WaitStatus::PtraceEvent(pid, sig, PTRACE_EVENT_STOP) => {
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
                    DrainAction::Done(DrainSummary::default())
                }

                WaitStatus::Stopped(pid, sig) => {
                    let reason = self.classify_stop(tid, sig);
                    let result = match reason {
                        StopReason::GroupStop => {
                            trace!(target: "chronon::ptrace::drain", tid, ?sig, "group-stop, using PTRACE_LISTEN");
                            ptrace_listen(pid)
                        }
                        StopReason::Signal(signal) => {
                            trace!(target: "chronon::ptrace::drain", tid, ?sig, "signal-delivery stop, forwarding");
                            ptrace::cont(pid, Some(signal))
                        }
                        StopReason::Interrupted | StopReason::Trap => ptrace::cont(pid, None),
                    };
                    if let Err(e) = result {
                        debug!(target: "chronon::ptrace::drain", tid, ?sig, "failed to resume after Stopped: {}", e);
                    }
                    DrainAction::Done(DrainSummary::default())
                }

                WaitStatus::PtraceEvent(pid, _, _) => {
                    if let Err(e) = ptrace::cont(pid, None) {
                        debug!(target: "chronon::ptrace::drain", "failed to resume after ptrace event: {}", e);
                    }
                    DrainAction::Done(DrainSummary::default())
                }

                _ => DrainAction::Done(DrainSummary::default()),
            },
        }
    }

    fn classify_wait_status(
        &mut self,
        tid: i32,
        status: WaitStatus,
        pending_generation: Option<u64>,
    ) -> WaitStatusOutcome {
        match status {
            WaitStatus::PtraceEvent(_, _, PTRACE_EVENT_CLONE) => WaitStatusOutcome::Retry,
            WaitStatus::PtraceEvent(pid, _, PTRACE_EVENT_EXIT) => {
                trace!(
                    target: "chronon::ptrace::event",
                    tid,
                    "PTRACE_EVENT_EXIT, resuming to terminal exit"
                );
                if resume_after_exit_event(pid, "failed to resume tracee after PTRACE_EVENT_EXIT")
                    .is_ok()
                {
                    WaitStatusOutcome::Resumed
                } else {
                    WaitStatusOutcome::Gone
                }
            }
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

    fn track_clone_child(&mut self, tid: i32, parent_tid: i32, state: ThreadState) -> DrainAction {
        let is_new = self.threads.insert(tid, state).is_none();
        trace!(target: "chronon::ptrace::drain", tid, parent_tid, "tracking clone child");
        if is_new {
            if let Err(error) = self.record_event(
                Some(tid),
                EventKind::ThreadCreated {
                    parent_tid: match NativeThreadId::try_from(parent_tid) {
                        Ok(parent_tid) => Some(parent_tid),
                        Err(error) => return DrainAction::Failed(error),
                    },
                },
            ) {
                return DrainAction::Failed(error);
            }
        }
        DrainAction::Done(DrainSummary::with_new_threads(usize::from(is_new)))
    }

    fn detach_or_track_clone_child(
        &mut self,
        tid: i32,
        parent_tid: i32,
        fallback_state: ThreadState,
    ) -> DrainAction {
        match self.detach_single_thread(tid) {
            DetachOutcome::Detached => DrainAction::Done(DrainSummary::detached()),
            DetachOutcome::Reaped => DrainAction::Done(DrainSummary::reaped()),
            DetachOutcome::Failed => self.track_clone_child(tid, parent_tid, fallback_state),
            DetachOutcome::InvalidThreadId(error) => DrainAction::Failed(error),
        }
    }

    fn handle_clone_in_drain(&mut self, pid: Pid, hold_parent: bool) -> DrainAction {
        let parent_tid = pid.as_raw();
        let detach_clone_child = self.detach_in_progress && hold_parent;
        trace!(target: "chronon::ptrace::drain", parent_tid, "PTRACE_EVENT_CLONE");

        let new_tid = match ptrace::getevent(pid)
            .and_then(|t| i32::try_from(t).map_err(|_| nix::errno::Errno::ERANGE))
        {
            Ok(t) => t,
            Err(e) => {
                debug!(target: "chronon::ptrace::drain", parent_tid, "getevent failed: {}", e);
                if hold_parent {
                    return DrainAction::Done(DrainSummary::default());
                }
                if let Err(cont_err) = ptrace::cont(pid, None) {
                    debug!(target: "chronon::ptrace::drain", parent_tid, "cont after getevent failure also failed: {}", cont_err);
                }
                return DrainAction::Retry;
            }
        };

        if !hold_parent {
            if let Err(e) = ptrace::cont(pid, None) {
                debug!(target: "chronon::ptrace::drain", parent_tid, "failed to resume parent after clone: {}", e);
            }
        }

        let new_nix_tid = Pid::from_raw(new_tid);
        let action = match waitpid_tid_stop_with_timeout(new_nix_tid, CLONE_CHILD_WAIT_TIMEOUT) {
            Ok(Some(WaitStatus::PtraceEvent(_, _, event))) if event == PTRACE_EVENT_EXIT => {
                trace!(
                    target: "chronon::ptrace::drain",
                    new_tid,
                    parent_tid,
                    "clone child hit PTRACE_EVENT_EXIT before tracking"
                );
                let reap = handle_exit_and_reap(
                    new_nix_tid,
                    CLONE_CHILD_WAIT_TIMEOUT,
                    "failed to resume exiting clone child in drain path",
                );
                if let Some((exited_tid, exit)) = reap.process_exit() {
                    self.record_root_process_exit(exited_tid, exit);
                }
                if reap.is_reaped() {
                    DrainAction::Done(DrainSummary::reaped())
                } else if detach_clone_child {
                    self.detach_or_track_clone_child(
                        new_tid,
                        parent_tid,
                        ThreadState::PendingStop { generation: 0 },
                    )
                } else {
                    DrainAction::Done(DrainSummary::default())
                }
            }
            Ok(Some(status)) => {
                if let Some((exited_tid, _)) = self.record_terminal_wait_status(status) {
                    debug!(target: "chronon::ptrace::drain", new_tid = exited_tid, ?status, "child exited before we could resume");
                    DrainAction::Done(DrainSummary::reaped())
                } else {
                    if detach_clone_child {
                        self.detach_or_track_clone_child(
                            new_tid,
                            parent_tid,
                            ThreadState::Stopped {
                                reason: StopReason::Interrupted,
                                generation: 0,
                            },
                        )
                    } else {
                        if let Err(e) = ptrace::cont(new_nix_tid, None) {
                            debug!(target: "chronon::ptrace::drain", new_tid, "failed to resume clone child: {}", e);
                        }
                        self.track_clone_child(
                            new_tid,
                            parent_tid,
                            ThreadState::Running { generation: 0 },
                        )
                    }
                }
            }
            Ok(None) => {
                debug!(
                    target: "chronon::ptrace::drain",
                    new_tid,
                    "timed out waiting for clone child initial stop"
                );
                if detach_clone_child {
                    self.detach_or_track_clone_child(
                        new_tid,
                        parent_tid,
                        ThreadState::PendingStop { generation: 0 },
                    )
                } else {
                    // Track as PendingStop so subsequent drain calls can
                    // discover and resume the child once it reports its stop.
                    self.track_clone_child(
                        new_tid,
                        parent_tid,
                        ThreadState::PendingStop { generation: 0 },
                    )
                }
            }
            Err(e) => {
                debug!(target: "chronon::ptrace::drain", new_tid, "waitpid for child failed: {}", e);
                if detach_clone_child {
                    self.detach_or_track_clone_child(
                        new_tid,
                        parent_tid,
                        ThreadState::PendingStop { generation: 0 },
                    )
                } else {
                    // Track as PendingStop so the child is not stranded.
                    self.track_clone_child(
                        new_tid,
                        parent_tid,
                        ThreadState::PendingStop { generation: 0 },
                    )
                }
            }
        };

        action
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
            Err(nix::errno::Errno::ESRCH) | Err(nix::errno::Errno::ECHILD) => {
                self.reap_detach_race(tid);
                match self.thread_liveness(tid) {
                    ThreadLiveness::Alive => {
                        debug!(
                            target: "chronon::ptrace::detach",
                            tid,
                            "detach reported ESRCH/ECHILD while thread still exists; keeping it tracked"
                        );
                        DetachOutcome::Failed
                    }
                    ThreadLiveness::Gone => {
                        self.threads.remove(&tid);
                        DetachOutcome::Reaped
                    }
                    ThreadLiveness::Unknown(error) => {
                        debug!(
                            target: "chronon::ptrace::detach",
                            tid,
                            %error,
                            "failed to determine thread liveness after detach; keeping it tracked"
                        );
                        DetachOutcome::Failed
                    }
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

    /// One iteration of the detach convergence loop: drain events, then
    /// attempt to stop Running threads, optionally wait for PendingStop
    /// threads, and detach Stopped threads.
    ///
    /// When `pending_stop_deadline` is `Some`, PendingStop threads are waited
    /// on with a per-thread timeout derived from the remaining budget.
    /// When `None`, PendingStop threads are skipped (best-effort mode).
    fn detach_convergence_iteration(
        &mut self,
        pending_stop_deadline: Option<Instant>,
    ) -> Result<DetachIterationResult> {
        let before_drain = self.threads.len();
        let drain_summary = self.drain_events_internal()?;
        let mut result = DetachIterationResult {
            made_progress: self.threads.len() != before_drain || drain_summary.made_progress(),
            drain_summary,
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
        self.detach_in_progress = true;
        let result = (|| {
            let mut report = DetachReport::default();
            if self.threads.is_empty() {
                return Ok(report);
            }

            let detach_started_at = Instant::now();
            let mut max_tracked_threads = self.threads.len();
            let mut idle_iterations: u32 = 0;

            loop {
                if self.threads.is_empty() {
                    return Ok(report);
                }

                let deadline = detach_deadline(detach_started_at, max_tracked_threads);
                let step = self.detach_convergence_iteration(Some(deadline))?;

                step.drain_summary.record_in(&mut report);
                report.detached_threads += step.detached_count;
                report.reaped_threads += step.reaped_count;
                max_tracked_threads = max_tracked_threads.max(self.threads.len());

                if self.threads.is_empty() {
                    return Ok(report);
                }

                if Instant::now() >= detach_deadline(detach_started_at, max_tracked_threads) {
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
        })();
        self.detach_in_progress = false;
        if result.is_ok() {
            self.detach_timed_out = false;
        }
        result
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
        self.detach_in_progress = true;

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

        self.detach_in_progress = false;
        self.detach_timed_out = !self.threads.is_empty();
    }

    fn reap_detach_race(&mut self, tid: i32) {
        let nix_tid = Pid::from_raw(tid);
        match waitpid_tid_only(nix_tid, Some(WaitPidFlag::__WALL | WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::PtraceEvent(_, _, event)) if event == PTRACE_EVENT_EXIT => {
                let reap = handle_exit_and_reap(
                    nix_tid,
                    DETACH_WAIT_TIMEOUT,
                    "failed to reap tracee after detach race",
                );
                if let Some((exited_tid, exit)) = reap.process_exit() {
                    self.record_root_process_exit(exited_tid, exit);
                }
            }
            Ok(status) => {
                self.record_terminal_wait_status(status);
            }
            Err(_) => {}
        }
    }

    fn wait_for_owned_stop(
        &mut self,
        target: i32,
        generation: u64,
        timeout: Duration,
    ) -> Result<ThreadStopped> {
        let target_pid = Pid::from_raw(target);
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
                            self.cleanup_threads_after_process_exit();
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

            if matches!(status, WaitStatus::PtraceEvent(_, _, PTRACE_EVENT_CLONE)) {
                trace!(target: "chronon::ptrace::thread", target, "PTRACE_EVENT_CLONE during stop");
                self.handle_clone_in_drain(target_pid, true);
                return self.transition_to_stopped(target, generation, StopReason::Interrupted);
            }

            match self.classify_wait_status(target, status, Some(generation)) {
                WaitStatusOutcome::Transitioned(stopped) => return Ok(stopped),
                WaitStatusOutcome::Resumed | WaitStatusOutcome::Retry => continue,
                WaitStatusOutcome::Reaped(exited_tid) => {
                    self.threads.remove(&exited_tid);
                    return Err(Error::ThreadNotFound {
                        tid: NativeThreadId::try_from(exited_tid)?,
                    });
                }
                WaitStatusOutcome::Gone => {
                    self.threads.remove(&target);
                    return Err(Error::ThreadNotFound {
                        tid: NativeThreadId::try_from(target)?,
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

/// Reap a previously-ptraced process using `__WALL` to handle residual
/// ptrace-exit zombies that plain `waitpid(pid, 0)` cannot see.
///
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReapProcessOutcome {
    Reaped,
    TimedOut,
}

pub fn reap_process(pid: i32, timeout: Duration) -> Result<ReapProcessOutcome> {
    let pid = Pid::from_raw(pid);
    let deadline = Instant::now() + timeout;
    loop {
        match waitpid_tid_only(pid, Some(WaitPidFlag::WNOHANG | WaitPidFlag::__WALL)) {
            Ok(WaitStatus::PtraceEvent(_, _, event)) if event == PTRACE_EVENT_EXIT => {
                resume_after_exit_event(pid, "failed to resume exiting process").map_err(
                    |error| ptrace_error(format!("continue exiting process {pid}"), error),
                )?;
            }
            Err(nix::errno::Errno::ECHILD) => return Ok(ReapProcessOutcome::Reaped),
            Ok(WaitStatus::StillAlive) if Instant::now() >= deadline => {
                return Ok(ReapProcessOutcome::TimedOut);
            }
            Ok(WaitStatus::StillAlive) => std::thread::sleep(PROCESS_REAP_POLL_INTERVAL),
            Err(nix::errno::Errno::EINTR) => {}
            Ok(status) if ProcessExit::from_wait_status_with_pid(status).is_some() => {
                return Ok(ReapProcessOutcome::Reaped);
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
        assert!(matches!(
            controller.thread_liveness(pid),
            ThreadLiveness::Alive
        ));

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

    #[test]
    fn detach_timeout_budget_extends_for_late_tracked_threads() {
        let single_thread_budget = detach_timeout_for_thread_count(1);
        let clone_expanded_budget = detach_timeout_for_thread_count(2);

        assert_eq!(single_thread_budget, DETACH_WAIT_TIMEOUT);
        assert_eq!(
            clone_expanded_budget,
            DETACH_WAIT_TIMEOUT.checked_mul(2).unwrap(),
            "late clone children should add a full per-thread detach budget"
        );

        let started_at = Instant::now();
        let initial_deadline = detach_deadline(started_at, 1);
        let extended_deadline = detach_deadline(started_at, 2);
        assert!(
            extended_deadline > initial_deadline,
            "growing the tracked thread set should extend the detach deadline"
        );
    }
}
