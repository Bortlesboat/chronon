//! Child process discovery and subprocess tracking.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use nix::unistd::Pid;

#[cfg(target_os = "linux")]
use crate::process::linux::pid_exists;

/// Maximum number of child profilers to track simultaneously.
const MAX_CHILD_PROFILERS: usize = 100;

/// A snapshot of the descendants below one process.
///
/// Child lists are sorted by PID, and each descendant appears exactly once.
#[derive(Debug)]
pub struct ProcessTree {
    root: Pid,
    children: HashMap<Pid, Vec<Pid>>,
}

impl ProcessTree {
    /// Return the process at the root of this snapshot.
    #[must_use]
    pub fn root(&self) -> Pid {
        self.root
    }

    /// Return the sorted direct children of `parent` in this snapshot.
    #[must_use]
    pub fn children(&self, parent: Pid) -> &[Pid] {
        self.children.get(&parent).map_or(&[], Vec::as_slice)
    }
}

fn sort_dedup_children(children: &mut Vec<i32>) {
    children.sort_unstable();
    children.dedup();
}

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

    let mut children = match discover_children_via_proc_children(entries)? {
        Some(children) => children,
        None => discover_children_via_stat(pid)?,
    };
    sort_dedup_children(&mut children);
    Ok(children.into_iter().map(Pid::from_raw).collect())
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

    Ok(any_children_file_read.then_some(children))
}

/// Scan `/proc` to find processes whose parent PID (field 4 in
/// `/proc/{child}/stat`) equals `pid`.
#[cfg(target_os = "linux")]
fn discover_children_via_stat(pid: i32) -> crate::Result<Vec<i32>> {
    Ok(process_parents()?
        .filter_map(|(candidate, parent_pid)| (parent_pid == pid).then_some(candidate))
        .collect())
}

