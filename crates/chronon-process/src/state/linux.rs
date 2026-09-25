//! Linux process-state inspection via `/proc`.
//!
//! All functions read from procfs and never require ptrace attachment.
//! Linux process and thread state from procfs and pidfds.

use std::cell::RefCell;
use std::fs::File;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::num::NonZeroUsize;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use lru::LruCache;

use crate::{ErrorContext, LinuxProcess, NativeThreadId, ProcessMemory, RemoteAddress};

use super::{ProcessExitState, ProcessImageIdentity, ProcessLiveness};

// Cap on open `/proc/<pid>/task/<tid>/stat` file handles per sampling thread.
// Eviction drops the `File`, closing its fd, which keeps chronon under the
// per-process FD limit when the target churns through many short-lived threads.
const THREAD_STAT_CACHE_CAPACITY: usize = 128;

thread_local! {
    static THREAD_STAT_FILES: RefCell<LruCache<(i32, u64), File>> =
        RefCell::new(LruCache::new(
            NonZeroUsize::new(THREAD_STAT_CACHE_CAPACITY).unwrap_or(NonZeroUsize::MIN)
        ));
}

pub(super) struct ProcessExitWatcher {
    pidfd: OwnedFd,
}

impl ProcessExitWatcher {
    pub(super) fn try_new(pid: i32) -> crate::Result<Self> {
        if pid <= 0 {
            return Err(crate::Error::ProcessNotFound { pid });
        }

        // SAFETY: pidfd_open is a raw Linux syscall taking an integer pid and flags.
        let raw_fd = unsafe { libc::syscall(libc::SYS_pidfd_open as libc::c_long, pid, 0) };
        if raw_fd < 0 {
            let err = std::io::Error::last_os_error();
            return match err.raw_os_error() {
                Some(libc::ESRCH) => Err(crate::Error::ProcessNotFound { pid }),
                Some(libc::EPERM) => Err(crate::Error::permission_denied(format!("pid {pid}"))),
                _ => {
                    Err(crate::Error::Io(err).with_context(format!("pidfd_open(pid={pid}) failed")))
                }
            };
        }

        Ok(Self {
            // SAFETY: raw_fd came from pidfd_open and is now uniquely owned here.
            pidfd: unsafe { OwnedFd::from_raw_fd(raw_fd as i32) },
        })
    }

    pub(super) fn poll(&mut self) -> crate::Result<ProcessExitState> {
        let mut fds = libc::pollfd {
            fd: self.pidfd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };

        // SAFETY: `fds` points to valid storage for a single pollfd entry.
        let rc = unsafe { libc::poll(&mut fds, 1, 0) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                return Ok(ProcessExitState::RunningOrUnknown);
            }
            return Err(crate::Error::Io(err)
                .with_context(format!("poll(pidfd={}) failed", self.pidfd.as_raw_fd())));
        }

        Self::interpret_revents(self.pidfd.as_raw_fd(), rc, fds.revents)
    }

    pub(super) fn kill(&self) -> crate::Result<()> {
        // SAFETY: pidfd identifies the process opened by try_new. The signal
        // cannot be redirected to a later process that reuses its numeric PID.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal as libc::c_long,
                self.pidfd.as_raw_fd(),
                libc::SIGKILL,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
        if rc < 0 {
            Err(crate::Error::Io(std::io::Error::last_os_error())
                .with_context("pidfd_send_signal failed"))
        } else {
            Ok(())
        }
    }

    /// Map a successful `poll()` return on the pidfd to an exit state.
    fn interpret_revents(
        pidfd: i32,
        rc: libc::c_int,
        revents: libc::c_short,
    ) -> crate::Result<ProcessExitState> {
        if rc > 0 && (revents & (libc::POLLIN | libc::POLLHUP)) != 0 {
            return Ok(ProcessExitState::Exited);
        }

        if rc > 0 && (revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
            return Err(crate::Error::ProcessWatcherInvalidEvents {
                descriptor: pidfd,
                events: revents,
            });
        }

        Ok(ProcessExitState::RunningOrUnknown)
    }
}

