//! Linux spawn-tracing via `ptrace(PTRACE_O_TRACEEXEC)`.
//!
//! Uses ptrace to observe exec events in a spawned child during startup.
//! The session detaches cleanly on drop, forcing a stop first when needed.

use super::{
    is_benign_detach_error, ProcessExit, Result, SpawnTraceConfig, SpawnTraceError,
    SpawnTraceEvent, SpawnTraceWait,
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
pub(super) struct SpawnTraceSessionImpl {
    pid: Pid,
    detach_stop_timeout: Duration,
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
        wait_for_startup_stop(pid, Instant::now() + config.initial_attach_timeout)?;
        tracing::debug!(
            target: "chronon::ptrace::startup",
            pid = pid.as_raw(),
            "linux startup initial ptrace stop observed"
        );
        let session = Self {
            pid,
            detach_stop_timeout: config.detach_stop_timeout,
        };
        if let Err(err) = ptrace::setoptions(pid, ptrace::Options::PTRACE_O_TRACEEXEC) {
            let err = SpawnTraceError::operation("ptrace setoptions", err);
            detach_tracee_best_effort(pid, config.detach_stop_timeout);
            return Err(err);
        }
        tracing::debug!(
            target: "chronon::ptrace::startup",
            pid = pid.as_raw(),
            "linux startup enabled PTRACE_O_TRACEEXEC"
        );
        Ok(session)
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
            Ok(WaitStatus::Exited(_, code)) => {
                tracing::debug!(
                    target: "chronon::ptrace::startup",
                    pid = self.pid.as_raw(),
                    code,
                    "linux startup observed process exit"
                );
                Ok(SpawnTraceEvent::ProcessGone(ProcessExit::Exited(code)))
            }
            Ok(WaitStatus::Signaled(_, sig, _)) => {
                tracing::debug!(
                    target: "chronon::ptrace::startup",
                    pid = self.pid.as_raw(),
                    signal = ?sig,
                    "linux startup observed signal exit"
                );
                Ok(SpawnTraceEvent::ProcessGone(ProcessExit::Signaled(
                    sig as i32,
                )))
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
        detach_tracee_best_effort(self.pid, self.detach_stop_timeout);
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

fn detach_tracee_best_effort(pid: Pid, detach_stop_timeout: Duration) {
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
            return;
        }
        Err(err @ nix::errno::Errno::ECHILD) => {
            tracing::trace!(
                target: "chronon::ptrace::startup",
                pid = pid.as_raw(),
                error = %err,
                "linux startup detach skipped due to benign error"
            );
            return;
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
    if let Err(err) = stop_tracee_for_cleanup(pid, Instant::now() + detach_stop_timeout) {
        // This is often benign: the process may have exited between the
        // initial detach attempt and the forced stop.
        tracing::trace!(
            target: "chronon::ptrace::startup",
            pid = pid.as_raw(),
            error = %err,
            "linux startup detach cleanup stop failed (may be benign if process exited)"
        );
    }
    if let Err(err) = ptrace::detach(pid, Some(Signal::SIGCONT)) {
        if !is_benign_detach_error(err) {
            // Log at trace level since the preceding stop already failed,
            // making this second detach failure expected and noisy at warn.
            tracing::trace!(
                target: "chronon::ptrace::startup",
                "startup detach fallback failed for pid {}: {}",
                pid,
                err
            );
        }
    }
}

fn wait_for_startup_stop(pid: Pid, deadline: Instant) -> Result<()> {
    // Ptrace waits use `__WALL` so traced tasks are reported consistently even
    // when the tracee is not acting like a normal child; see `ptrace(2)` and
    // `waitpid(2)`:
    // https://man7.org/linux/man-pages/man2/ptrace.2.html
    // https://man7.org/linux/man-pages/man2/waitpid.2.html
    loop {
        match waitpid(pid, Some(WaitPidFlag::WNOHANG | WaitPidFlag::__WALL)) {
            Ok(WaitStatus::Stopped(_, _))
            | Ok(WaitStatus::PtraceEvent(_, _, _))
            | Ok(WaitStatus::PtraceSyscall(_)) => {
                tracing::trace!(
                    target: "chronon::ptrace::startup",
                    pid = pid.as_raw(),
                    "linux startup stop reached"
                );
                return Ok(());
            }
            Ok(WaitStatus::StillAlive) | Ok(WaitStatus::Continued(_)) => {}
            Ok(WaitStatus::Exited(_, _)) | Ok(WaitStatus::Signaled(_, _, _)) => {
                tracing::debug!(
                    target: "chronon::ptrace::startup",
                    pid = pid.as_raw(),
                    "linux startup tracee exited before initial stop"
                );
                return Err(SpawnTraceError::operation(
                    "wait for initial ptrace stop",
                    "tracee exited before ptrace startup stop",
                ));
            }
            Err(nix::errno::Errno::EINTR) => {}
            Err(nix::errno::Errno::ECHILD) => {
                tracing::debug!(
                    target: "chronon::ptrace::startup",
                    pid = pid.as_raw(),
                    "linux startup tracee disappeared before initial stop"
                );
                return Err(SpawnTraceError::operation(
                    "wait for initial ptrace stop",
                    "tracee disappeared while waiting for ptrace stop",
                ));
            }
            Err(err) => {
                return Err(SpawnTraceError::operation(
                    "waitpid during ptrace startup",
                    err,
                ))
            }
        }
        if Instant::now() >= deadline {
            tracing::debug!(
                target: "chronon::ptrace::startup",
                pid = pid.as_raw(),
                "linux startup timed out waiting for initial ptrace stop"
            );
            return Err(SpawnTraceError::timed_out(SpawnTraceWait::InitialTraceStop));
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn stop_tracee_for_cleanup(pid: Pid, deadline: Instant) -> Result<()> {
    // Cleanup uses the same ptrace-specific wait rules as startup polling; see
    // `ptrace(2)` and `waitpid(2)` for `PTRACE_TRACEME`/`__WALL` behavior.
    match waitpid(pid, Some(WaitPidFlag::WNOHANG | WaitPidFlag::__WALL)) {
        Ok(WaitStatus::Stopped(_, _))
        | Ok(WaitStatus::PtraceEvent(_, _, _))
        | Ok(WaitStatus::PtraceSyscall(_)) => {
            tracing::trace!(
                target: "chronon::ptrace::startup",
                pid = pid.as_raw(),
                "linux startup cleanup found tracee already stopped"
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
                "waitpid during ptrace startup",
                err,
            ))
        }
    }

    // SAFETY: `pid` is the traced child managed by this session. We only send
    // SIGSTOP to force a ptrace-stop before detach cleanup.
    tracing::trace!(
        target: "chronon::ptrace::startup",
        pid = pid.as_raw(),
        "linux startup forcing tracee stop for cleanup"
    );
    let ret = unsafe { libc::kill(pid.as_raw(), libc::SIGSTOP) };
    if ret != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            return Ok(());
        }
        return Err(SpawnTraceError::operation(
            "kill(SIGSTOP) before cleanup",
            err,
        ));
    }

    wait_for_startup_stop(pid, deadline)
}
