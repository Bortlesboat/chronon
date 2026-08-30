//! macOS spawn-tracing via ptrace + kqueue `EVFILT_PROC`.
//!
//! Uses `PT_TRACE_ME` for the initial exec handshake, replaces its trap with
//! `SIGSTOP`, then detaches. A kqueue watcher reports later execs without
//! leaving tracing state that wrapper children could inherit.

use super::{
    is_benign_detach_error, signal_process, terminal_process_exit, wait_for_startup_stop,
    ProcessExit, Result, SpawnTraceConfig, SpawnTraceError, SpawnTraceEvent,
};
use nix::sys::event::{EvFlags, EventFilter, FilterFlag, KEvent, Kqueue};
use nix::sys::ptrace;
use nix::sys::signal::Signal;
use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};
use nix::unistd::Pid;
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::time::{Duration, Instant};

/// macOS ptrace + kqueue spawn-trace session.
///
/// Combines an initial ptrace stop with a kqueue `EVFILT_PROC` watcher to
/// detect later exec events reliably on macOS.
#[must_use]
pub(super) struct SpawnTraceSessionImpl {
    pub(super) pid: Pid,
    events: ProcessEventWaiter,
    detach_stop_timeout: Duration,
    trace_state: TraceState,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum TraceState {
    InitialExecStop,
    Attached,
    Detached,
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
        if let Some(exit) = wait_for_startup_stop(
            pid,
            Instant::now() + config.initial_attach_timeout,
            startup_wait_flags(),
            is_startup_stop,
            super::SpawnTraceWait::InitialTraceStop,
        )? {
            return Err(SpawnTraceError::process_gone(exit));
        }
        tracing::debug!(
            target: "chronon::ptrace::startup",
            pid = pid.as_raw(),
            "macos startup initial trace stop observed"
        );
        let events = match ProcessEventWaiter::for_pid(pid) {
            Ok(events) => events,
            Err(err) => {
                let mut trace_state = TraceState::InitialExecStop;
                return match detach_tracee(pid, config.detach_stop_timeout, &mut trace_state) {
                    Ok(_) => Err(err),
                    Err(cleanup) => Err(err.with_cleanup(cleanup)),
                };
            }
        };
        Ok(Self {
            pid,
            events,
            detach_stop_timeout: config.detach_stop_timeout,
            trace_state: TraceState::InitialExecStop,
        })
    }

    /// Detach and return any terminal wait status consumed during cleanup.
    pub(super) fn detach_and_take_exit(&mut self) -> Result<Option<ProcessExit>> {
        detach_tracee(self.pid, self.detach_stop_timeout, &mut self.trace_state)
    }

