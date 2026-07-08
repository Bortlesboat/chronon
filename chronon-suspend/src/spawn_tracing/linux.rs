//! Linux spawn-tracing via `ptrace(PTRACE_O_TRACEEXEC)`.
//!
//! Uses ptrace to observe exec events in a spawned child during startup.
//! The session detaches cleanly on drop, forcing a stop first when needed.

use super::{
    is_benign_detach_error, stop_tracee_for_cleanup, terminal_process_exit, wait_for_startup_stop,
    ProcessExit, Result, SpawnTraceConfig, SpawnTraceError, SpawnTraceEvent,
};
use nix::sys::ptrace;
use nix::sys::signal::Signal;
use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};
use nix::unistd::Pid;
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::time::{Duration, Instant};

/// Linux ptrace-based spawn-trace session.
///
/// Attaches to a child that called `PTRACE_TRACEME`, enables
/// `PTRACE_O_TRACEEXEC`, and exposes exec/exit events through `poll_event`.
#[must_use]
pub(super) struct SpawnTraceSessionImpl {
    pid: Pid,
    detach_stop_timeout: Duration,
    detached: bool,
}

impl SpawnTraceSessionImpl {
    /// Wait for the child's initial ptrace stop, then enable
    /// `PTRACE_O_TRACEEXEC` so future `exec` calls generate ptrace events.
    ///
    /// # Errors
    ///
    /// Returns an error if the initial stop times out or `ptrace setoptions`
    /// fails.
    pub(super) fn attach_traceme_child(pid: i32, config: SpawnTraceConfig) -> Result<Self> {
        let pid = Pid::from_raw(pid);
        tracing::debug!(
            target: "chronon::ptrace::startup",
            pid = pid.as_raw(),
            "linux startup waiting for initial ptrace stop"
        );
        if let Some(exit) = wait_for_startup_stop(
            pid,
            Instant::now() + config.initial_attach_timeout,
            startup_wait_flags(),
            is_startup_stop,
        )? {
            return Err(SpawnTraceError::process_gone(exit));
        }
        tracing::debug!(
            target: "chronon::ptrace::startup",
            pid = pid.as_raw(),
            "linux startup initial ptrace stop observed"
        );
        if let Err(err) = ptrace::setoptions(pid, ptrace::Options::PTRACE_O_TRACEEXEC) {
            let err = SpawnTraceError::operation("ptrace setoptions", err);
            return match detach_tracee(pid, config.detach_stop_timeout) {
                Ok(_) => Err(err),
                Err(cleanup) => Err(err.with_cleanup(cleanup)),
            };
        }
        tracing::debug!(
            target: "chronon::ptrace::startup",
            pid = pid.as_raw(),
            "linux startup enabled PTRACE_O_TRACEEXEC"
        );
        Ok(Self {
            pid,
            detach_stop_timeout: config.detach_stop_timeout,
            detached: false,
        })
    }

    /// Detach and return any terminal wait status consumed during cleanup.
    pub(super) fn detach_and_take_exit(&mut self) -> Result<Option<ProcessExit>> {
        if self.detached {
            return Ok(None);
        }
        let exit = detach_tracee(self.pid, self.detach_stop_timeout)?;
        self.detached = true;
        Ok(exit)
    }

    /// Get the raw PID of the traced child.
    pub(super) fn pid_raw(&self) -> i32 {
        self.pid.as_raw()
    }

    /// Non-blocking poll for the next ptrace event via `waitpid(WNOHANG)`.
    ///
    /// # Errors
    ///
    /// Returns an error if `waitpid` or `ptrace::cont` fails unexpectedly.
    pub(super) fn poll_event(&mut self) -> Result<SpawnTraceEvent> {
        match waitpid(self.pid, Some(WaitPidFlag::WNOHANG | WaitPidFlag::__WALL)) {
            Ok(WaitStatus::PtraceEvent(_, Signal::SIGTRAP, event))
                if event == libc::PTRACE_EVENT_EXEC =>
            {
                tracing::debug!(
                    target: "chronon::ptrace::startup",
                    pid = self.pid.as_raw(),
                    "linux startup observed ptrace exec event"
                );
                continue_traced(self.pid)?;
                Ok(SpawnTraceEvent::Exec)
            }
            Ok(status @ (WaitStatus::Exited(_, _) | WaitStatus::Signaled(_, _, _))) => {
                tracing::debug!(
                    target: "chronon::ptrace::startup",
                    pid = self.pid.as_raw(),
                    ?status,
                    "linux startup observed process exit"
                );
                terminal_process_exit(status).map(SpawnTraceEvent::ProcessGone)
            }
            Ok(WaitStatus::Stopped(_, signal)) => {
                // Suppress SIGSTOP/SIGTSTP during startup tracing to prevent
                // re-stop loops: forwarding these would immediately re-stop the
                // tracee, causing a busy loop until the probe deadline expires.
                // The target receives these signals normally after ptrace
                // detachment. See macos.rs for the matching macOS behavior.
                let forward = match signal {
                    Signal::SIGSTOP | Signal::SIGTSTP | Signal::SIGTRAP => None,
                    other => Some(other),
                };
                tracing::trace!(
                    target: "chronon::ptrace::startup",
                    pid = self.pid.as_raw(),
                    signal = ?signal,
                    forward_signal = ?forward,
                    "linux startup observed ptrace stop; resuming"
                );
                ptrace::cont(self.pid, forward).map_err(|err| {
                    SpawnTraceError::operation("ptrace continue with signal", err)
                })?;
                Ok(SpawnTraceEvent::Idle)
            }
            Ok(WaitStatus::PtraceEvent(_, _, _)) | Ok(WaitStatus::PtraceSyscall(_)) => {
                tracing::trace!(
                    target: "chronon::ptrace::startup",
                    pid = self.pid.as_raw(),
                    "linux startup observed non-exec ptrace event; resuming"
                );
                continue_traced(self.pid)?;
                Ok(SpawnTraceEvent::Idle)
            }
            Ok(WaitStatus::StillAlive) | Ok(WaitStatus::Continued(_)) => Ok(SpawnTraceEvent::Idle),
            Err(nix::errno::Errno::EINTR) => Ok(SpawnTraceEvent::Idle),
            Err(err) => Err(SpawnTraceError::operation(
                "waitpid during ptrace startup",
                err,
            )),
        }
    }

