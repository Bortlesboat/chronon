//! macOS spawn-tracing via ptrace + kqueue `EVFILT_PROC`.
//!
//! Uses `PT_TRACE_ME` ptrace and a kqueue watcher with `NOTE_EXEC` to detect
//! exec transitions. The kqueue provides reliable exec notification while
//! ptrace handles the stop/resume lifecycle.

use super::{
    is_benign_detach_error, ProcessExit, Result, SpawnTraceConfig, SpawnTraceError,
    SpawnTraceEvent, SpawnTraceWait,
};
use nix::sys::event::{EventFilter, EventFlag, FilterFlag, KEvent, Kqueue};
use nix::sys::ptrace;
use nix::sys::signal::Signal;
use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};
use nix::unistd::Pid;
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::time::{Duration, Instant};

/// macOS ptrace + kqueue spawn-trace session.
///
/// Combines ptrace stop/resume with a kqueue `EVFILT_PROC` watcher to detect
/// exec events reliably on macOS.
pub(super) struct SpawnTraceSessionImpl {
    pid: Pid,
    events: ProcessEventWaiter,
    detach_stop_timeout: Duration,
}

impl SpawnTraceSessionImpl {
    /// Wait for the child's initial trace stop and register a kqueue
    /// `EVFILT_PROC` watcher for `NOTE_EXEC` events.
    ///
    /// # Errors
    ///
    /// Returns an error if the initial stop times out or kqueue registration
    /// fails.
    pub(super) fn attach_traceme_child(pid: i32, config: SpawnTraceConfig) -> Result<Self> {
        let pid = Pid::from_raw(pid);
        tracing::debug!(
            target: "chronon::ptrace::startup",
            pid = pid.as_raw(),
            "macos startup waiting for initial trace stop"
        );
        wait_for_startup_stop(pid, Instant::now() + config.initial_attach_timeout)?;
        tracing::debug!(
            target: "chronon::ptrace::startup",
            pid = pid.as_raw(),
            "macos startup initial trace stop observed"
        );
        let events = match ProcessEventWaiter::for_pid(pid) {
            Ok(events) => events,
            Err(err) => {
                detach_tracee_best_effort(pid, config.detach_stop_timeout);
                return Err(err);
            }
        };
        Ok(Self {
            pid,
            events,
            detach_stop_timeout: config.detach_stop_timeout,
        })
    }

    /// Get the raw PID of the traced child.
    pub(super) fn pid_raw(&self) -> i32 {
        self.pid.as_raw()
    }

    /// Non-blocking poll combining kqueue exec detection with `waitpid`.
    ///
    /// # Errors
    ///
    /// Returns an error if `waitpid`, `kevent`, or `ptrace::cont` fails
    /// unexpectedly.
    pub(super) fn poll_event(&mut self) -> Result<SpawnTraceEvent> {
        let saw_exec = self.events.poll_exec()?;

        match waitpid(
            self.pid,
            Some(WaitPidFlag::WNOHANG | WaitPidFlag::WUNTRACED),
        ) {
            Ok(WaitStatus::Stopped(_, signal)) => {
                // Suppress SIGSTOP/SIGTSTP during startup tracing to prevent
                // re-stop loops: forwarding SIGSTOP causes an immediate
                // re-stop, and the next waitpid sees another Stopped(SIGSTOP),
                // looping until the probe deadline expires. This matches the
                // Linux behavior in linux.rs. The target will receive these
                // signals normally after ptrace detachment.
                let resume_signal = match signal {
                    Signal::SIGTRAP | Signal::SIGSTOP | Signal::SIGTSTP => None,
                    other => Some(other),
                };
                tracing::trace!(
                    target: "chronon::ptrace::startup",
                    pid = self.pid.as_raw(),
                    signal = ?signal,
                    forward_signal = ?resume_signal,
                    "macos startup observed trace stop; resuming"
                );
                ptrace::cont(self.pid, resume_signal).map_err(|err| {
                    SpawnTraceError::operation("ptrace continue during startup", err)
                })?;
            }
            Ok(WaitStatus::Exited(_, code)) => {
                tracing::debug!(
                    target: "chronon::ptrace::startup",
                    pid = self.pid.as_raw(),
                    code,
                    "macos startup observed process exit"
                );
                return Ok(SpawnTraceEvent::ProcessGone(ProcessExit::Exited(code)));
            }
            Ok(WaitStatus::Signaled(_, sig, _)) => {
                tracing::debug!(
                    target: "chronon::ptrace::startup",
                    pid = self.pid.as_raw(),
                    signal = ?sig,
                    "macos startup observed signal exit"
                );
                return Ok(SpawnTraceEvent::ProcessGone(ProcessExit::Signaled(
                    sig as i32,
                )));
            }
            Err(nix::errno::Errno::ECHILD) => {
                tracing::debug!(
                    target: "chronon::ptrace::startup",
                    pid = self.pid.as_raw(),
                    "macos startup tracee disappeared"
                );
                return Ok(SpawnTraceEvent::ProcessGone(ProcessExit::Disappeared));
            }
            Ok(WaitStatus::StillAlive)
            | Ok(WaitStatus::Continued(_))
            | Err(nix::errno::Errno::EINTR) => {}
            Err(err) => {
                return Err(SpawnTraceError::operation(
                    "waitpid during macOS startup tracing",
                    err,
                ))
            }
        }

        if saw_exec {
            tracing::debug!(
                target: "chronon::ptrace::startup",
                pid = self.pid.as_raw(),
                "macos startup observed kqueue exec event"
            );
            Ok(SpawnTraceEvent::Exec)
        } else {
            Ok(SpawnTraceEvent::Idle)
        }
    }

