//! Child process discovery and subprocess tracking.

use std::path::Path;
use std::time::Duration;

use nix::unistd::Pid;

/// Maximum number of child profilers to track simultaneously.
pub const MAX_CHILD_PROFILERS: usize = 100;

/// Discover direct child PIDs of the given process.
///
/// Tries `/proc/{pid}/task/{tid}/children` first (fast, requires
/// `CONFIG_PROC_CHILDREN`). Falls back to scanning `/proc` for entries whose
/// ppid (field 4 of `/proc/{child}/stat`) matches `pid`.
#[cfg(target_os = "linux")]
pub fn discover_children(pid: Pid) -> crate::Result<Vec<Pid>> {
    let pid = pid.as_raw();
    let task_dir = proc_pid_path(pid).join("task");
    let entries = std::fs::read_dir(task_dir)?;

    if let Some(children) = discover_children_via_proc_children(entries)? {
        return Ok(children.into_iter().map(Pid::from_raw).collect());
    }

    // No CONFIG_PROC_CHILDREN? Fine. We'll do it the hard way (and complain silently).
    Ok(discover_children_via_stat(pid)?
        .into_iter()
        .map(Pid::from_raw)
        .collect())
}

#[cfg(target_os = "linux")]
fn discover_children_via_proc_children(
    entries: std::fs::ReadDir,
) -> crate::Result<Option<Vec<i32>>> {
    let mut any_children_file_read = false;
    let mut children = Vec::new();

    for entry in entries {
        let entry = entry?;
        let content = match std::fs::read_to_string(entry.path().join("children")) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        any_children_file_read = true;
        for token in content.split_whitespace() {
            if let Ok(pid) = token.parse::<i32>() {
                children.push(pid);
            }
        }
    }

    // Multiple threads can report the same child; keep one PID per customer.
    children.sort_unstable();
    children.dedup();

    Ok(any_children_file_read.then_some(children))
}

/// Scan `/proc` to find processes whose parent PID (field 4 in
/// `/proc/{child}/stat`) equals `pid`.
#[cfg(target_os = "linux")]
fn discover_children_via_stat(pid: i32) -> crate::Result<Vec<i32>> {
    let mut children = Vec::new();
    let entries = std::fs::read_dir("/proc")?;

    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(candidate) = name.to_str().and_then(|s| s.parse::<i32>().ok()) else {
            continue;
        };

        let stat_path = proc_pid_path(candidate).join("stat");
        let Ok(stat) = std::fs::read_to_string(stat_path) else {
            continue;
        };
        if parse_parent_pid_from_stat(&stat) == Some(pid) {
            children.push(candidate);
        }
    }

    Ok(children)
}

#[cfg(target_os = "linux")]
#[inline]
fn proc_pid_path(pid: i32) -> std::path::PathBuf {
    Path::new("/proc").join(pid.to_string())
}

#[cfg(target_os = "linux")]
fn parse_parent_pid_from_stat(stat: &str) -> Option<i32> {
    let after_comm = stat.rfind(')')?;
    stat.get(after_comm + 2..)?
        .split_whitespace()
        .nth(1)?
        .parse::<i32>()
        .ok()
}

#[cfg(target_os = "linux")]
#[inline]
fn pid_exists(pid: i32) -> bool {
    std::fs::metadata(proc_pid_path(pid)).is_ok()
}

/// Discover direct child PIDs of the given process.
#[cfg(target_os = "macos")]
pub fn discover_children(pid: Pid) -> crate::Result<Vec<Pid>> {
    Ok(list_child_pids(pid.as_raw())?
        .into_iter()
        .map(Pid::from_raw)
        .collect())
}

/// Discover all transitive descendants of `root` (BFS through the process tree).
///
/// On Linux without `CONFIG_PROC_CHILDREN`, falls back to a single
/// `/proc/*/stat` walk rather than calling [`discover_children`] per node
/// (which would silently re-walk `/proc` per descendant).
#[cfg(target_os = "linux")]
pub fn discover_all_descendants(root: Pid) -> crate::Result<Vec<Pid>> {
    let root = root.as_raw();
    let descendants = match descendants_via_proc_children(root)? {
        Some(descendants) => descendants,
        None => descendants_via_stat(root)?,
    };
    Ok(descendants.into_iter().map(Pid::from_raw).collect())
}

