//! Low-level process and thread state inspection.

use std::fmt;

#[cfg(target_os = "linux")]
use crate::NativeThreadId;
use crate::{Error, Result};
use nix::unistd::Pid;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "linux")]
use self::linux as platform;
#[cfg(target_os = "macos")]
use self::macos as platform;

/// Coarse thread execution state as reported by the OS scheduler.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CpuState {
    /// Thread is on a run queue or actively executing on a core.
    Running,
    /// Thread is sleeping, stopped, or otherwise not runnable.
    Idle,
    /// State could not be determined, for example an unreadable `/proc` entry.
    /// A core file lands here too, since its per-thread notes carry no scheduler
    /// state and its pid does not resolve under `/proc`.
    Unknown,
}

/// Current process liveness as observed by an authoritative platform watcher.
#[derive(Debug, PartialEq)]
pub enum ProcessExitState {
    /// The watcher has not observed process exit, or cannot currently tell.
    RunningOrUnknown,
    /// The watcher has authoritatively observed process exit.
    Exited,
}

/// Result of an immediate process-liveness query.
#[derive(Debug, PartialEq)]
pub enum ProcessLiveness {
    /// The process still exists at the time of the query.
    Alive,
    /// The platform reports that the process is gone.
    Gone,
}

/// Best-effort platform process-exit watcher.
///
/// This is backed by `pidfd` on Linux and `kqueue` `NOTE_EXIT` on macOS.
/// Construction or polling may fail; callers should fall back to
/// [`process_liveness`] when that happens. Once exit has been observed, the
/// watcher latches that state and future polls continue to return
/// [`ProcessExitState::Exited`].
pub struct ProcessExitWatcher {
    inner: platform::ProcessExitWatcher,
    exited: bool,
}

impl ProcessExitWatcher {
    /// Create a watcher for the given live process ID.
    ///
    /// # Errors
    ///
    /// Returns an error if the platform watcher cannot be created.
    pub fn try_new(pid: Pid) -> Result<Self> {
        platform::ProcessExitWatcher::try_new(pid.as_raw()).map(|inner| Self {
            inner,
            exited: false,
        })
    }

    /// Poll the watcher without blocking.
    ///
    /// # Errors
    ///
    /// Returns an error if the watcher backend fails and should be discarded.
    pub fn poll(&mut self) -> Result<ProcessExitState> {
        if self.exited {
            return Ok(ProcessExitState::Exited);
        }

        let state = self.inner.poll()?;
        if state == ProcessExitState::Exited {
            self.exited = true;
        }
        Ok(state)
    }
}

/// Snapshot of a process's on-disk executable and a best-effort marker used to
/// detect when a target process replaces its image.
pub struct ProcessImageIdentity {
    /// Filesystem path to the running executable (e.g. `/usr/bin/python3`).
    executable_path: String,
    /// Platform-specific value that can change when the process `exec`s, even
    /// if the new executable has the same path. Linux prefers the AT_RANDOM
    /// cookie and can fall back to the executable base address. macOS uses the
    /// executable base address.
    image_marker: Option<u64>,
}