    /// Resume the stopped child with `ptrace::cont`.
    ///
    /// # Errors
    ///
    /// Returns an error if the ptrace continue call fails.
    pub(super) fn resume(&self) -> Result<()> {
        tracing::trace!(
            target: "chronon::ptrace::startup",
            pid = self.pid.as_raw(),
            "macos startup resuming tracee"
        );
        ptrace::cont(self.pid, None)
            .map_err(|err| SpawnTraceError::operation("ptrace continue during startup", err))
    }
}

impl Drop for SpawnTraceSessionImpl {
    fn drop(&mut self) {
        detach_tracee_best_effort(self.pid, self.detach_stop_timeout);
    }
}

/// Install a `pre_exec` hook that calls `PT_TRACE_ME` so the child stops on
/// its first `exec`.
///
/// Apple documents `PT_TRACE_ME` in `ptrace(2)`:
/// https://developer.apple.com/library/archive/documentation/System/Conceptual/ManPages_iPhoneOS/man2/ptrace.2.html
pub(super) fn prepare_command_for_traced_startup(command: &mut Command) {
    // SAFETY: `pre_exec` must remain async-signal-safe. We call raw
    // `libc::ptrace` directly so no allocation-heavy wrapper runs in the child.
    unsafe {
        command.pre_exec(|| {
            if libc::ptrace(
                libc::PT_TRACE_ME,
                0,
                std::ptr::null_mut::<libc::c_char>(),
                0,
            ) == -1
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// Buffer for kevent results; one pid with one filter flag means at most
/// one event per poll, so 4 is comfortably generous.
const KEVENT_POLL_BUF_SIZE: usize = 4;

struct ProcessEventWaiter {
    kqueue: Kqueue,
}

impl ProcessEventWaiter {
    fn for_pid(pid: Pid) -> Result<Self> {
        // `EVFILT_PROC` plus `NOTE_EXEC`/`NOTE_EXIT` comes from Apple's
        // `kevent(2)` contract:
        // https://developer.apple.com/library/archive/documentation/System/Conceptual/ManPages_iPhoneOS/man2/kevent.2.html
        tracing::debug!(
            target: "chronon::ptrace::startup",
            pid = pid.as_raw(),
            "macos startup registering kqueue process watcher"
        );
        let kqueue = Kqueue::new().map_err(|err| SpawnTraceError::operation("kqueue()", err))?;
        let changes = [KEvent::new(
            pid.as_raw() as usize,
            EventFilter::EVFILT_PROC,
            EventFlag::EV_ADD | EventFlag::EV_ENABLE | EventFlag::EV_CLEAR,
            FilterFlag::NOTE_EXEC,
            0,
            0,
        )];
        let mut events = [];
        kqueue
            .kevent(&changes, &mut events, None)
            .map_err(|err| SpawnTraceError::operation("kevent registration", err))?;
        Ok(Self { kqueue })
    }

    fn poll_exec(&self) -> Result<bool> {
        let timeout = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let mut events = [KEvent::new(
            0,
            EventFilter::EVFILT_USER,
            EventFlag::empty(),
            FilterFlag::empty(),
            0,
            0,
        ); KEVENT_POLL_BUF_SIZE];
        let count = self
            .kqueue
            .kevent(&[], &mut events, Some(timeout))
            .map_err(|err| SpawnTraceError::operation("kevent wait", err))?;
        if count == 0 {
            return Ok(false);
        }
        tracing::trace!(
            target: "chronon::ptrace::startup",
            event_count = count,
            "macos startup polled kqueue events"
        );
        let mut saw_exec = false;
        for event in events.iter().take(count) {
            if event
                .filter()
                .map_err(|err| SpawnTraceError::operation("invalid kqueue event", err))?
                == EventFilter::EVFILT_PROC
            {
                saw_exec |= event.fflags().contains(FilterFlag::NOTE_EXEC);
            }
        }
        Ok(saw_exec)
    }
}

fn detach_tracee_best_effort(pid: Pid, detach_stop_timeout: Duration) {
    tracing::trace!(
        target: "chronon::ptrace::startup",
        pid = pid.as_raw(),
        "macos startup detaching ptrace guard"
    );
    match ptrace::detach(pid, None) {
        Ok(()) => {
            tracing::trace!(
                target: "chronon::ptrace::startup",
                pid = pid.as_raw(),
                "macos startup detach succeeded"
            );
            return;
        }
        Err(err) if is_benign_detach_error(err) => {
            tracing::trace!(
                target: "chronon::ptrace::startup",
                pid = pid.as_raw(),
                error = %err,
                "macos startup detach skipped due to benign error"
            );
            return;
        }
        Err(err) => {
            tracing::trace!(
                target: "chronon::ptrace::startup",
                pid = pid.as_raw(),
                error = %err,
                "macos startup initial detach failed; retrying after stop"
            );
        }
    }
    if let Err(err) = stop_tracee_for_cleanup(pid, detach_stop_timeout) {
        tracing::warn!(
            target: "chronon::ptrace::startup",
            "startup detach cleanup stop failed for pid {}: {}",
            pid,
            err
        );
    }
    if let Err(err) = ptrace::detach(pid, None) {
        if !is_benign_detach_error(err) {
            tracing::warn!(
                target: "chronon::ptrace::startup",
                "startup detach fallback failed for pid {}: {}",
                pid,
                err
            );
        }
    }
}

fn wait_for_startup_stop(pid: Pid, deadline: Instant) -> Result<()> {
    loop {
        match waitpid(pid, Some(WaitPidFlag::WNOHANG | WaitPidFlag::WUNTRACED)) {
            Ok(WaitStatus::Stopped(_, _)) => {
                tracing::trace!(
                    target: "chronon::ptrace::startup",
                    pid = pid.as_raw(),
                    "macos startup stop reached"
                );
                return Ok(());
            }
            Ok(WaitStatus::StillAlive) | Ok(WaitStatus::Continued(_)) => {}
            Ok(WaitStatus::Exited(_, code)) => {
                tracing::debug!(
                    target: "chronon::ptrace::startup",
                    pid = pid.as_raw(),
                    code,
                    "macos startup tracee exited before initial stop"
                );
                return Err(SpawnTraceError::operation(
                    "wait for initial trace stop",
                    format!("process exited before startup tracing with code {code}"),
                ));
            }
            Ok(WaitStatus::Signaled(_, sig, _)) => {
                tracing::debug!(
                    target: "chronon::ptrace::startup",
                    pid = pid.as_raw(),
                    signal = ?sig,
                    "macos startup tracee signaled before initial stop"
                );
                return Err(SpawnTraceError::operation(
                    "wait for initial trace stop",
                    format!("process signaled before startup tracing with {:?}", sig),
                ));
            }
            Err(nix::errno::Errno::EINTR) => continue,
            Err(nix::errno::Errno::ECHILD) => {
                return Err(SpawnTraceError::operation(
                    "wait for initial trace stop",
                    "tracee disappeared while waiting for startup stop",
                ))
            }
            Err(err) => {
                return Err(SpawnTraceError::operation(
                    "waitpid during macOS startup tracing",
                    err,
                ))
            }
        }
        if Instant::now() >= deadline {
            tracing::debug!(
                target: "chronon::ptrace::startup",
                pid = pid.as_raw(),
                "macos startup timed out waiting for initial stop"
            );
            return Err(SpawnTraceError::timed_out(SpawnTraceWait::InitialTraceStop));
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn stop_tracee_for_cleanup(pid: Pid, timeout: Duration) -> Result<()> {
    match waitpid(pid, Some(WaitPidFlag::WNOHANG | WaitPidFlag::WUNTRACED)) {
        Ok(WaitStatus::Stopped(_, _)) => {
            tracing::trace!(
                target: "chronon::ptrace::startup",
                pid = pid.as_raw(),
                "macos startup cleanup found tracee already stopped"
            );
            return Ok(());
        }
        Ok(WaitStatus::Exited(_, _))
        | Ok(WaitStatus::Signaled(_, _, _))
        | Err(nix::errno::Errno::ECHILD) => return Ok(()),
        Ok(WaitStatus::StillAlive)
        | Ok(WaitStatus::Continued(_))
        | Err(nix::errno::Errno::EINTR) => {}
        Err(err) => {
            return Err(SpawnTraceError::operation(
                "waitpid during macOS startup tracing",
                err,
            ))
        }
    }

    // SAFETY: `pid` is the traced child managed by this session. We only send
    // SIGSTOP to force a trace-stop before detach cleanup.
    tracing::trace!(
        target: "chronon::ptrace::startup",
        pid = pid.as_raw(),
        "macos startup forcing tracee stop for cleanup"
    );
    let ret = unsafe { libc::kill(pid.as_raw(), libc::SIGSTOP) };
    if ret != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            return Ok(());
        }
        return Err(SpawnTraceError::operation(
            "kill(SIGSTOP) before ptrace detach",
            err,
        ));
    }

    wait_for_startup_stop(pid, Instant::now() + timeout)
}
