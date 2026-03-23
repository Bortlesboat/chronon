//! Low-level process and thread state inspection.

use std::fmt;

use crate::{Error, NativeThreadId, Result};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "linux")]
use self::linux as platform;
#[cfg(target_os = "macos")]
use self::macos as platform;

/// Coarse thread execution state as reported by the OS scheduler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuState {
    /// Thread is on a run queue or actively executing on a core.
    Running,
    /// Thread is sleeping, stopped, or otherwise not runnable.
    Idle,
    /// State could not be determined (e.g. `/proc` unreadable).
    Unknown,
}

/// Snapshot of a process's on-disk executable and a marker that changes across
/// `exec` calls, used to detect when a target process replaces its image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessImageIdentity {
    /// Filesystem path to the running executable (e.g. `/usr/bin/python3`).
    executable_path: String,
    /// Platform-specific value that changes when the process `exec`s, even if
    /// the new executable has the same path (e.g. AT_RANDOM cookie on Linux,
    /// executable base address on macOS).
    image_marker: Option<u64>,
}

impl ProcessImageIdentity {
    /// Create an identity from an executable path and an optional exec marker.
    pub(crate) fn new(executable_path: String, image_marker: Option<u64>) -> Self {
        Self {
            executable_path,
            image_marker,
        }
    }

    /// Get the filesystem path of the executable.
    #[must_use]
    pub fn executable_path(&self) -> &str {
        &self.executable_path
    }

    /// Get the platform-specific exec marker, if available.
    #[must_use]
    pub fn image_marker(&self) -> Option<u64> {
        self.image_marker
    }
}

impl fmt::Display for ProcessImageIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.image_marker {
            Some(marker) => write!(f, "{} @ 0x{marker:x}", self.executable_path),
            None => f.write_str(&self.executable_path),
        }
    }
}

/// Check whether the given process is still alive (not a zombie or exited).
#[must_use]
pub fn process_exists(pid: i32) -> bool {
    platform::process_exists(pid)
}

/// Read the current executable path and exec marker for a process.
///
/// Returns `None` if the process does not exist or its image cannot be read.
#[must_use]
pub fn process_image_identity(pid: i32) -> Option<ProcessImageIdentity> {
    platform::process_image_identity(pid)
}

/// Return `true` if the two identities indicate an `exec` transition.
///
/// Compares executable paths and, when both markers are present, checks
/// whether the marker value changed. When one marker is `Some` and the
/// other is `None` (e.g. a transient procfs read failure), this returns
/// `false` rather than reporting a change. This is the defensively correct
/// choice for a profiler: a false exec detection terminates the session,
/// so we only fire when we have positive evidence that the image changed.
#[must_use]
pub fn process_image_changed(
    initial: &ProcessImageIdentity,
    current: &ProcessImageIdentity,
) -> bool {
    initial.executable_path != current.executable_path
        || matches!(
            (initial.image_marker, current.image_marker),
            (Some(initial_marker), Some(current_marker)) if initial_marker != current_marker
        )
}

/// Query the OS scheduler state of a single thread.
#[must_use]
pub fn thread_cpu_state(pid: i32, tid: NativeThreadId) -> CpuState {
    platform::thread_cpu_state(pid, tid)
}

/// Send `SIGINT` to a process.
///
/// # Errors
///
/// Returns [`Error::ProcessNotFound`] if the process does not exist, or
/// [`Error::PermissionDenied`] if the caller lacks permission.
pub fn interrupt_process(pid: i32) -> Result<()> {
    send_signal(pid, libc::SIGINT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_image_changed_detects_transitions() {
        let id =
            |path: &str, marker: Option<u64>| ProcessImageIdentity::new(path.to_owned(), marker);

        assert!(!process_image_changed(
            &id("/usr/bin/python3", Some(1)),
            &id("/usr/bin/python3", Some(1))
        ));
        assert!(process_image_changed(
            &id("/usr/bin/python3", Some(1)),
            &id("/usr/bin/python3", Some(2))
        ));
        assert!(process_image_changed(
            &id("/usr/bin/python3", Some(1)),
            &id("/usr/bin/bash", Some(1))
        ));
        assert!(!process_image_changed(
            &id("/usr/bin/python3", None),
            &id("/usr/bin/python3", None)
        ));
        assert!(!process_image_changed(
            &id("/usr/bin/python3", Some(1)),
            &id("/usr/bin/python3", None)
        ));
        assert!(!process_image_changed(
            &id("/usr/bin/python3", None),
            &id("/usr/bin/python3", Some(1))
        ));
    }
}

fn send_signal(pid: i32, signal: libc::c_int) -> Result<()> {
    // SAFETY: `kill` is the OS API for signaling another process. The caller
    // supplies the PID and signal number; this function only forwards them.
    let rc = unsafe { libc::kill(pid, signal) };
    if rc == 0 {
        return Ok(());
    }

    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::ESRCH) => Err(Error::ProcessNotFound(format!("pid {pid}"))),
        Some(libc::EPERM) => Err(Error::PermissionDenied(format!("pid {pid}"))),
        _ => Err(Error::OsError(format!(
            "kill(pid={pid}, signal={signal}) failed: {err}"
        ))),
    }
}