#[cfg(target_os = "linux")]
fn descendants_via_proc_children(root: i32) -> crate::Result<Option<Vec<i32>>> {
    let mut visited: std::collections::HashSet<i32> = std::collections::HashSet::from([root]);
    let entries = std::fs::read_dir(proc_pid_path(root).join("task"))?;
    let Some(mut stack) = discover_children_via_proc_children(entries)? else {
        return Ok(None);
    };
    let mut out = Vec::new();
    while let Some(pid) = stack.pop() {
        if !visited.insert(pid) {
            continue;
        }
        out.push(pid);
        // Once the fast path worked for root it works kernel-wide; per-pid
        // failures here are races (pid exited), silently skipped.
        if let Some(children) = read_children_fast(pid)? {
            stack.extend(children);
        }
    }
    Ok(Some(out))
}

#[cfg(target_os = "linux")]
fn read_children_fast(pid: i32) -> crate::Result<Option<Vec<i32>>> {
    let entries = match std::fs::read_dir(proc_pid_path(pid).join("task")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    discover_children_via_proc_children(entries)
}

#[cfg(target_os = "linux")]
fn descendants_via_stat(root: i32) -> crate::Result<Vec<i32>> {
    let mut children_of: std::collections::HashMap<i32, Vec<i32>> =
        std::collections::HashMap::new();
    let entries = std::fs::read_dir("/proc")?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<i32>().ok()) else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(proc_pid_path(pid).join("stat")) else {
            continue;
        };
        if let Some(ppid) = parse_parent_pid_from_stat(&stat) {
            children_of.entry(ppid).or_default().push(pid);
        }
    }

    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(pid) = stack.pop() {
        if let Some(kids) = children_of.get(&pid) {
            for &kid in kids {
                out.push(kid);
                stack.push(kid);
            }
        }
    }
    Ok(out)
}

/// Discover all transitive descendants of `root` (BFS through the process tree).
#[cfg(target_os = "macos")]
pub fn discover_all_descendants(root: Pid) -> crate::Result<Vec<Pid>> {
    let mut out = Vec::new();
    let mut stack = vec![root.as_raw()];
    let mut visited = std::collections::HashSet::new();
    while let Some(pid) = stack.pop() {
        for child in list_child_pids(pid)? {
            if visited.insert(child) {
                out.push(child);
                stack.push(child);
            }
        }
    }
    Ok(out.into_iter().map(Pid::from_raw).collect())
}

#[cfg(target_os = "macos")]
fn list_child_pids(ppid: i32) -> crate::Result<Vec<i32>> {
    extern "C" {
        fn proc_listchildpids(
            ppid: libc::c_int,
            buffer: *mut libc::c_int,
            buffersize: libc::c_int,
        ) -> libc::c_int;
    }

    if !pid_exists(ppid) {
        return Err(crate::Error::ProcessNotFound { pid: ppid });
    }

    let count = unsafe { proc_listchildpids(ppid, std::ptr::null_mut(), 0) };
    if count < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    if count == 0 {
        return Ok(Vec::new());
    }

    // Nobody at Apple knows whether this returns bytes or entries. The
    // kernel can't even agree with itself across versions. Just allocate
    // for the worst case and let retain(|pid| *pid > 0) clean up the mess.
    let raw_count = count as usize;
    let bytes_per_pid = std::mem::size_of::<libc::c_int>();
    let mut buffer = vec![0i32; raw_count.max(1)];
    let buf_size = buffer
        .len()
        .checked_mul(bytes_per_pid)
        .and_then(|size| libc::c_int::try_from(size).ok())
        .ok_or(crate::Error::ChildProcessBufferOverflow { count })?;
    let n = unsafe { proc_listchildpids(ppid, buffer.as_mut_ptr(), buf_size) };

    if n < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    if n == 0 {
        return Ok(Vec::new());
    }

    buffer.truncate(buffer.len().min(n as usize));
    buffer.retain(|pid| *pid > 0);
    buffer.sort_unstable();
    buffer.dedup();
    Ok(buffer)
}

