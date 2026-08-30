//! Low-level traced-spawn support for startup profiling.
//!
//! This module owns the platform-specific mechanics needed to:
//! - mark a freshly spawned child as traced before `exec`
//! - wait for the initial trace stop
//! - observe later `exec` or exit events during startup probing
//! - detach cleanly on drop, forcing a stop first when needed

use std::process::Command;
use std::time::{Duration, Instant};

use crate::ProcessExit;
use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};
use nix::unistd::Pid;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "linux")]
use self::linux as platform;
#[cfg(target_os = "macos")]
use self::macos as platform;

type Result<T> = std::result::Result<T, SpawnTraceError>;

/// A traced-spawn wait target that can time out.
#[derive(Debug, PartialEq)]
pub enum SpawnTraceWait {
    /// Waiting for the child's first traced stop after `TRACEME`.
    InitialTraceStop,
    /// Waiting for the traced child to stop before detaching.
    DetachStop,
}

impl SpawnTraceWait {
    #[must_use]
    pub const fn description(&self) -> &'static str {
        match self {
            Self::InitialTraceStop => "initial trace stop",
            Self::DetachStop => "detach stop",
        }
    }
}

/// Timeouts that govern a spawn-trace session.
pub struct SpawnTraceConfig {
    /// How long to wait for the child's initial ptrace/trace stop after spawn.
    pub initial_attach_timeout: Duration,
    /// How long to wait for a ptrace-stop when forcing one during detach cleanup.
    pub detach_stop_timeout: Duration,
}

/// Error from a spawn-tracing operation.
#[derive(Debug, thiserror::Error)]
pub enum SpawnTraceError {
    /// A specific tracing step failed (e.g. ptrace call, waitpid).
    #[error("{step} failed: {source}")]
    Operation {
        step: &'static str,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    /// A deadline expired while waiting for a trace event.
    #[error("timed out waiting for {}", wait.description())]
    TimedOut { wait: SpawnTraceWait },
    /// The traced child exited before startup tracing finished.
    #[error("process {0} during startup tracing")]
    ProcessGone(ProcessExit),
    #[error("{operation}; detach cleanup also failed: {cleanup}")]
    Cleanup {
        #[source]
        operation: Box<SpawnTraceError>,
        cleanup: Box<SpawnTraceError>,
    },
    #[error("expected a terminal wait status, received {status:?}")]
    UnexpectedWaitStatus { status: WaitStatus },
}

fn terminal_process_exit(status: WaitStatus) -> Result<ProcessExit> {
    ProcessExit::from_wait_status_with_pid(status)
        .map(|(_, exit)| exit)
        .ok_or(SpawnTraceError::UnexpectedWaitStatus { status })
}

impl SpawnTraceError {
    /// Create an [`Operation`](Self::Operation) error from a step name and source.
    fn operation(
        step: &'static str,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self::Operation {
            step,
            source: Box::new(source),
        }
    }

    /// Create a [`TimedOut`](Self::TimedOut) error.
    fn timed_out(wait: SpawnTraceWait) -> Self {
        Self::TimedOut { wait }
    }

    /// Create a [`ProcessGone`](Self::ProcessGone) error.
    fn process_gone(exit: ProcessExit) -> Self {
        Self::ProcessGone(exit)
    }

    fn with_cleanup(self, cleanup: SpawnTraceError) -> Self {
        Self::Cleanup {
            operation: Box::new(self),
            cleanup: Box::new(cleanup),
        }
    }
}

/// An event observed while tracing a spawned child during startup.
pub enum SpawnTraceEvent {
    /// The child called `exec`, replacing its process image.
    Exec,
    /// The child exited or was killed before startup probing completed.
    ProcessGone(ProcessExit),
    /// No interesting event occurred since the last poll.
    Idle,
}

/// Check whether a detach errno is benign (process already gone).
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn is_benign_detach_error(err: nix::errno::Errno) -> bool {
    matches!(err, nix::errno::Errno::ESRCH | nix::errno::Errno::ECHILD)
}

