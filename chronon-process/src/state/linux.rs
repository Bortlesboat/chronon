//! Linux process-state inspection via `/proc`.
//!
//! All functions read from procfs and never require ptrace attachment.

use std::cell::RefCell;
use std::fs::File;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::num::NonZeroUsize;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use lru::LruCache;

use crate::{LinuxProcess, NativeThreadId, ProcessImageIdentity, ProcessMemory, RemoteAddress};

use super::{CpuState, ProcessExitState};

// Cap on open `/proc/<pid>/task/<tid>/stat` file handles per sampling thread.
// Eviction drops the `File`, closing its fd, which keeps chronon under the
// per-process FD limit when the target churns through many short-lived threads.
const THREAD_STAT_CACHE_CAPACITY: NonZeroUsize = NonZeroUsize::new(128).unwrap();

thread_local! {
    static THREAD_STAT_FILES: RefCell<LruCache<(i32, u64), File>> =
        RefCell::new(LruCache::new(THREAD_STAT_CACHE_CAPACITY));
}

pub(super) struct ProcessExitWatcher {
    pidfd: OwnedFd,
}

impl ProcessExitWatcher {
    pub(super) fn try_new(pid: i32) -> crate::Result<Self> {
        if pid <= 0 {
            return Err(crate::Error::ProcessNotFound(format!("pid {pid}")));
        }

        // SAFETY: pidfd_open is a raw Linux syscall taking an integer pid and flags.
        let raw_fd = unsafe { libc::syscall(libc::SYS_pidfd_open as libc::c_long, pid, 0) };
        if raw_fd < 0 {
            let err = std::io::Error::last_os_error();
            return match err.raw_os_error() {
                Some(libc::ESRCH) => Err(crate::Error::ProcessNotFound(format!("pid {pid}"))),
                Some(libc::EPERM) => Err(crate::Error::PermissionDenied(format!("pid {pid}"))),
                _ => Err(crate::Error::OsError(format!(
                    "pidfd_open(pid={pid}) failed: {err}"
                ))),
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
            return Err(crate::Error::OsError(format!(
                "poll(pidfd={}) failed: {err}",
                self.pidfd.as_raw_fd()
            )));
        }

        if rc > 0 && (fds.revents & (libc::POLLIN | libc::POLLHUP)) != 0 {
            return Ok(ProcessExitState::Exited);
        }

        if rc > 0 && (fds.revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
            return Err(crate::Error::OsError(format!(
                "poll(pidfd={}) returned error revents: {:#x}",
                self.pidfd.as_raw_fd(),
                fds.revents
            )));
        }

        Ok(ProcessExitState::RunningOrUnknown)
    }
}

/// Check whether `pid` is alive by inspecting `/proc/<pid>/task`.
///
/// Returns `false` for zombies (`Z`) and dead processes (`X`/`x`).
/// Linux documents `/proc/<pid>/task` and the `stat` state field in
/// `proc_pid_task(5)` and `proc_pid_stat(5)`:
/// https://man7.org/linux/man-pages/man5/proc_pid_task.5.html
/// https://man7.org/linux/man-pages/man5/proc_pid_stat.5.html
pub(super) fn process_exists(pid: i32) -> bool {
    let mut tasks = match std::fs::read_dir(format!("/proc/{pid}/task")) {
        Ok(tasks) => tasks,
        Err(err) => return !matches!(err.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)),
    };

    let mut saw_leader = false;
    for entry in &mut tasks {
        let Ok(entry) = entry else {
            continue;
        };
        let file_name = entry.file_name();
        let Some(file_name) = file_name.to_str() else {
            continue;
        };
        let Ok(tid) = file_name.parse::<i32>() else {
            continue;
        };
        if tid != pid {
            return true;
        }
        saw_leader = true;
    }

    if !saw_leader {
        return false;
    }

    let stat = match std::fs::read(format!("/proc/{pid}/task/{pid}/stat")) {
        Ok(stat) => stat,
        Err(err) => return !matches!(err.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)),
    };

    let Some(close_paren) = stat.iter().rposition(|&byte| byte == b')') else {
        return true;
    };
    let Some(&state) = stat.get(close_paren + 2) else {
        return true;
    };

    !matches!(state, b'Z' | b'X' | b'x')
}