/// Check whether `pid` is alive by inspecting `/proc/<pid>/task`.
///
/// Returns `false` for zombies (`Z`) and dead processes (`X`/`x`).
/// Linux documents `/proc/<pid>/task` and the `stat` state field in
/// `proc_pid_task(5)` and `proc_pid_stat(5)`:
/// <https://man7.org/linux/man-pages/man5/proc_pid_task.5.html>
/// <https://man7.org/linux/man-pages/man5/proc_pid_stat.5.html>
/// Checks liveness through the process's task directory.
///
/// Any non-leader task proves the process is alive. A lone leader is checked
/// for zombie or dead state in its `stat` record.
pub(super) fn process_liveness(pid: i32) -> crate::Result<ProcessLiveness> {
    let mut tasks = match std::fs::read_dir(format!("/proc/{pid}/task")) {
        Ok(tasks) => tasks,
        Err(error) if matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) => {
            return Ok(ProcessLiveness::Gone);
        }
        Err(error) => {
            return Err(crate::Error::from(error))
                .context(format!("failed to inspect tasks for pid {pid}"));
        }
    };

    let mut saw_leader = false;
    for entry in &mut tasks {
        let entry = entry
            .map_err(crate::Error::from)
            .context(format!("failed to inspect a task for pid {pid}"))?;
        let file_name = entry.file_name();
        let Some(file_name) = file_name.to_str() else {
            continue;
        };
        let Ok(tid) = file_name.parse::<i32>() else {
            continue;
        };
        if tid != pid {
            return Ok(ProcessLiveness::Alive);
        }
        saw_leader = true;
    }

    if !saw_leader {
        return Ok(ProcessLiveness::Gone);
    }

    let stat = match std::fs::read(format!("/proc/{pid}/task/{pid}/stat")) {
        Ok(stat) => stat,
        Err(error) if matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) => {
            return Ok(ProcessLiveness::Gone);
        }
        Err(error) => {
            return Err(crate::Error::from(error))
                .context(format!("failed to inspect state for pid {pid}"));
        }
    };

    let Some(fields) = super::proc_stat_fields_after_comm(&stat) else {
        return Err(crate::Error::InvalidData(format!(
            "invalid /proc/{pid}/task/{pid}/stat contents"
        )));
    };
    let Some(&state) = fields.first() else {
        return Err(crate::Error::InvalidData(format!(
            "missing state in /proc/{pid}/task/{pid}/stat"
        )));
    };

    Ok(if super::is_terminal_linux_state(state) {
        ProcessLiveness::Gone
    } else {
        ProcessLiveness::Alive
    })
}

/// Build a [`ProcessImageIdentity`] by reading `/proc/<pid>/exe` and
/// computing an exec marker from the AT_RANDOM auxv cookie (preferred)
/// or the executable's base mapping address.
///
/// `AT_RANDOM` is exposed via `/proc/<pid>/auxv`; see `proc_pid_auxv(5)` and
/// `getauxval(3)`. The executable-base fallback comes from `/proc/<pid>/maps`;
/// see `proc_pid_maps(5)`.
/// <https://man7.org/linux/man-pages/man5/proc_pid_auxv.5.html>
/// <https://man7.org/linux/man-pages/man3/getauxval.3.html>
/// <https://man7.org/linux/man-pages/man5/proc_pid_maps.5.html>
pub(super) fn process_image_identity(
    pid: i32,
    options: crate::ProcessAttachOptions,
) -> crate::Result<Option<ProcessImageIdentity>> {
    let Some(executable) = crate::process::linux::executable_path(pid)? else {
        return Ok(None);
    };
    let mut executable_path = executable.to_string_lossy().into_owned();
    // `readlink` on `/proc/<pid>/exe` appends " (deleted)" when the on-disk
    // binary was unlinked; that should not look like an exec transition.
    if let Some(stripped) = executable_path.strip_suffix(" (deleted)") {
        executable_path = stripped.to_owned();
    }
    let marker = process_image_marker(pid, &executable_path, options);
    Ok(Some(ProcessImageIdentity::new(executable_path, marker)))
}