    /// Non-blocking poll combining kqueue exec detection with `waitpid`.
    ///
    /// Startup ptrace is detached before this method is called, so the target
    /// and any children it forks run normally. `waitpid` is used only for the
    /// root child exit status; kqueue supplies root-process exec events.
    ///
    /// # Errors
    ///
    /// Returns an error if `waitpid` or `kevent` fails unexpectedly.
    pub(super) fn poll_event(&mut self) -> Result<SpawnTraceEvent> {
        let saw_exec = self.events.poll_exec()?;

        match waitpid(self.pid, Some(WaitPidFlag::WNOHANG)) {
            Ok(status @ (WaitStatus::Exited(_, _) | WaitStatus::Signaled(_, _, _))) => {
                tracing::debug!(
                    target: "chronon::ptrace::startup",
                    pid = self.pid.as_raw(),
                    ?status,
                    "macos startup observed process exit"
                );
                return terminal_process_exit(status).map(SpawnTraceEvent::ProcessGone);
            }
            Err(nix::errno::Errno::ECHILD) => {
                tracing::debug!(
                    target: "chronon::ptrace::startup",
                    pid = self.pid.as_raw(),
                    "macos startup tracee disappeared"
                );
                return Ok(SpawnTraceEvent::ProcessGone(ProcessExit::Disappeared));
            }
            Ok(WaitStatus::StillAlive) | Err(nix::errno::Errno::EINTR) => {}
            Ok(status) => {
                tracing::trace!(
                    target: "chronon::ptrace::startup",
                    pid = self.pid.as_raw(),
                    ?status,
                    "macos startup observed unrelated untraced wait status"
                );
            }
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

    /// Detach without redelivering the initial exec trap.
    ///
    /// macOS 26.6.2 redelivers `SIGTRAP` when `PT_DETACH` consumes the exec
    /// stop. Continue past the trap, stop with `SIGSTOP`, then detach and
    /// resume.
    ///
    /// # Errors
    ///
    /// Returns an error if the stop transition or detach fails.
    pub(super) fn release_initial_stop(&mut self) -> Result<()> {
        tracing::debug!(
            target: "chronon::ptrace::startup",
            pid = self.pid.as_raw(),
            "macos startup replacing initial exec trap before detach"
        );
        if let Some(exit) =
            detach_tracee(self.pid, self.detach_stop_timeout, &mut self.trace_state)?
        {
            return Err(SpawnTraceError::process_gone(exit));
        }
        Ok(())
    }
}

impl Drop for SpawnTraceSessionImpl {
    fn drop(&mut self) {
        if self.trace_state != TraceState::Detached {
            if let Err(error) =
                detach_tracee(self.pid, self.detach_stop_timeout, &mut self.trace_state)
            {
                tracing::warn!(
                    target: "chronon::ptrace::startup",
                    pid = self.pid.as_raw(),
                    %error,
                    "failed to detach startup tracee during drop"
                );
            }
        }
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
        // `EVFILT_PROC` plus `NOTE_EXEC` comes from Apple's `kevent(2)`
        // contract:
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
            EvFlags::EV_ADD | EvFlags::EV_ENABLE | EvFlags::EV_CLEAR,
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
            EvFlags::empty(),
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

fn detach_tracee(
    pid: Pid,
    detach_stop_timeout: Duration,
    state: &mut TraceState,
) -> Result<Option<ProcessExit>> {
    if *state == TraceState::Detached {
        return Ok(None);
    }

    tracing::trace!(
        target: "chronon::ptrace::startup",
        pid = pid.as_raw(),
        "macos startup detaching ptrace guard"
    );

    if *state == TraceState::InitialExecStop {
        ptrace::cont(pid, None).map_err(|err| {
            SpawnTraceError::operation("ptrace continue after initial exec stop", err)
        })?;
        *state = TraceState::Attached;
    }

    if let Some(exit) = signal_process(pid, libc::SIGSTOP, "kill(SIGSTOP) before trace detach")? {
        *state = TraceState::Detached;
        return Ok(Some(exit));
    }

    if let Some(exit) = wait_for_detach_stop(pid, Instant::now() + detach_stop_timeout)? {
        *state = TraceState::Detached;
        return Ok(Some(exit));
    }

    match ptrace::detach(pid, None) {
        Ok(()) => {
            *state = TraceState::Detached;
            tracing::trace!(
                target: "chronon::ptrace::startup",
                pid = pid.as_raw(),
                "macos startup detach succeeded"
            );
            // Darwin applies the group stop after PT_DETACH returns.
            std::thread::sleep(Duration::from_millis(1));
            signal_process(pid, libc::SIGCONT, "kill(SIGCONT) after trace detach")
        }
        Err(err) if is_benign_detach_error(err) => {
            *state = TraceState::Detached;
            Ok(Some(ProcessExit::Disappeared))
        }
        Err(err) => Err(SpawnTraceError::operation("ptrace detach", err)),
    }
}

fn wait_for_detach_stop(pid: Pid, deadline: Instant) -> Result<Option<ProcessExit>> {
    loop {
        match waitpid(pid, Some(startup_wait_flags())) {
            Ok(WaitStatus::Stopped(_, Signal::SIGTRAP)) => {
                ptrace::cont(pid, None).map_err(|err| {
                    SpawnTraceError::operation("ptrace continue past exec stop", err)
                })?;
                if let Some(exit) =
                    signal_process(pid, libc::SIGSTOP, "kill(SIGSTOP) before trace detach")?
                {
                    return Ok(Some(exit));
                }
            }
            Ok(WaitStatus::Stopped(_, _)) => return Ok(None),
            Ok(status @ (WaitStatus::Exited(_, _) | WaitStatus::Signaled(_, _, _))) => {
                return terminal_process_exit(status).map(Some);
            }
            Err(nix::errno::Errno::ECHILD) => return Ok(Some(ProcessExit::Disappeared)),
            Ok(WaitStatus::StillAlive | WaitStatus::Continued(_))
            | Err(nix::errno::Errno::EINTR) => {}
            Err(err) => {
                return Err(SpawnTraceError::operation(
                    "waitpid before macOS trace detach",
                    err,
                ));
            }
        }

        if Instant::now() >= deadline {
            return Err(SpawnTraceError::timed_out(
                super::SpawnTraceWait::DetachStop,
            ));
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn startup_wait_flags() -> WaitPidFlag {
    WaitPidFlag::WNOHANG | WaitPidFlag::WUNTRACED
}

fn is_startup_stop(status: &WaitStatus) -> bool {
    matches!(status, WaitStatus::Stopped(_, _))
}