#[cfg(target_os = "macos")]
#[inline]
fn pid_exists(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    let rc = unsafe { libc::kill(pid, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error()
        .raw_os_error()
        .is_some_and(|code| code == libc::EPERM)
}

/// Generate an output path for a subprocess by inserting the PID before the
/// first extension (e.g. `"profile.svg"` + 1234 → `"profile.1234.svg"`).
pub fn subprocess_output_path(base_output: &str, pid: Pid) -> String {
    let path = Path::new(base_output);
    let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
        return format!("{base_output}.{pid}");
    };

    let tagged_file_name = if let Some((stem, ext)) = file_name.split_once('.') {
        format!("{stem}.{pid}.{ext}")
    } else {
        format!("{file_name}.{pid}")
    };

    path.with_file_name(tagged_file_name)
        .to_string_lossy()
        .into_owned()
}

/// Tracks new child processes of a root PID via periodic polling.
///
/// Each [`poll`](Self::poll) returns only newly discovered PIDs.  Does not
/// own a thread — callers drive the polling cadence.
///
/// Seen PIDs use `Vec` (linear scan): bounded by [`MAX_CHILD_PROFILERS`]
/// (100), where hashing overhead exceeds the scan cost.
pub struct ChildProcessMonitor {
    root_pid: Pid,
    seen_pids: Vec<Pid>,
    poll_interval: Duration,
}

impl ChildProcessMonitor {
    pub fn new(root_pid: Pid, poll_interval: Duration) -> std::io::Result<Self> {
        if poll_interval.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "poll interval must be greater than zero",
            ));
        }
        Ok(Self {
            root_pid,
            seen_pids: Vec::new(),
            poll_interval,
        })
    }

    #[inline]
    pub fn poll_interval(&self) -> Duration {
        self.poll_interval
    }

    #[inline]
    pub fn seen_pids(&self) -> &[Pid] {
        &self.seen_pids
    }

    #[inline]
    pub fn seen_count(&self) -> usize {
        self.seen_pids.len()
    }

    #[inline]
    pub fn at_capacity(&self) -> bool {
        self.seen_pids.len() >= MAX_CHILD_PROFILERS
    }

    fn prune_seen_pids(&mut self) {
        self.seen_pids.retain(|pid| pid_exists(pid.as_raw()));
    }

    /// Returns only *newly discovered* PIDs since the last call.
    pub fn poll(&mut self) -> crate::Result<Vec<Pid>> {
        self.prune_seen_pids();
        if self.at_capacity() {
            // Party's full. No more guests.
            return Ok(Vec::new());
        }

        let children = discover_children(self.root_pid)?;
        let mut new_pids = Vec::new();

        for pid in children {
            if self.seen_pids.contains(&pid) {
                continue;
            }
            self.seen_pids.push(pid);
            new_pids.push(pid);

            if self.at_capacity() {
                break;
            }
        }

        Ok(new_pids)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subprocess_output_path_inserts_pid_before_first_extension() {
        // GIVEN
        let cases = [
            ("profile.svg", 1234, "profile.1234.svg"),
            ("profile.gecko.json", 1234, "profile.1234.gecko.json"),
            (
                "profile.speedscope.json",
                5678,
                "profile.5678.speedscope.json",
            ),
            ("dir/profile.svg", 1234, "dir/profile.1234.svg"),
            ("out/trace.bin", 42, "out/trace.42.bin"),
            ("profile", 1234, "profile.1234"),
        ];

        // WHEN/THEN
        for (input, pid, expected) in cases {
            assert_eq!(subprocess_output_path(input, Pid::from_raw(pid)), expected);
        }
    }

    #[test]
    fn monitor_poll_reports_nonexistent_pid() -> crate::Result<()> {
        // GIVEN
        let mut monitor =
            ChildProcessMonitor::new(Pid::from_raw(999_999_999), Duration::from_millis(100))?;

        // WHEN
        assert!(monitor.poll().is_err());

        // THEN
        assert_eq!(monitor.seen_count(), 0);
        Ok(())
    }

    #[test]
    fn monitor_poll_stops_when_at_capacity() -> crate::Result<()> {
        // GIVEN
        let mut monitor =
            ChildProcessMonitor::new(Pid::from_raw(999_999_999), Duration::from_millis(100))?;
        let self_pid = Pid::from_raw(std::process::id() as i32);
        for _ in 0..MAX_CHILD_PROFILERS {
            monitor.seen_pids.push(self_pid);
        }

        // WHEN/THEN
        assert!(monitor.at_capacity());
        assert!(monitor.poll()?.is_empty());
        Ok(())
    }

    #[test]
    fn monitor_poll_deduplicates_across_calls() -> crate::Result<()> {
        // GIVEN
        let mut monitor = ChildProcessMonitor::new(
            Pid::from_raw(std::process::id() as i32),
            Duration::from_millis(100),
        )?;

        assert!(ChildProcessMonitor::new(Pid::from_raw(1), Duration::ZERO).is_err());

        // WHEN
        let first = monitor.poll()?;
        let count_after_first = monitor.seen_count();
        let second = monitor.poll()?;

        // THEN
        for pid in &second {
            assert!(!first.contains(pid), "PID {pid} reported twice");
        }
        assert!(monitor.seen_count() >= count_after_first);
        Ok(())
    }

    #[test]
    fn discover_children_reports_nonexistent_pid() {
        assert!(discover_children(Pid::from_raw(999_999_999)).is_err());
    }
}