/// Read the scheduler state of a single thread from `/proc/<pid>/task/<tid>/stat`.
///
/// The single-character thread state comes from `proc_pid_stat(5)`:
/// <https://man7.org/linux/man-pages/man5/proc_pid_stat.5.html>
/// Reads and caches the procfs `stat` file for one thread.
pub(super) fn thread_state(pid: i32, tid: NativeThreadId) -> Option<u8> {
    read_thread_stat(pid, tid, super::proc_stat_state)
}

pub(super) fn thread_execution_state(
    pid: i32,
    tid: NativeThreadId,
) -> Option<super::LinuxThreadState> {
    read_thread_stat(pid, tid, parse_thread_execution_state)
}

fn parse_thread_execution_state(bytes: &[u8]) -> Option<super::LinuxThreadState> {
    let state = super::proc_stat_state(bytes)?;
    let flags = super::proc_stat_fields_after_comm(bytes)?
        .split(|b| b.is_ascii_whitespace())
        .filter(|field| !field.is_empty())
        .nth(6)?;
    let flags: u64 = std::str::from_utf8(flags).ok()?.parse().ok()?;
    const PF_IO_WORKER: u64 = 0x0000_0010;
    const PF_KTHREAD: u64 = 0x0020_0000;
    Some(super::LinuxThreadState {
        cpu_state: super::cpu_state_from_linux_state(Some(state)),
        kernel_worker: flags & (PF_IO_WORKER | PF_KTHREAD) != 0,
    })
}

fn read_thread_stat<T>(
    pid: i32,
    tid: NativeThreadId,
    parse: impl FnOnce(&[u8]) -> Option<T>,
) -> Option<T> {
    let key = (pid, tid.as_u64());
    THREAD_STAT_FILES.with(|cache| {
        let mut cache = cache.borrow_mut();
        let file = match cache.try_get_or_insert_mut(key, || {
            let stat_path = format!("/proc/{pid}/task/{}/stat", tid.as_u64());
            File::open(&stat_path)
        }) {
            Ok(file) => file,
            Err(_) => return None,
        };

        if file.seek(SeekFrom::Start(0)).is_err() {
            cache.pop(&key);
            return None;
        }

        let mut buffer = [0u8; 2048];
        let Ok(bytes_read) = file.read(&mut buffer) else {
            cache.pop(&key);
            return None;
        };
        if bytes_read == 0 {
            cache.pop(&key);
            return None;
        }

        parse(&buffer[..bytes_read])
    })
}

fn process_image_marker(
    pid: i32,
    executable_path: &str,
    options: crate::ProcessAttachOptions,
) -> Option<u64> {
    // Prefer the `AT_RANDOM` cookie because it changes across `exec` without
    // depending on ASLR-stable mapping addresses; see `proc_pid_auxv(5)`.
    let random_cookie = current_process_auxv_entry(pid, libc::AT_RANDOM).and_then(|random_addr| {
        let process = LinuxProcess::without_liveness_check_with_options(pid, options);
        ProcessMemory::read_u64(&process, RemoteAddress::new(random_addr as usize)).ok()
    });
    random_cookie.or_else(|| current_process_executable_base(pid, executable_path))
}

fn current_process_executable_base(pid: i32, executable_path: &str) -> Option<u64> {
    // Fallback marker from the executable mapping itself; `/proc/<pid>/maps`
    // format is documented in `proc_pid_maps(5)`.
    use std::io::BufRead;
    let file = std::fs::File::open(format!("/proc/{pid}/maps")).ok()?;
    for line in std::io::BufReader::new(file).lines() {
        let Ok(line) = line else { continue };
        if let Some(base) = parse_executable_base_from_maps_line(&line, executable_path) {
            return Some(base);
        }
    }
    None
}

