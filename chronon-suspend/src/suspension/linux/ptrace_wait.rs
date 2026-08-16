use crate::Error;
use nix::libc;
use nix::sys::ptrace;
use nix::sys::signal::Signal;
use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};
use nix::unistd::Pid;
use std::time::Duration;

const PTRACE_LISTEN: libc::c_uint = 0x4208;
pub(super) const DETACH_WAIT_TIMEOUT: Duration = Duration::from_millis(250);
const DETACH_TOTAL_TIMEOUT_CAP: Duration = Duration::from_secs(10);
const DETACH_YIELD_BEFORE_SLEEP: u32 = 16;

pub(super) fn detach_timeout_for_thread_count(thread_count: usize) -> Duration {
    let thread_count = u32::try_from(thread_count).unwrap_or(u32::MAX);
    DETACH_WAIT_TIMEOUT
        .checked_mul(thread_count.max(1))
        .unwrap_or(DETACH_TOTAL_TIMEOUT_CAP)
        .min(DETACH_TOTAL_TIMEOUT_CAP)
}

fn thread_stat_is_terminal(stat: &[u8]) -> bool {
    let Some(close_paren) = stat.iter().rposition(|byte| *byte == b')') else {
        return false;
    };
    matches!(stat.get(close_paren + 2), Some(b'Z' | b'X' | b'x'))
}

pub(super) fn thread_is_terminal(pid: i32, tid: i32) -> bool {
    match std::fs::read(format!("/proc/{pid}/task/{tid}/stat")) {
        Ok(stat) => thread_stat_is_terminal(&stat),
        Err(error) => matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)),
    }
}

pub(super) fn map_proc_task_read_error(pid: i32, path: &str, err: std::io::Error) -> Error {
    match err.kind() {
        std::io::ErrorKind::NotFound => chronon_process::Error::ProcessNotFound { pid }.into(),
        std::io::ErrorKind::PermissionDenied => chronon_process::Error::PermissionDenied {
            cause: chronon_process::PermissionDeniedCause::Denied,
            detail: format!("cannot read {path}: {err}"),
        }
        .into(),
        _ => chronon_process::Error::Io(err)
            .with_context(format!("cannot read {path}"))
            .into(),
    }
}

pub(super) fn ptrace_error(operation: impl Into<String>, error: nix::errno::Errno) -> Error {
    chronon_process::Error::Io(std::io::Error::from_raw_os_error(error as i32))
        .with_context(operation)
        .into()
}

pub(super) fn ptrace_listen(pid: Pid) -> nix::Result<()> {
    let result = unsafe {
        libc::ptrace(
            PTRACE_LISTEN as _,
            pid.as_raw(),
            std::ptr::null_mut::<libc::c_void>(),
            std::ptr::null_mut::<libc::c_void>(),
        )
    };
    if result == -1 {
        Err(nix::errno::Errno::last())
    } else {
        Ok(())
    }
}

pub(super) fn waitpid_tid_only(tid: Pid, flags: Option<WaitPidFlag>) -> nix::Result<WaitStatus> {
    debug_assert!(
        tid.as_raw() > 0,
        "waitpid_tid_only called with non-positive tid: {tid}"
    );
    waitpid(tid, flags)
}

pub(super) fn is_group_stop(tid: i32, signal: Signal) -> bool {
    let stopping = matches!(
        signal,
        Signal::SIGSTOP | Signal::SIGTSTP | Signal::SIGTTIN | Signal::SIGTTOU
    );
    stopping
        && matches!(
            ptrace::getsiginfo(Pid::from_raw(tid)),
            Err(nix::errno::Errno::EINVAL)
        )
}

pub(super) fn detach_idle_backoff(idle_iterations: &mut u32, made_progress: bool) {
    if made_progress {
        *idle_iterations = 0;
    } else {
        *idle_iterations = idle_iterations.saturating_add(1);
        if *idle_iterations > DETACH_YIELD_BEFORE_SLEEP {
            std::thread::sleep(Duration::from_millis(1));
        } else {
            std::thread::yield_now();
        }
    }
}