/// Build a [`ProcessImageIdentity`] by reading `/proc/<pid>/exe` and
/// computing an exec marker from the AT_RANDOM auxv cookie (preferred)
/// or the executable's base mapping address.
///
/// `AT_RANDOM` is exposed via `/proc/<pid>/auxv`; see `proc_pid_auxv(5)` and
/// `getauxval(3)`. The executable-base fallback comes from `/proc/<pid>/maps`;
/// see `proc_pid_maps(5)`.
/// https://man7.org/linux/man-pages/man5/proc_pid_auxv.5.html
/// https://man7.org/linux/man-pages/man3/getauxval.3.html
/// https://man7.org/linux/man-pages/man5/proc_pid_maps.5.html
pub(super) fn process_image_identity(pid: i32) -> Option<ProcessImageIdentity> {
    let mut executable_path = std::fs::read_link(format!("/proc/{pid}/exe"))
        .ok()?
        .to_string_lossy()
        .into_owned();
    // `readlink` on `/proc/<pid>/exe` appends " (deleted)" when the on-disk
    // binary was unlinked; that should not look like an exec transition.
    if let Some(stripped) = executable_path.strip_suffix(" (deleted)") {
        executable_path = stripped.to_owned();
    }
    let marker = process_image_marker(pid, &executable_path);
    Some(ProcessImageIdentity::new(executable_path, marker))
}

/// Read the scheduler state of a single thread from `/proc/<pid>/task/<tid>/stat`.
///
/// The single-character thread state comes from `proc_pid_stat(5)`:
/// https://man7.org/linux/man-pages/man5/proc_pid_stat.5.html
pub(super) fn thread_cpu_state(pid: i32, tid: NativeThreadId) -> CpuState {
    let key = (pid, tid.as_u64());
    THREAD_STAT_FILES.with(|cache| {
        let mut cache = cache.borrow_mut();
        let file = match cache.try_get_or_insert_mut(key, || {
            let stat_path = format!("/proc/{pid}/task/{}/stat", tid.as_u64());
            File::open(&stat_path)
        }) {
            Ok(file) => file,
            Err(_) => return CpuState::Unknown,
        };

        if file.seek(SeekFrom::Start(0)).is_err() {
            cache.pop(&key);
            return CpuState::Unknown;
        }

        let mut buffer = [0u8; 2048];
        let Ok(bytes_read) = file.read(&mut buffer[..2047]) else {
            cache.pop(&key);
            return CpuState::Unknown;
        };
        if bytes_read == 0 {
            cache.pop(&key);
            return CpuState::Unknown;
        }

        parse_thread_cpu_state(&buffer[..bytes_read])
    })
}

fn parse_thread_cpu_state(bytes: &[u8]) -> CpuState {
    // Use rposition to find the *last* `)` because the comm field can
    // contain arbitrary characters including parens (e.g. `foo)bar`).
    let Some(p) = memchr::memrchr(b')', bytes) else {
        return CpuState::Unknown;
    };

    let mut idx = p + 2;
    if idx < bytes.len() && bytes[idx] == b' ' {
        idx += 1;
    }

    let Some(&state) = bytes.get(idx) else {
        return CpuState::Unknown;
    };

    match state {
        b'R' => CpuState::Running,
        b'S' | b'D' | b'T' | b't' | b'Z' | b'I' | b'X' => CpuState::Idle,
        _ => CpuState::Unknown,
    }
}