fn parse_executable_base_from_maps_line(line: &str, executable_path: &str) -> Option<u64> {
    let entry = crate::proc_maps::parse_proc_maps_line(line).ok()?;
    if !entry.permissions.is_executable() || entry.path()? != std::path::Path::new(executable_path)
    {
        return None;
    }
    Some(entry.address_range.start as u64)
}

fn current_process_auxv_entry(pid: i32, target_type: u64) -> Option<u64> {
    // `/proc/<pid>/auxv` uses the native ELF word size for the target
    // process; see `proc_pid_auxv(5)` and `getauxval(3)`.
    // Auxv entries use the target ELF word size, which can differ from the host.
    let auxv = std::fs::read(format!("/proc/{pid}/auxv")).ok()?;
    let word_size = current_process_auxv_word_size(pid).unwrap_or(std::mem::size_of::<usize>());
    find_auxv_entry(&auxv, word_size, target_type)
}

pub(super) fn current_process_auxv_word_size(pid: i32) -> Option<usize> {
    let mut ident = [0_u8; 5];
    let mut exe = std::fs::File::open(format!("/proc/{pid}/exe")).ok()?;
    exe.read_exact(&mut ident).ok()?;
    elf_class_word_size(&ident)
}

fn elf_class_word_size(ident: &[u8]) -> Option<usize> {
    if ident.len() < 5 || &ident[..4] != b"\x7fELF" {
        return None;
    }

    match ident[4] {
        1 => Some(4),
        2 => Some(8),
        _ => None,
    }
}

