//! macOS process-state inspection via Mach APIs and `proc_pidinfo`.

use crate::{NativeThreadId, ProcessImageIdentity};
use nix::sys::event::{EventFilter, EventFlag, FilterFlag, KEvent, Kqueue};

use super::{CpuState, ProcessExitState};

/// Buffer for non-blocking kqueue polling.
const KEVENT_POLL_BUF_SIZE: usize = 4;

pub(super) struct ProcessExitWatcher {
    kqueue: Kqueue,
    /// Inner latch: once we observe NOTE_EXIT, stay in Exited state even if
    /// EV_CLEAR resets the kernel event. The outer wrapper in state/mod.rs
    /// also latches, but this makes the inner watcher self-consistent.
    exited: bool,
}

impl ProcessExitWatcher {
    pub(super) fn try_new(pid: i32) -> crate::Result<Self> {
        if pid <= 0 {
            return Err(crate::Error::ProcessNotFound(format!("pid {pid}")));
        }

        let kqueue = Kqueue::new()
            .map_err(|err| crate::Error::OsError(format!("kqueue() failed: {err}")))?;
        let changes = [KEvent::new(
            pid as usize,
            EventFilter::EVFILT_PROC,
            EventFlag::EV_ADD | EventFlag::EV_ENABLE | EventFlag::EV_CLEAR,
            FilterFlag::NOTE_EXIT,
            0,
            0,
        )];
        let mut events = [];
        kqueue.kevent(&changes, &mut events, None).map_err(|err| {
            crate::Error::OsError(format!(
                "kevent NOTE_EXIT registration for pid {pid} failed: {err}"
            ))
        })?;

        Ok(Self {
            kqueue,
            exited: false,
        })
    }

    pub(super) fn poll(&mut self) -> crate::Result<ProcessExitState> {
        if self.exited {
            return Ok(ProcessExitState::Exited);
        }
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
        let count = match self.kqueue.kevent(&[], &mut events, Some(timeout)) {
            Ok(count) => count,
            Err(nix::errno::Errno::EINTR) => return Ok(ProcessExitState::RunningOrUnknown),
            Err(err) => {
                return Err(crate::Error::OsError(format!(
                    "kevent NOTE_EXIT poll failed: {err}"
                )));
            }
        };

        if count == 0 {
            return Ok(ProcessExitState::RunningOrUnknown);
        }

        for event in events.iter().take(count) {
            if event
                .filter()
                .map_err(|err| crate::Error::OsError(format!("invalid kevent filter: {err}")))?
                == EventFilter::EVFILT_PROC
                && event.fflags().contains(FilterFlag::NOTE_EXIT)
            {
                self.exited = true;
                return Ok(ProcessExitState::Exited);
            }
        }

        Ok(ProcessExitState::RunningOrUnknown)
    }
}

/// Check whether `pid` is alive by delegating to the Mach process backend.
pub(super) fn process_exists(pid: i32) -> bool {
    crate::process::macos::process_exists(pid)
}

/// Build a [`ProcessImageIdentity`] using the executable path and the base
/// address of its first executable mapping as the exec marker.
pub(super) fn process_image_identity(pid: i32) -> Option<ProcessImageIdentity> {
    let executable_path = crate::process::macos::executable_path(pid)?
        .to_string_lossy()
        .into_owned();
    // Keep the executable path even if the best-effort marker lookup fails:
    // post-exec `task_for_pid` can become unavailable on macOS, but a path
    // change alone is still enough for exec-transition detection.
    let mut image_marker = None;
    match crate::process::macos::get_task_for_pid(pid) {
        Ok(task) => {
            // Marker is captured via closure side-effect; both the ControlFlow
            // result and any enumeration failure are non-fatal here — the
            // executable path alone is enough for exec-transition detection.
            let _ = crate::process::macos::for_each_mapped_region(pid, &task, |region| {
                if region.is_executable() && region.path == executable_path {
                    image_marker = Some(region.address);
                    std::ops::ControlFlow::Break(())
                } else {
                    std::ops::ControlFlow::Continue(())
                }
            });
        }
        Err(err) => {
            tracing::trace!(pid, error = %err, "task_for_pid unavailable for image marker lookup");
        }
    }

    Some(ProcessImageIdentity::new(executable_path, image_marker))
}

/// Query the Mach thread run state via `proc_pidinfo(PROC_PIDTHREADINFO)`.
pub(super) fn thread_cpu_state(pid: i32, tid: NativeThreadId) -> CpuState {
    use libc::proc_pidinfo;

    const PROC_PIDTHREADINFO: i32 = 5;
    const TH_STATE_RUNNING: i32 = 1;

    #[repr(C)]
    // Keep this field-for-field in sync with Darwin's `struct proc_threadinfo`
    // from `<sys/proc_info.h>`. The macOS SDK defines:
    // `PROC_PIDTHREADINFO_SIZE == sizeof(struct proc_threadinfo)`, so
    // `proc_pidinfo(PROC_PIDTHREADINFO, ...)` expects the full layout, not
    // just the prefix up to `pth_run_state`.
    struct ProcThreadInfo {
        user_time: u64,
        system_time: u64,
        cpu_usage: i32,
        policy: i32,
        run_state: i32,
        flags: i32,
        sleep_time: i32,
        curpri: i32,
        priority: i32,
        maxpriority: i32,
        name: [u8; 64],
    }

    // SAFETY: ProcThreadInfo is repr(C) and all-zero is valid for every field.
    let mut ti: ProcThreadInfo = unsafe { std::mem::zeroed() };
    // SAFETY: proc_pidinfo writes thread info into `ti`, which is a valid
    // mutable buffer with the full `proc_threadinfo` layout expected by
    // `PROC_PIDTHREADINFO`.
    let result = unsafe {
        proc_pidinfo(
            pid,
            PROC_PIDTHREADINFO,
            tid.as_u64(),
            std::ptr::from_mut(&mut ti).cast::<libc::c_void>(),
            std::mem::size_of::<ProcThreadInfo>() as i32,
        )
    };
    if result as usize != std::mem::size_of::<ProcThreadInfo>() {
        return CpuState::Unknown;
    }

    if ti.run_state == TH_STATE_RUNNING {
        CpuState::Running
    } else {
        CpuState::Idle
    }
}
