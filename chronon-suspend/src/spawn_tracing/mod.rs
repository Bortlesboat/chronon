//! Low-level traced-spawn support for startup profiling.
//!
//! This module owns the platform-specific mechanics needed to:
//! - mark a freshly spawned child as traced before `exec`
//! - wait for the initial trace stop
//! - observe later `exec` or exit events during startup probing
//! - detach cleanly on drop, forcing a stop first when needed

use std::fmt;
use std::process::Command;
use std::time::Duration;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "linux")]
use self::linux as platform;
#[cfg(target_os = "macos")]
use self::macos as platform;

/// Convenience alias for spawn-tracing operations.
pub type Result<T> = std::result::Result<T, SpawnTraceError>;

/// A traced-spawn wait target that can time out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpawnTraceWait {
    /// Waiting for the child's first traced stop after `TRACEME`.
    InitialTraceStop,
}

impl SpawnTraceWait {
    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::InitialTraceStop => "initial trace stop",
        }
    }
}

/// Timeouts that govern a spawn-trace session.
#[derive(Clone, Copy, Debug)]
pub struct SpawnTraceConfig {
    /// How long to wait for the child's initial ptrace/trace stop after spawn.
    pub initial_attach_timeout: Duration,
    /// How long to wait for a ptrace-stop when forcing one during detach cleanup.
    pub detach_stop_timeout: Duration,
}

/// Error from a spawn-tracing operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpawnTraceError {
    /// A specific tracing step failed (e.g. ptrace call, waitpid).
    Operation { step: &'static str, detail: String },
    /// A deadline expired while waiting for a trace event.
    TimedOut { wait: SpawnTraceWait },
}

impl SpawnTraceError {
    /// Create an [`Operation`](Self::Operation) error from a step name and detail message.
    pub fn operation(step: &'static str, detail: impl fmt::Display) -> Self {
        Self::Operation {
            step,
            detail: detail.to_string(),
        }
    }

    /// Create a [`TimedOut`](Self::TimedOut) error.
    pub fn timed_out(wait: SpawnTraceWait) -> Self {
        Self::TimedOut { wait }
    }
}

impl fmt::Display for SpawnTraceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Operation { step, detail } => write!(f, "{step} failed: {detail}"),
            Self::TimedOut { wait } => {
                write!(f, "timed out waiting for {}", wait.description())
            }
        }
    }
}

impl std::error::Error for SpawnTraceError {}

/// An event observed while tracing a spawned child during startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpawnTraceEvent {
    /// The child called `exec`, replacing its process image.
    Exec,
    /// The child exited or was killed before startup probing completed.
    ProcessGone(ProcessExit),
    /// No interesting event occurred since the last poll.
    Idle,
}

/// How a traced child terminated during startup probing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessExit {
    /// The process exited normally with a numeric status code.
    Exited(i32),
    /// The process was terminated by a signal (raw signal number).
    Signaled(i32),
    /// The process disappeared before we could recover a concrete exit status.
    Disappeared,
}

impl fmt::Display for ProcessExit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exited(code) => write!(f, "exited with code {code}"),
            Self::Signaled(signum) => {
                let name = nix::sys::signal::Signal::try_from(*signum)
                    .map(|sig| format!("{sig:?}"))
                    .unwrap_or_else(|_| format!("signal {signum}"));
                write!(f, "was terminated by {name}")
            }
            Self::Disappeared => write!(f, "disappeared while startup tracing was active"),
        }
    }
}

/// Check whether a detach errno is benign (process already gone).
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn is_benign_detach_error(err: nix::errno::Errno) -> bool {
    matches!(err, nix::errno::Errno::ESRCH | nix::errno::Errno::ECHILD)
}

/// A platform-independent trace session attached to a spawned child.
///
/// The session observes `exec` and exit events during startup probing and
/// detaches cleanly when dropped.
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
        self.inner.pid_raw()
    }

    /// Non-blocking poll for the next trace event (exec, exit, or idle).
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying waitpid or kqueue call fails.
    pub fn poll_event(&mut self) -> Result<SpawnTraceEvent> {
        self.inner.poll_event()
    }

    /// Resume the stopped child so it continues executing.
    ///
    /// # Errors
    ///
    /// Returns an error if the ptrace continue call fails.
    pub fn resume(&self) -> Result<()> {
        self.inner.resume()
    }
}

/// Install a `pre_exec` hook on `command` that calls `PTRACE_TRACEME` so the
/// child stops on its first `exec`, allowing the parent to attach and observe
/// startup events.
pub fn prepare_command_for_traced_startup(command: &mut Command) {
    platform::prepare_command_for_traced_startup(command);
}
