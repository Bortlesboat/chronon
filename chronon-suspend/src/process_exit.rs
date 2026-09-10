//! Process termination status observed by tracing or child-wait paths.

use std::fmt;
use std::process::ExitStatus;

/// How a process terminated when a concrete status is available.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ProcessExit {
    /// The process exited normally with a numeric status code.
    Exited(i32),
    /// The process was terminated by a signal (raw signal number).
    Signaled(i32),
    /// The process disappeared before we could recover a concrete exit status.
    Disappeared,
}

impl ProcessExit {
    /// Convert a standard-library exit status without losing Unix signals.
    #[must_use]
    pub fn from_exit_status(status: ExitStatus) -> Self {
        if let Some(code) = status.code() {
            return Self::Exited(code);
        }

        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            use std::os::unix::process::ExitStatusExt;
            if let Some(signal) = status.signal() {
                return Self::Signaled(signal);
            }
        }

        Self::Disappeared
    }

    #[cfg(target_os = "linux")]
    #[must_use]
    pub(crate) fn from_wait_status_with_pid(
        status: nix::sys::wait::WaitStatus,
    ) -> Option<(i32, Self)> {
        match status {
            nix::sys::wait::WaitStatus::Exited(pid, code) => {
                Some((pid.as_raw(), Self::Exited(code)))
            }
            nix::sys::wait::WaitStatus::Signaled(pid, signal, _) => {
                Some((pid.as_raw(), Self::Signaled(signal as i32)))
            }
            _ => None,
        }
    }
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
            Self::Disappeared => write!(f, "disappeared before exit status was available"),
        }
    }
}