fn find_auxv_entry(auxv: &[u8], word_size: usize, target_type: u64) -> Option<u64> {
    crate::auxv::AuxvEntries::new(auxv, word_size)?
        .find_map(|(entry_type, value)| (entry_type == target_type).then_some(value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};
    use std::thread;
    use std::time::{Duration, Instant};

    #[test]
    fn pidfd_watcher_reports_child_exit() {
        let mut child = Command::new("sh")
            .arg("-c")
            .arg("sleep 30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep child");

        let pid = child.id() as i32;
        let mut watcher = ProcessExitWatcher::try_new(pid).expect("create pidfd watcher");
        assert_eq!(
            watcher.poll().expect("poll live child"),
            ProcessExitState::RunningOrUnknown
        );

        child.kill().expect("kill child");
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_exit = false;
        while Instant::now() < deadline {
            if watcher.poll().expect("poll exiting child") == ProcessExitState::Exited {
                saw_exit = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let _ = child.wait();
        assert!(saw_exit, "pidfd watcher should observe child exit");
    }

    #[test]
    fn pidfd_watcher_stays_exited_after_reap() {
        let mut child = Command::new("sh")
            .arg("-c")
            .arg("sleep 30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep child");

        let pid = child.id() as i32;
        let mut watcher = ProcessExitWatcher::try_new(pid).expect("create pidfd watcher");

        child.kill().expect("kill child");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if watcher.poll().expect("poll exiting child") == ProcessExitState::Exited {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }

        let _ = child.wait();
        assert_eq!(
            watcher.poll().expect("poll reaped child"),
            ProcessExitState::Exited,
            "pidfd watcher should remain in exited state after the child is reaped"
        );
    }

    #[test]
    fn pidfd_watcher_returns_error_on_pollnval() {
        // Closing a live pidfd to provoke POLLNVAL races with concurrent
        // fd reuse when tests share a process, so exercise the revents
        // handling directly instead.
        let result = ProcessExitWatcher::interpret_revents(99, 1, libc::POLLNVAL);
        assert!(
            result.is_err(),
            "poll on invalidated pidfd should return Err"
        );
        assert!(matches!(
            result,
            Err(crate::Error::ProcessWatcherInvalidEvents {
                descriptor: 99,
                events: libc::POLLNVAL
            })
        ));

        let result = ProcessExitWatcher::interpret_revents(99, 1, libc::POLLERR);
        assert!(result.is_err(), "POLLERR revents should return Err");

        assert!(matches!(
            ProcessExitWatcher::interpret_revents(99, 1, libc::POLLIN),
            Ok(ProcessExitState::Exited)
        ));
        assert!(matches!(
            ProcessExitWatcher::interpret_revents(99, 0, 0),
            Ok(ProcessExitState::RunningOrUnknown)
        ));
    }

    #[test]
    fn kernel_worker_flags_do_not_depend_on_thread_names() {
        for (name, flags, expected) in [
            ("iou-wrk-123", 4194304_u64, false),
            ("ordinary name)", 4210768, true),
            ("worker", 0x0020_0000, true),
        ] {
            let stat = format!("123 ({name}) S 1 2 3 4 5 {flags} 0 0");
            let state = parse_thread_execution_state(stat.as_bytes()).unwrap();
            assert_eq!(state.kernel_worker, expected);
            assert_eq!(state.cpu_state, super::super::CpuState::Idle);
        }
    }

    #[test]
    fn thread_state_reads_past_a_comm_that_looks_like_a_state() {
        // GIVEN a blocked thread whose comm embeds a fake running state
        let (tid_tx, tid_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let sleeper = thread::Builder::new()
            .name("a) R (b".to_owned())
            .spawn(move || {
                // SAFETY: gettid has no preconditions.
                let tid = unsafe { libc::gettid() };
                tid_tx.send(tid).expect("send tid");
                let _ = release_rx.recv();
            })
            .expect("spawn named thread");
        let tid = tid_rx.recv().expect("receive tid");
        let pid = std::process::id() as i32;
        let native_tid = NativeThreadId::try_from(tid).expect("positive tid");

        // WHEN the thread is blocked on the channel
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut state = thread_state(pid, native_tid);
        while state != Some(b'S') && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
            state = thread_state(pid, native_tid);
        }
        release_tx.send(()).expect("release thread");
        sleeper.join().expect("join named thread");

        // THEN the state comes from after the last `)`, not from the comm
        assert_eq!(state, Some(b'S'));
    }

    #[test]
    fn elf_class_word_size_detects_supported_elf_classes() {
        assert_eq!(elf_class_word_size(b"\x7fELF\x01"), Some(4));
        assert_eq!(elf_class_word_size(b"\x7fELF\x02"), Some(8));
        assert_eq!(elf_class_word_size(b"\x7fELF\x03"), None);
        assert_eq!(elf_class_word_size(b"nope!"), None);
    }

    #[test]
    fn parse_executable_base_from_maps_line_extracts_base() {
        let exe = "/usr/bin/python3";
        assert_eq!(
            parse_executable_base_from_maps_line(
                "55a3c0000000-55a3c0001000 r-xp 00001000 08:01 123456  /usr/bin/python3",
                exe,
            ),
            Some(0x55a3c0000000),
        );
        assert_eq!(
            parse_executable_base_from_maps_line(
                "55a3c0000000-55a3c0001000 r--p 00000000 08:01 123456  /usr/bin/python3",
                exe,
            ),
            None,
        );
        assert_eq!(
            parse_executable_base_from_maps_line(
                "7f000000-7f001000 r-xp 00000000 08:01 999  /usr/lib/libc.so.6",
                exe,
            ),
            None,
        );
    }

    fn auxv_tag_u64(tag: libc::c_ulong) -> u64 {
        #[cfg(target_pointer_width = "64")]
        {
            tag
        }

        #[cfg(target_pointer_width = "32")]
        {
            u64::from(tag)
        }
    }

    #[test]
    fn find_auxv_entry_parses_32_bit_entries() {
        let mut auxv = Vec::new();
        auxv.extend_from_slice(&u32::try_from(libc::AT_PAGESZ).unwrap().to_ne_bytes());
        auxv.extend_from_slice(&4096_u32.to_ne_bytes());
        auxv.extend_from_slice(&u32::try_from(libc::AT_RANDOM).unwrap().to_ne_bytes());
        auxv.extend_from_slice(&0x1234_5678_u32.to_ne_bytes());
        auxv.extend_from_slice(&u32::try_from(libc::AT_NULL).unwrap().to_ne_bytes());
        auxv.extend_from_slice(&0_u32.to_ne_bytes());

        assert_eq!(
            find_auxv_entry(&auxv, 4, libc::AT_RANDOM),
            Some(0x1234_5678)
        );
    }

    #[test]
    fn find_auxv_entry_returns_none_for_empty_input() {
        assert_eq!(find_auxv_entry(&[], 8, libc::AT_RANDOM), None);
    }

    #[test]
    fn find_auxv_entry_returns_none_when_type_not_found() {
        let mut auxv = Vec::new();
        auxv.extend_from_slice(&auxv_tag_u64(libc::AT_PAGESZ).to_ne_bytes());
        auxv.extend_from_slice(&4096_u64.to_ne_bytes());
        auxv.extend_from_slice(&auxv_tag_u64(libc::AT_NULL).to_ne_bytes());
        auxv.extend_from_slice(&0_u64.to_ne_bytes());
        assert_eq!(find_auxv_entry(&auxv, 8, libc::AT_RANDOM), None);
    }

    #[test]
    fn find_auxv_entry_ignores_trailing_bytes() {
        let mut auxv = Vec::new();
        auxv.extend_from_slice(&auxv_tag_u64(libc::AT_RANDOM).to_ne_bytes());
        auxv.extend_from_slice(&0xdead_beef_u64.to_ne_bytes());
        auxv.extend_from_slice(&auxv_tag_u64(libc::AT_NULL).to_ne_bytes());
        auxv.extend_from_slice(&0_u64.to_ne_bytes());
        // Append a few trailing bytes that don't form a complete entry.
        auxv.push(0xff);
        auxv.push(0xfe);
        assert_eq!(
            find_auxv_entry(&auxv, 8, libc::AT_RANDOM),
            Some(0xdead_beef)
        );
    }

    #[test]
    fn parse_executable_base_from_maps_line_handles_deleted_suffix() {
        let exe = "/usr/bin/python3";
        assert_eq!(
            parse_executable_base_from_maps_line(
                "55a3c0000000-55a3c0001000 r-xp 00001000 08:01 123456  /usr/bin/python3 (deleted)",
                exe,
            ),
            Some(0x55a3c0000000),
        );
    }

    #[test]
    fn parse_executable_base_from_maps_line_handles_paths_with_spaces() {
        let exe = "/opt/My App/bin/python3";
        assert_eq!(
            parse_executable_base_from_maps_line(
                "55a3c0000000-55a3c0001000 r-xp 00001000 08:01 123456  /opt/My App/bin/python3",
                exe,
            ),
            Some(0x55a3c0000000),
        );
        // Paths with spaces and (deleted) suffix.
        assert_eq!(
            parse_executable_base_from_maps_line(
                "55a3c0000000-55a3c0001000 r-xp 00001000 08:01 123456  /opt/My App/bin/python3 (deleted)",
                exe,
            ),
            Some(0x55a3c0000000),
        );
    }

    #[test]
    fn parse_executable_base_from_maps_line_returns_none_for_anonymous_mapping() {
        assert_eq!(
            parse_executable_base_from_maps_line(
                "7f000000-7f001000 rw-p 00000000 00:00 0",
                "/usr/bin/python3",
            ),
            None,
        );
    }

    #[test]
    fn find_auxv_entry_parses_64_bit_entries() {
        let mut auxv = Vec::new();
        auxv.extend_from_slice(&auxv_tag_u64(libc::AT_PAGESZ).to_ne_bytes());
        auxv.extend_from_slice(&4096_u64.to_ne_bytes());
        auxv.extend_from_slice(&auxv_tag_u64(libc::AT_RANDOM).to_ne_bytes());
        auxv.extend_from_slice(&0x0123_4567_89ab_cdef_u64.to_ne_bytes());
        auxv.extend_from_slice(&auxv_tag_u64(libc::AT_NULL).to_ne_bytes());
        auxv.extend_from_slice(&0_u64.to_ne_bytes());

        assert_eq!(
            find_auxv_entry(&auxv, 8, libc::AT_RANDOM),
            Some(0x0123_4567_89ab_cdef)
        );
    }
}