fn process_image_marker(pid: i32, executable_path: &str) -> Option<u64> {
    // Prefer the `AT_RANDOM` cookie because it changes across `exec` without
    // depending on ASLR-stable mapping addresses; see `proc_pid_auxv(5)`.
    let random_cookie = current_process_auxv_entry(pid, libc::AT_RANDOM).and_then(|random_addr| {
        let process = LinuxProcess::new(pid).ok()?;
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
    let mut fields = line.split_whitespace();
    let range = fields.next()?;
    let perms = fields.next()?;
    let _offset = fields.next()?;
    let _dev = fields.next()?;
    let _inode = fields.next()?;
    // The path is everything after the inode field. We collect and rejoin
    // remaining tokens to handle paths with spaces (rare but possible in
    // enterprise environments) and the kernel's " (deleted)" suffix for
    // unlinked binaries.
    let remaining: Vec<&str> = fields.collect();
    if remaining.is_empty() {
        return None;
    }
    let path = remaining.join(" ");
    let normalized_path = path.strip_suffix(" (deleted)").unwrap_or(&path);
    if !perms.contains('x') || normalized_path != executable_path {
        return None;
    }
    let (start, _) = range.split_once('-')?;
    u64::from_str_radix(start, 16).ok()
}

fn current_process_auxv_entry(pid: i32, target_type: u64) -> Option<u64> {
    // `/proc/<pid>/auxv` uses the native ELF word size for the target
    // process; see `proc_pid_auxv(5)` and `getauxval(3)`.
    let auxv = std::fs::read(format!("/proc/{pid}/auxv")).ok()?;
    let word_size = current_process_auxv_word_size(pid).unwrap_or(std::mem::size_of::<usize>());
    find_auxv_entry(&auxv, word_size, target_type)
}

fn current_process_auxv_word_size(pid: i32) -> Option<usize> {
    let mut ident = [0_u8; 5];
    let mut exe = std::fs::File::open(format!("/proc/{pid}/exe")).ok()?;
    exe.read_exact(&mut ident).ok()?;
    elf_class_word_size(&ident)
}

fn parse_native_auxv_word(bytes: &[u8]) -> Option<u64> {
    match bytes.len() {
        4 => Some(u32::from_ne_bytes(bytes.try_into().ok()?) as u64),
        8 => Some(u64::from_ne_bytes(bytes.try_into().ok()?)),
        _ => None,
    }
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
    let entry_size = word_size.checked_mul(2)?;

    for entry in auxv.chunks_exact(entry_size) {
        let (a_type_bytes, a_val_bytes) = entry.split_at(word_size);
        let a_type = parse_native_auxv_word(a_type_bytes)?;
        let a_val = parse_native_auxv_word(a_val_bytes)?;
        if a_type == libc::AT_NULL {
            break;
        }
        if a_type == target_type {
            return Some(a_val);
        }
    }
    None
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
        use std::mem::ManuallyDrop;

        let mut child = Command::new("sh")
            .arg("-c")
            .arg("sleep 30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep child");

        let pid = child.id() as i32;
        let watcher = ProcessExitWatcher::try_new(pid).expect("create pidfd watcher");

        // Extract the raw fd, then prevent OwnedFd from closing it on drop
        // (Rust's IO safety check aborts on double-close in debug builds).
        let raw = watcher.pidfd.as_raw_fd();
        let mut watcher = ManuallyDrop::new(watcher);

        // SAFETY: close the fd to provoke POLLNVAL on next poll.
        unsafe {
            libc::close(raw);
        }

        // ManuallyDrop<T> implements DerefMut, so we can call poll() directly.
        let result = watcher.poll();
        assert!(
            result.is_err(),
            "poll on invalidated pidfd should return Err"
        );
        let err_msg = format!("{}", result.unwrap_err());
        assert!(
            err_msg.contains("error revents"),
            "error should mention revents, got: {err_msg}"
        );

        // watcher is ManuallyDrop - its fd is already closed, nothing to clean up.
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn parse_thread_cpu_state_detects_linux_states() {
        assert_eq!(
            parse_thread_cpu_state(b"123 (a) R 1 2 3"),
            CpuState::Running
        );
        assert_eq!(parse_thread_cpu_state(b"123 (a) S 1 2 3"), CpuState::Idle);
        assert_eq!(parse_thread_cpu_state(b"123 (a) X 1 2 3"), CpuState::Idle);
        assert_eq!(
            parse_thread_cpu_state(b"123 (a) ? 1 2 3"),
            CpuState::Unknown
        );
        // comm can contain parens, so we use rposition for the closing ')'.
        assert_eq!(
            parse_thread_cpu_state(b"123 (foo)bar) R 1 2 3"),
            CpuState::Running
        );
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