impl ProcessImageIdentity {
    /// Create an identity from an executable path and an optional exec marker.
    fn new(executable_path: String, image_marker: Option<u64>) -> Self {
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

/// Two-tier exit confirmation: authoritative watcher first, then
/// [`process_liveness`] fallback.
///
/// Returns the human-readable source of the confirmation (e.g.
/// `"authoritative watcher"`), or `None` if the process still appears alive.
pub fn confirm_exit_immediate(
    watcher: &mut Option<ProcessExitWatcher>,
    pid: Pid,
) -> Result<Option<&'static str>> {
    if watcher.as_mut().map(ProcessExitWatcher::poll).transpose()? == Some(ProcessExitState::Exited)
    {
        Ok(Some("authoritative watcher"))
    } else if pid.as_raw() > 0 && process_liveness(pid)? == ProcessLiveness::Gone {
        Ok(Some("immediate process liveness fallback"))
    } else {
        Ok(None)
    }
}

/// Check whether the given process is still alive (not a zombie or exited).
pub fn process_liveness(pid: Pid) -> Result<ProcessLiveness> {
    platform::process_liveness(pid.as_raw())
}

/// Read the current executable path and exec marker for a process.
///
/// Returns `None` if the process does not exist.
pub fn process_image_identity(pid: Pid) -> Result<Option<ProcessImageIdentity>> {
    process_image_identity_with_options(pid, crate::ProcessAttachOptions::default())
}

/// Read the current executable path and exec marker with the selected attach options.
pub fn process_image_identity_with_options(
    pid: Pid,
    options: crate::ProcessAttachOptions,
) -> Result<Option<ProcessImageIdentity>> {
    platform::process_image_identity(pid.as_raw(), options)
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
#[cfg(target_os = "linux")]
#[must_use]
pub fn thread_cpu_state(pid: Pid, tid: NativeThreadId) -> CpuState {
    cpu_state_from_linux_state(linux_thread_state(pid, tid))
}

/// Scheduler state and kernel-worker classification from one procfs read.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug)]
pub struct LinuxThreadState {
    /// Scheduler state at the time of the read.
    pub cpu_state: CpuState,
    /// A kernel or io_uring worker with no user call stack.
    pub kernel_worker: bool,
}

/// Read thread state and flags; return `None` if procfs cannot be read or parsed.
#[cfg(target_os = "linux")]
#[must_use]
pub fn thread_execution_state(pid: Pid, tid: NativeThreadId) -> Option<LinuxThreadState> {
    platform::thread_execution_state(pid.as_raw(), tid)
}

/// Return true if procfs reports `D` (uninterruptible sleep) for this thread.
/// Return false for other states or a read error. Does not stop the thread.
#[cfg(target_os = "linux")]
#[must_use]
pub fn thread_is_uninterruptible(pid: Pid, tid: NativeThreadId) -> bool {
    is_uninterruptible_linux_state(linux_thread_state(pid, tid))
}

#[cfg(target_os = "linux")]
pub(crate) fn is_uninterruptible_linux_state(state: Option<u8>) -> bool {
    matches!(state, Some(b'D'))
}

#[cfg(target_os = "linux")]
pub(crate) fn linux_thread_state(pid: Pid, tid: NativeThreadId) -> Option<u8> {
    platform::thread_state(pid.as_raw(), tid)
}

#[cfg(target_os = "linux")]
pub(crate) fn cpu_state_from_linux_state(state: Option<u8>) -> CpuState {
    match state {
        Some(b'R') => CpuState::Running,
        Some(b'S' | b'D' | b'P' | b'T' | b't' | b'Z' | b'I' | b'X') => CpuState::Idle,
        _ => CpuState::Unknown,
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn process_word_size(pid: Pid) -> Option<usize> {
    platform::current_process_auxv_word_size(pid.as_raw())
}

/// Query the OS scheduler state of a single thread using its libproc handle.
#[cfg(target_os = "macos")]
#[must_use]
pub fn thread_cpu_state(pid: Pid, handle: crate::LibprocThreadHandle) -> CpuState {
    platform::thread_cpu_state(pid.as_raw(), handle)
}

/// Send `SIGINT` to a process.
///
/// # Errors
///
/// Returns [`Error::ProcessNotFound`] if the process does not exist, or
/// [`Error::PermissionDenied`] if the caller lacks permission.
pub fn interrupt_process(pid: Pid) -> Result<()> {
    send_signal(pid, libc::SIGINT)
}

/// Send `SIGKILL` to a process.
///
/// # Errors
///
/// Returns [`Error::ProcessNotFound`] if the process does not exist, or
/// [`Error::PermissionDenied`] if the caller lacks permission.
pub fn kill_process(pid: Pid) -> Result<()> {
    send_signal(pid, libc::SIGKILL)
}

fn send_signal(pid: Pid, signal: libc::c_int) -> Result<()> {
    // SAFETY: `kill` is the OS API for signaling another process. The caller
    // supplies the PID and signal number; this function only forwards them.
    let rc = unsafe { libc::kill(pid.as_raw(), signal) };
    if rc == 0 {
        return Ok(());
    }

    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::ESRCH) => Err(Error::ProcessNotFound { pid: pid.as_raw() }),
        Some(libc::EPERM) => Err(Error::permission_denied(format!("pid {pid}"))),
        _ => Err(Error::Io(err).with_context(format!("kill(pid={pid}, signal={signal}) failed"))),
    }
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

    #[cfg(target_os = "linux")]
    #[test]
    fn maps_linux_thread_states_to_cpu_states() {
        // GIVEN
        let idle_states = *b"SDPTtZIX";

        // WHEN
        let running = cpu_state_from_linux_state(Some(b'R'));
        let idle = idle_states.map(|state| cpu_state_from_linux_state(Some(state)));
        let unknown = [
            cpu_state_from_linux_state(Some(b'?')),
            cpu_state_from_linux_state(None),
        ];

        // THEN
        assert_eq!(running, CpuState::Running);
        assert!(idle.into_iter().all(|state| state == CpuState::Idle));
        assert!(unknown.into_iter().all(|state| state == CpuState::Unknown));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn recognizes_only_d_as_uninterruptible() {
        // GIVEN
        let other_states = [Some(b'P'), Some(b'R'), Some(b'S'), None];

        // WHEN
        let d_state = is_uninterruptible_linux_state(Some(b'D'));
        let other_results = other_states.map(is_uninterruptible_linux_state);

        // THEN
        assert!(d_state);
        assert!(other_results.into_iter().all(|result| !result));
    }
}