fn wait_for_startup_stop(
    pid: Pid,
    deadline: Instant,
    wait_flags: WaitPidFlag,
    is_startup_stop: fn(&WaitStatus) -> bool,
    wait: SpawnTraceWait,
) -> Result<Option<ProcessExit>> {
    loop {
        match waitpid(pid, Some(wait_flags)) {
            Ok(status) if is_startup_stop(&status) => {
                tracing::trace!(
                    target: "chronon::ptrace::startup",
                    pid = pid.as_raw(),
                    wait = wait.description(),
                    "startup trace stop reached"
                );
                return Ok(None);
            }
            Ok(WaitStatus::StillAlive | WaitStatus::Continued(_))
            | Err(nix::errno::Errno::EINTR) => {}
            Ok(status @ (WaitStatus::Exited(_, _) | WaitStatus::Signaled(_, _, _))) => {
                tracing::debug!(
                    target: "chronon::ptrace::startup",
                    pid = pid.as_raw(),
                    ?status,
                    wait = wait.description(),
                    "startup tracee exited while waiting for trace stop"
                );
                return terminal_process_exit(status).map(Some);
            }
            Ok(status) => {
                tracing::trace!(
                    target: "chronon::ptrace::startup",
                    pid = pid.as_raw(),
                    ?status,
                    "startup observed an unrelated wait status"
                );
            }
            Err(nix::errno::Errno::ECHILD) => {
                return Ok(Some(ProcessExit::Disappeared));
            }
            Err(err) => {
                return Err(SpawnTraceError::operation(
                    "waitpid during startup tracing",
                    err,
                ));
            }
        }

        if Instant::now() >= deadline {
            tracing::debug!(
                target: "chronon::ptrace::startup",
                pid = pid.as_raw(),
                wait = wait.description(),
                "startup timed out waiting for trace stop"
            );
            return Err(SpawnTraceError::timed_out(wait));
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn signal_process(
    pid: Pid,
    signal: libc::c_int,
    step: &'static str,
) -> Result<Option<ProcessExit>> {
    // SAFETY: `pid` identifies the child managed by this trace session, and
    // `signal` is one of the platform signal constants.
    let ret = unsafe { libc::kill(pid.as_raw(), signal) };
    if ret == 0 {
        return Ok(None);
    }

    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ESRCH) {
        return Ok(Some(ProcessExit::Disappeared));
    }
    Err(SpawnTraceError::operation(step, err))
}

#[cfg(target_os = "linux")]
fn stop_tracee_for_detach(
    pid: Pid,
    deadline: Instant,
    wait_flags: WaitPidFlag,
    is_startup_stop: fn(&WaitStatus) -> bool,
) -> Result<Option<ProcessExit>> {
    match waitpid(pid, Some(wait_flags)) {
        Ok(status) if is_startup_stop(&status) => {
            tracing::trace!(
                target: "chronon::ptrace::startup",
                pid = pid.as_raw(),
                "startup tracee already stopped for detach"
            );
            return Ok(None);
        }
        Ok(status @ (WaitStatus::Exited(_, _) | WaitStatus::Signaled(_, _, _))) => {
            return terminal_process_exit(status).map(Some);
        }
        Err(nix::errno::Errno::ECHILD) => return Ok(Some(ProcessExit::Disappeared)),
        Ok(_) | Err(nix::errno::Errno::EINTR) => {}
        Err(err) => {
            return Err(SpawnTraceError::operation(
                "waitpid during startup tracing",
                err,
            ));
        }
    }

    tracing::trace!(
        target: "chronon::ptrace::startup",
        pid = pid.as_raw(),
        "startup forcing tracee stop before detach"
    );
    if let Some(exit) = signal_process(pid, libc::SIGSTOP, "kill(SIGSTOP) before trace detach")? {
        return Ok(Some(exit));
    }

    wait_for_startup_stop(
        pid,
        deadline,
        wait_flags,
        is_startup_stop,
        SpawnTraceWait::DetachStop,
    )
}

/// A platform-independent trace session attached to a spawned child.
///
/// The session observes `exec` and exit events during startup probing and
/// detaches cleanly when dropped.
#[must_use]
pub struct SpawnTraceSession {
    inner: platform::SpawnTraceSessionImpl,
}

impl SpawnTraceSession {
    /// Attach to a child that was spawned with `PTRACE_TRACEME` (or the macOS
    /// equivalent), wait for its initial trace stop, and configure exec tracing.
    ///
    /// # Errors
    ///
    /// Returns an error if the initial stop is not observed within
    /// `config.initial_attach_timeout` or if platform tracing setup fails.
    pub fn attach_traceme_child(pid: i32, config: SpawnTraceConfig) -> Result<Self> {
        platform::SpawnTraceSessionImpl::attach_traceme_child(pid, config)
            .map(|inner| Self { inner })
    }

    /// Get the PID of the traced child.
    #[must_use]
    pub fn pid(&self) -> i32 {
        self.inner.pid.as_raw()
    }

    /// Non-blocking poll for the next trace event (exec, exit, or idle).
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying waitpid or kqueue call fails.
    pub fn poll_event(&mut self) -> Result<SpawnTraceEvent> {
        self.inner.poll_event()
    }

    /// Release the initial startup stop so the child continues executing.
    ///
    /// Linux continues the ptrace session. macOS detaches after registering
    /// its kqueue watcher so forked descendants cannot inherit ptrace state.
    ///
    /// # Errors
    ///
    /// Returns an error if the platform resume or detach operation fails.
    pub fn release_initial_stop(&mut self) -> Result<()> {
        self.inner.release_initial_stop()
    }

    /// Detach and return any terminal wait status consumed during cleanup.
    pub fn detach_and_take_exit(mut self) -> Result<Option<ProcessExit>> {
        self.inner.detach_and_take_exit()
    }
}

/// Install a `pre_exec` hook on `command` that calls `PTRACE_TRACEME` so the
/// child stops on its first `exec`, allowing the parent to attach and observe
/// startup events.
pub fn prepare_command_for_traced_startup(command: &mut Command) {
    platform::prepare_command_for_traced_startup(command);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;
    use std::time::{Duration, Instant};

    fn trace_config() -> SpawnTraceConfig {
        SpawnTraceConfig {
            initial_attach_timeout: Duration::from_secs(2),
            detach_stop_timeout: Duration::from_millis(250),
        }
    }

    struct ChildGuard(std::process::Child);

    impl ChildGuard {
        fn pid(&self) -> i32 {
            self.0.id() as i32
        }
    }

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn observes_root_exec_after_initial_trace_release() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exec /bin/sleep 5"]);
        prepare_command_for_traced_startup(&mut command);
        let child = ChildGuard(command.spawn().expect("spawn traced exec chain"));
        let mut session = SpawnTraceSession::attach_traceme_child(child.pid(), trace_config())
            .expect("attach traced exec chain");
        session
            .release_initial_stop()
            .expect("release initial trace stop");

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            match session.poll_event().expect("poll traced exec chain") {
                SpawnTraceEvent::Exec => {
                    session
                        .detach_and_take_exit()
                        .expect("detach traced exec chain");
                    return;
                }
                SpawnTraceEvent::ProcessGone(exit) => {
                    panic!("root exited before the second exec was reported: {exit:?}")
                }
                SpawnTraceEvent::Idle => thread::sleep(Duration::from_millis(1)),
            }
        }

        panic!("root exec was not reported within 2 seconds");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_releases_trace_before_wrapper_forks() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "/bin/sleep 0.05 & wait"]);
        prepare_command_for_traced_startup(&mut command);
        let child = ChildGuard(command.spawn().expect("spawn traced forking wrapper"));
        let mut session = SpawnTraceSession::attach_traceme_child(child.pid(), trace_config())
            .expect("attach traced forking wrapper");
        session
            .release_initial_stop()
            .expect("release initial trace stop");

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut wrapper_exited = false;
        while Instant::now() < deadline {
            match session.poll_event().expect("poll forking wrapper") {
                SpawnTraceEvent::ProcessGone(_) => {
                    wrapper_exited = true;
                    break;
                }
                SpawnTraceEvent::Exec | SpawnTraceEvent::Idle => {
                    thread::sleep(Duration::from_millis(1));
                }
            }
        }

        session
            .detach_and_take_exit()
            .expect("release forking wrapper session");
        assert!(
            wrapper_exited,
            "wrapper waited forever because its child inherited tracing state"
        );
    }
}