#[cfg(target_os = "linux")]
fn process_parents() -> crate::Result<impl Iterator<Item = (i32, i32)>> {
    let entries = std::fs::read_dir("/proc")?;
    Ok(entries.filter_map(|entry| {
        let entry = entry.ok()?;
        let pid = entry.file_name().to_str()?.parse().ok()?;
        let stat = std::fs::read_to_string(proc_pid_path(pid).join("stat")).ok()?;
        Some((pid, parse_parent_pid_from_stat(&stat)?))
    }))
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

/// Discover direct child PIDs of the given process.
#[cfg(target_os = "macos")]
pub fn discover_children(pid: Pid) -> crate::Result<Vec<Pid>> {
    let mut children = list_child_pids(pid.as_raw())?;
    sort_dedup_children(&mut children);
    Ok(children.into_iter().map(Pid::from_raw).collect())
}

/// Take a snapshot of the process tree below `root`.
///
/// On Linux without `CONFIG_PROC_CHILDREN`, scans `/proc/*/stat` once to avoid
/// a full scan for every descendant.
#[cfg(target_os = "linux")]
pub fn discover_process_tree(root: Pid) -> crate::Result<ProcessTree> {
    let root = root.as_raw();
    match process_tree_via_proc_children(root)? {
        Some(tree) => Ok(tree),
        None => process_tree_via_stat(root),
    }
}

#[cfg(target_os = "linux")]
fn process_tree_via_proc_children(root: i32) -> crate::Result<Option<ProcessTree>> {
    let entries = std::fs::read_dir(proc_pid_path(root).join("task"))?;
    let Some(children) = discover_children_via_proc_children(entries)? else {
        return Ok(None);
    };
    Ok(Some(build_process_tree(root, children, |pid| {
        // CONFIG_PROC_CHILDREN is kernel-wide. A PID missing here exited after
        // the root was inspected, so it contributes no children.
        Ok(read_children_fast(pid)?.unwrap_or_default())
    })?))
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
fn process_tree_via_stat(root: i32) -> crate::Result<ProcessTree> {
    let mut children_of = HashMap::<i32, Vec<i32>>::new();
    for (pid, parent_pid) in process_parents()? {
        children_of.entry(parent_pid).or_default().push(pid);
    }
    let children = children_of.remove(&root).unwrap_or_default();
    build_process_tree(root, children, |pid| {
        Ok(children_of.remove(&pid).unwrap_or_default())
    })
}

/// Take a snapshot of the process tree below `root`.
#[cfg(target_os = "macos")]
pub fn discover_process_tree(root: Pid) -> crate::Result<ProcessTree> {
    let root = root.as_raw();
    let children = list_child_pids(root)?;
    build_process_tree(root, children, |pid| match list_child_pids(pid) {
        Ok(children) => Ok(children),
        Err(crate::Error::ProcessNotFound { .. }) => Ok(Vec::new()),
        Err(error) => Err(error),
    })
}

fn build_process_tree(
    root: i32,
    root_children: Vec<i32>,
    mut children_of: impl FnMut(i32) -> crate::Result<Vec<i32>>,
) -> crate::Result<ProcessTree> {
    let mut tree = ProcessTree {
        root: Pid::from_raw(root),
        children: HashMap::new(),
    };
    let mut visited = HashSet::from([root]);
    let mut pending = vec![(root, root_children)];
    while let Some((parent, mut children)) = pending.pop() {
        // Mark a PID on first sight to make malformed cycles and duplicates harmless.
        sort_dedup_children(&mut children);
        children.retain(|pid| visited.insert(*pid));
        for &child in children.iter().rev() {
            pending.push((child, children_of(child)?));
        }
        if !children.is_empty() {
            tree.children.insert(
                Pid::from_raw(parent),
                children.into_iter().map(Pid::from_raw).collect(),
            );
        }
    }
    Ok(tree)
}

/// Discover all transitive descendants of `root`.
pub fn discover_all_descendants(root: Pid) -> crate::Result<Vec<Pid>> {
    Ok(flatten_process_tree(discover_process_tree(root)?))
}

fn flatten_process_tree(mut tree: ProcessTree) -> Vec<Pid> {
    let mut descendants = Vec::new();
    let mut pending = tree.children.remove(&tree.root).unwrap_or_default();
    // Reverse each sorted child list so the stack emits a stable depth-first order.
    pending.reverse();

    while let Some(pid) = pending.pop() {
        descendants.push(pid);
        if let Some(children) = tree.children.remove(&pid) {
            pending.extend(children.into_iter().rev());
        }
    }

    descendants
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

    // SAFETY: a null buffer with size zero asks libproc for the required capacity.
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
    // SAFETY: `buffer` is writable for `buf_size` bytes.
    let n = unsafe { proc_listchildpids(ppid, buffer.as_mut_ptr(), buf_size) };

    if n < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    if n == 0 {
        return Ok(Vec::new());
    }

    buffer.truncate(buffer.len().min(n as usize));
    buffer.retain(|pid| *pid > 0);
    Ok(buffer)
}

#[cfg(target_os = "macos")]
#[inline]
fn pid_exists(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal zero checks the PID without delivering a signal.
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
/// own a thread. Callers drive the polling cadence.
///
/// Seen PIDs use `Vec` (linear scan): bounded by `MAX_CHILD_PROFILERS`
/// (100), where hashing overhead exceeds the scan cost.
///
/// Exited PIDs leave the seen set and can be reported again after PID reuse.
pub struct ChildProcessMonitor {
    root_pid: Pid,
    seen_pids: Vec<Pid>,
}

impl ChildProcessMonitor {
    #[must_use]
    pub fn new(root_pid: Pid) -> Self {
        Self {
            root_pid,
            seen_pids: Vec::new(),
        }
    }

    #[inline]
    fn at_capacity(&self) -> bool {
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

        // WHEN
        // THEN
        for (input, pid, expected) in cases {
            assert_eq!(subprocess_output_path(input, Pid::from_raw(pid)), expected);
        }
    }

    #[test]
    fn monitor_poll_reports_nonexistent_pid() {
        // GIVEN
        let mut monitor = ChildProcessMonitor::new(Pid::from_raw(999_999_999));

        // WHEN
        assert!(monitor.poll().is_err());

        // THEN
        assert!(monitor.seen_pids.is_empty());
    }

    #[test]
    fn monitor_poll_stops_when_at_capacity() -> crate::Result<()> {
        // GIVEN
        let mut monitor = ChildProcessMonitor::new(Pid::from_raw(999_999_999));
        let self_pid = Pid::from_raw(std::process::id() as i32);
        for _ in 0..MAX_CHILD_PROFILERS {
            monitor.seen_pids.push(self_pid);
        }

        // WHEN
        // THEN
        assert!(monitor.at_capacity());
        assert!(monitor.poll()?.is_empty());
        Ok(())
    }

    #[test]
    fn monitor_poll_deduplicates_across_calls() -> crate::Result<()> {
        // GIVEN
        let mut monitor = ChildProcessMonitor::new(Pid::from_raw(std::process::id() as i32));

        // WHEN
        let first = monitor.poll()?;
        let count_after_first = monitor.seen_pids.len();
        let second = monitor.poll()?;

        // THEN
        for pid in &second {
            assert!(!first.contains(pid), "PID {pid} reported twice");
        }
        assert!(monitor.seen_pids.len() >= count_after_first);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn parse_parent_pid_from_stat_skips_tricky_comm_names() {
        for comm in ["python", "a) b", "a) S 99 (b", "x\ny", "caf\u{e9})"] {
            let stat = format!("123 ({comm}) S 4242 123 123 0 -1 4194560");
            assert_eq!(parse_parent_pid_from_stat(&stat), Some(4242), "{comm:?}");
        }
        assert_eq!(parse_parent_pid_from_stat("123 (a) S"), None);
        assert_eq!(parse_parent_pid_from_stat("123 (a)"), None);
        assert_eq!(parse_parent_pid_from_stat("invalid"), None);
        // A multi-byte character right after `)` puts the state field off a
        // character boundary; the record is rejected rather than misparsed.
        assert_eq!(parse_parent_pid_from_stat("123 (a)\u{e9} 4242"), None);
    }

    #[test]
    fn discover_children_reports_nonexistent_pid() {
        assert!(discover_children(Pid::from_raw(999_999_999)).is_err());
    }

    #[test]
    fn process_tree_is_sorted_deduplicated_and_cycle_safe() -> crate::Result<()> {
        let mut children =
            HashMap::from([(20, vec![40, 10, 40]), (30, Vec::new()), (40, Vec::new())]);

        let tree = build_process_tree(10, vec![30, 20, 20], |pid| {
            Ok(children.remove(&pid).unwrap_or_default())
        })?;

        assert_eq!(
            tree.children(Pid::from_raw(10)),
            [Pid::from_raw(20), Pid::from_raw(30)]
        );
        assert_eq!(tree.children(Pid::from_raw(20)), [Pid::from_raw(40)]);
        assert_eq!(
            flatten_process_tree(tree),
            [Pid::from_raw(20), Pid::from_raw(40), Pid::from_raw(30)]
        );
        Ok(())
    }
}
