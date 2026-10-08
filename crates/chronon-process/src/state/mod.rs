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

#[cfg(target_os = "linux")]
mod thread_names;
#[cfg(target_os = "linux")]
pub use thread_names::{thread_name, ThreadNameCache};

pub use chronon_model::CpuState;

/// Check for child exit without releasing its PID or collecting its status.
/// Returns `ECHILD` if the child has already been reaped.
pub fn child_has_exited_without_reaping(child: &std::process::Child) -> std::io::Result<bool> {
    loop {
        // SAFETY: siginfo_t is plain C data with a valid all-zero representation.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: info is a valid writable buffer. WNOWAIT leaves the child
        // unreaped so its PID stays reserved until the caller collects it.
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                child.id(),
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if result == 0 {
            #[cfg(target_os = "linux")]
            // SAFETY: a successful waitid initializes the SIGCHLD fields.
            let pid = unsafe { info.si_pid() };
            #[cfg(target_os = "macos")]
            let pid = info.si_pid;
            return Ok(pid != 0);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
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

    /// Create a watcher, or log why none is available and return `None`.
    ///
    /// Without a watcher, callers fall back to [`process_liveness`].
    #[must_use]
    pub fn try_new_or_log(pid: Pid) -> Option<Self> {
        match Self::try_new(pid) {
            Ok(watcher) => Some(watcher),
            Err(error) => {
                tracing::debug!(
                    target: "chronon::process::exit_watcher",
                    pid = pid.as_raw(),
                    %error,
                    "process exit watcher unavailable"
                );
                None
            }
        }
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

    /// Send SIGKILL to this exact process, even if its numeric PID was reused.
    ///
    /// # Errors
    ///
    /// Returns the kernel error when signaling through the pidfd fails.
    #[cfg(target_os = "linux")]
    pub fn kill(&self) -> Result<()> {
        self.inner.kill()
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

/// Return the fields of a procfs `stat` record that follow the `comm` field.
///
/// Works for both `/proc/<pid>/stat` and `/proc/<pid>/task/<tid>/stat`. The
/// parenthesized `comm` can contain spaces, parentheses and newlines, so the
/// split happens at the *last* `)`. The returned slice starts at the `state`
/// field (field 3), after the single space the kernel writes following `)`,
/// and is empty when the record ends there. Returns `None` when the record
/// has no `)` at all. See `proc_pid_stat(5)`:
/// <https://man7.org/linux/man-pages/man5/proc_pid_stat.5.html>
#[cfg(target_os = "linux")]
#[must_use]
pub(crate) fn proc_stat_fields_after_comm(stat: &[u8]) -> Option<&[u8]> {
    let close_paren = memchr::memrchr(b')', stat)?;
    Some(stat.get(close_paren + 2..).unwrap_or_default())
}

/// Return the single-character scheduler state (field 3) of a procfs `stat`
/// record, or `None` when the record has no `comm` field or ends before it.
#[cfg(target_os = "linux")]
#[must_use]
pub fn proc_stat_state(stat: &[u8]) -> Option<u8> {
    proc_stat_fields_after_comm(stat)?.first().copied()
}

/// Return true for procfs states of a task that has exited: zombie (`Z`) or
/// dead (`X`, and `x` on older kernels).
#[cfg(target_os = "linux")]
#[must_use]
pub fn is_terminal_linux_state(state: u8) -> bool {
    matches!(state, b'Z' | b'X' | b'x')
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

    #[cfg(target_os = "linux")]
    #[test]
    fn parses_proc_stat_state_after_last_comm_paren() {
        // GIVEN
        let stat = |comm: &str, state: char| {
            format!("123 ({comm}) {state} 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 4242")
        };

        // WHEN / THEN
        for state in ['R', 'S', 'D', 'P', 'Z', 'X', 'x', '?'] {
            assert_eq!(
                proc_stat_state(stat("a", state).as_bytes()),
                Some(state as u8)
            );
        }
        for comm in ["foo)bar", "a) b", "a) R (b", "x\ny", ")", "()", " ) ) "] {
            assert_eq!(
                proc_stat_state(stat(comm, 'D').as_bytes()),
                Some(b'D'),
                "{comm:?}"
            );
            assert_eq!(
                proc_stat_fields_after_comm(stat(comm, 'S').as_bytes()),
                Some(&b"S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 4242"[..]),
                "{comm:?}"
            );
        }
        let non_utf8_comm = b"7 (\xff) T 1 2";
        assert_eq!(proc_stat_state(non_utf8_comm), Some(b'T'));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn proc_stat_parsing_distinguishes_missing_comm_from_missing_state() {
        assert_eq!(proc_stat_fields_after_comm(b"invalid"), None);
        assert_eq!(proc_stat_state(b"invalid"), None);
        assert_eq!(proc_stat_fields_after_comm(b""), None);
        for truncated in [&b"1 (a)"[..], b"1 (a) "] {
            assert_eq!(proc_stat_fields_after_comm(truncated), Some(&b""[..]));
            assert_eq!(proc_stat_state(truncated), None);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn recognizes_zombie_and_dead_states_as_terminal() {
        assert!(b"ZXx".iter().all(|&state| is_terminal_linux_state(state)));
        assert!(b"RSDPTtI?"
            .iter()
            .all(|&state| !is_terminal_linux_state(state)));
    }
}