    /// Resume the stopped child with `ptrace::cont`.
    ///
    /// # Errors
    ///
    /// Returns an error if the ptrace continue call fails.
    pub(super) fn resume(&self) -> Result<()> {
        continue_traced(self.pid)
    }
}

impl Drop for SpawnTraceSessionImpl {
    fn drop(&mut self) {
        if !self.detached {
            if let Err(error) = detach_tracee(self.pid, self.detach_stop_timeout) {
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

/// Install a `pre_exec` hook that calls `PTRACE_TRACEME` so the child
/// stops on its first `exec`.
///
/// Linux traced-spawn semantics here follow `ptrace(2)`:
/// https://man7.org/linux/man-pages/man2/ptrace.2.html
pub(super) fn prepare_command_for_traced_startup(command: &mut Command) {
    // SAFETY: `pre_exec` must remain async-signal-safe. We call raw
    // `libc::ptrace` directly so no allocation-heavy wrapper runs in the child.
    unsafe {
        command.pre_exec(|| {
            if libc::ptrace(
                libc::PTRACE_TRACEME,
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

fn continue_traced(pid: Pid) -> Result<()> {
    ptrace::cont(pid, None).map_err(|err| SpawnTraceError::operation("ptrace continue", err))
}

fn detach_tracee(pid: Pid, detach_stop_timeout: Duration) -> Result<Option<ProcessExit>> {
    tracing::trace!(
        target: "chronon::ptrace::startup",
        pid = pid.as_raw(),
        "linux startup detaching ptrace guard"
    );
    match ptrace::detach(pid, Some(Signal::SIGCONT)) {
        Ok(()) => {
            tracing::trace!(
                target: "chronon::ptrace::startup",
                pid = pid.as_raw(),
                "linux startup detach succeeded"
            );
            return Ok(None);
        }
        Err(err @ nix::errno::Errno::ECHILD) => {
            tracing::trace!(
                target: "chronon::ptrace::startup",
                pid = pid.as_raw(),
                error = %err,
                "linux startup detach skipped due to benign error"
            );
            return Ok(None);
        }
        Err(nix::errno::Errno::ESRCH) => {
            // For ptrace operations on Linux, ESRCH is ambiguous: the tracee
            // may be gone, or it may still be alive but not currently in a
            // ptrace-stop. Force a stop and retry the detach so we do not
            // leave the startup tracing relationship active.
            tracing::trace!(
                target: "chronon::ptrace::startup",
                pid = pid.as_raw(),
                "linux startup initial detach returned ESRCH; retrying after forcing a stop"
            );
        }
        Err(err) => {
            tracing::trace!(
                target: "chronon::ptrace::startup",
                pid = pid.as_raw(),
                error = %err,
                "linux startup initial detach failed; retrying after stop"
            );
        }
    }
    let recovered_exit = match stop_tracee_for_cleanup(
        pid,
        Instant::now() + detach_stop_timeout,
        startup_wait_flags(),
        is_startup_stop,
    ) {
        Ok(exit) => exit,
        Err(err) => {
            // This is often benign: the process may have exited between the
            // initial detach attempt and the forced stop.
            tracing::trace!(
                target: "chronon::ptrace::startup",
                pid = pid.as_raw(),
                error = %err,
                "linux startup detach cleanup stop failed (may be benign if process exited)"
            );
            None
        }
    };
    if let Err(err) = ptrace::detach(pid, Some(Signal::SIGCONT)) {
        if !is_benign_detach_error(err) {
            return Err(SpawnTraceError::operation("ptrace detach", err));
        }
    }
    Ok(recovered_exit)
}

// Startup and cleanup waits use `__WALL` so traced tasks are reported
// consistently even when the tracee is not acting like a normal child; see
// `ptrace(2)` and `waitpid(2)`:
// https://man7.org/linux/man-pages/man2/ptrace.2.html
// https://man7.org/linux/man-pages/man2/waitpid.2.html
fn startup_wait_flags() -> WaitPidFlag {
    WaitPidFlag::WNOHANG | WaitPidFlag::__WALL
}

fn is_startup_stop(status: &WaitStatus) -> bool {
    matches!(
        status,
        WaitStatus::Stopped(_, _) | WaitStatus::PtraceEvent(_, _, _) | WaitStatus::PtraceSyscall(_)
    )
}
