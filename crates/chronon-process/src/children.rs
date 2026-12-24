//! Child process discovery and subprocess tracking.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use nix::unistd::Pid;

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
    process_stats(|pid, stat| Some((pid, parse_parent_pid_from_stat(stat)?)))
}

/// Read `/proc/<pid>/stat` of every process; see `proc_pid_stat(5)`.
/// <https://man7.org/linux/man-pages/man5/proc_pid_stat.5.html>
#[cfg(target_os = "linux")]
fn process_stats<T>(
    mut parse: impl FnMut(i32, &str) -> Option<T>,
) -> crate::Result<impl Iterator<Item = T>> {
    use std::io::Read;
    use std::mem::MaybeUninit;
    use std::os::unix::fs::OpenOptionsExt;

    let directory = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open("/proc")?;
    // Procfs names fit in this buffer. RawDir borrows them instead of
    // allocating a directory entry and an owned filename for each process.
    let mut buffer = [MaybeUninit::uninit(); 8192];
    let mut entries = rustix::fs::RawDir::new(directory, &mut buffer);
    let mut path = std::path::PathBuf::new();
    let mut stat = String::new();
    let mut rows = Vec::new();
    while let Some(entry) = entries.next() {
        let entry = match entry {
            Ok(entry) => entry,
            Err(rustix::io::Errno::INTR) => continue,
            Err(_) => break,
        };
        let Ok(name) = entry.file_name().to_str() else {
            continue;
        };
        let Ok(pid) = name.parse() else {
            continue;
        };
        path.clear();
        path.push("/proc");
        path.push(name);
        path.push("stat");
        stat.clear();
        let Ok(mut file) = std::fs::File::open(&path) else {
            continue;
        };
        if file.read_to_string(&mut stat).is_err() {
            continue;
        }
        if let Some(row) = parse(pid, &stat) {
            rows.push(row);
        }
    }
    Ok(rows.into_iter())
}

/// One row of a system-wide process snapshot.
#[cfg(any(target_os = "linux", target_os = "macos"))]
struct ProcessEntry {
    pid: i32,
    parent: i32,
    group: i32,
    started: u64,
}

#[cfg(target_os = "linux")]
fn process_table() -> crate::Result<impl Iterator<Item = ProcessEntry>> {
    process_stats(parse_process_entry)
}

#[cfg(target_os = "linux")]
fn parse_process_entry(pid: i32, stat: &str) -> Option<ProcessEntry> {
    // The comm field may contain spaces and parentheses: count from its end.
    let after_comm = stat.rfind(')')?;
    let mut fields = stat.get(after_comm + 2..)?.split_whitespace();
    let parent = fields.nth(1)?.parse().ok()?;
    let group = fields.next()?.parse().ok()?;
    let started = fields.nth(16)?.parse().ok()?;
    Some(ProcessEntry {
        pid,
        parent,
        group,
        started,
    })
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

/// Compare a child's address space with its parent's before the first exec.
/// Return `None` if the kernel cannot compare them. A fork worker and a
/// vfork child can have identical maps even though only the latter shares memory.
#[cfg(target_os = "linux")]
pub fn shares_parent_memory(pid: Pid) -> crate::Result<Option<bool>> {
    const PF_FORKNOEXEC: u32 = 0x40;
    const KCMP_VM: libc::c_int = 1;

    let stat = std::fs::read(proc_pid_path(pid.as_raw()).join("stat"))?;
    let Some(fields) = crate::state::proc_stat_fields_after_comm(&stat) else {
        return Err(crate::Error::InvalidData(format!("invalid stat for {pid}")));
    };
    let mut fields = fields.split(|b| b.is_ascii_whitespace());
    let number = |field: &[u8]| std::str::from_utf8(field).ok()?.parse::<u32>().ok();
    let parent = fields.nth(1).and_then(number);
    let flags = fields.nth(4).and_then(number);
    let (Some(parent), Some(flags)) = (parent, flags) else {
        return Err(crate::Error::InvalidData(format!("invalid stat for {pid}")));
    };
    if flags & PF_FORKNOEXEC == 0 {
        return Ok(Some(false));
    }

    // SAFETY: KCMP_VM takes integer arguments and ignores both indices.
    match unsafe { libc::syscall(libc::SYS_kcmp, pid.as_raw(), parent, KCMP_VM, 0, 0) } {
        -1 => {
            let error = std::io::Error::last_os_error();
            match error.raw_os_error() {
                Some(libc::ENOSYS | libc::EPERM | libc::EACCES) => Ok(None),
                _ => Err(error.into()),
            }
        }
        result => Ok(Some(result == 0)),
    }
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

/// Snapshot every process via `sysctl(KERN_PROC_ALL)`; see `sysctl(3)`.
///
/// Unlike `proc_pidinfo`, this also reports zombies, which is how a child
/// that exited before Chronon could attach is still noticed.
#[cfg(target_os = "macos")]
fn process_table() -> crate::Result<impl Iterator<Item = ProcessEntry>> {
    // Layout of `struct kinfo_proc` in `<sys/sysctl.h>`, which libc does not
    // define. It is the same on arm64 and x86-64.
    const RECORD_SIZE: usize = 648;
    const STARTED_SECONDS: usize = 0;
    const STARTED_MICROSECONDS: usize = 8;
    const PID: usize = 40;
    const PARENT: usize = 560;
    const GROUP: usize = 564;

    let mut name = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_ALL];
    let mut read_into = |buffer: &mut [u8]| {
        let mut size = buffer.len();
        let data = if buffer.is_empty() {
            std::ptr::null_mut()
        } else {
            buffer.as_mut_ptr().cast()
        };
        // SAFETY: `name` holds three integers and `data` is null or valid
        // for `size` bytes of writes.
        let rc = unsafe {
            libc::sysctl(
                name.as_mut_ptr(),
                3,
                data,
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc == 0 {
            Ok(size)
        } else {
            Err(std::io::Error::last_os_error())
        }
    };
    // Processes can start between the two calls: leave room for them.
    let mut buffer = vec![0u8; read_into(&mut [])? + 64 * RECORD_SIZE];
    let size = read_into(&mut buffer)?;
    buffer.truncate(size);

    let int_at = |record: &[u8; RECORD_SIZE], offset: usize| {
        i32::from_ne_bytes(std::array::from_fn(|index| record[offset + index]))
    };
    let entries: Vec<ProcessEntry> = buffer
        .as_chunks::<RECORD_SIZE>()
        .0
        .iter()
        .map(|record| {
            let seconds =
                i64::from_ne_bytes(std::array::from_fn(|index| record[STARTED_SECONDS + index]));
            ProcessEntry {
                pid: int_at(record, PID),
                parent: int_at(record, PARENT),
                group: int_at(record, GROUP),
                started: seconds.unsigned_abs() * 1_000_000
                    + u64::from(int_at(record, STARTED_MICROSECONDS).unsigned_abs()),
            }
        })
        .collect();
    Ok(entries.into_iter())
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

/// Tracks new processes below a root PID via periodic polling.
///
/// Each [`poll`](Self::poll) returns only newly discovered PIDs.  Does not
/// own a thread. Callers drive the polling cadence.
///
/// Discovery is transitive, so a descendant is reported no matter what sits
/// between it and the root. A descendant whose parent exited before any poll
/// saw it has no parent link left to follow: it is recognised by the process
/// group it inherited from the tree.
pub struct ChildProcessMonitor {
    root_pid: Pid,
    known_pids: HashSet<i32>,
}

impl ChildProcessMonitor {
    #[must_use]
    pub fn new(root_pid: Pid) -> Self {
        Self {
            root_pid,
            known_pids: HashSet::new(),
        }
    }

    /// Returns only *newly discovered* PIDs since the last call.
    pub fn poll(&mut self) -> crate::Result<Vec<Pid>> {
        let table = process_table()?.map(|process| (process.pid, process));
        let mut new_pids = self.discover(&table.collect(), std::process::id().cast_signed())?;
        new_pids.sort_unstable();
        Ok(new_pids.into_iter().map(Pid::from_raw).collect())
    }

    fn discover(
        &mut self,
        table: &HashMap<i32, ProcessEntry>,
        this: i32,
    ) -> crate::Result<Vec<i32>> {
        let root = table
            .get(&self.root_pid.as_raw())
            .ok_or(crate::Error::ProcessNotFound {
                pid: self.root_pid.as_raw(),
            })?;
        self.known_pids.retain(|pid| table.contains_key(pid));

        // An orphan is handed to init or, on Linux, to a subreaper above the
        // dead parent: nothing else can become the parent of a descendant.
        let mut adopters = HashSet::from([1]);
        let mut ancestor = root.parent;
        while cfg!(target_os = "linux") && adopters.insert(ancestor) {
            ancestor = table.get(&ancestor).map_or(1, |process| process.parent);
        }
        adopters.remove(&this);

        let mut groups: HashSet<i32> = table
            .values()
            .filter(|process| process.pid == root.pid || self.known_pids.contains(&process.pid))
            .map(|process| process.group)
            .collect();
        let mut new_pids = Vec::new();
        loop {
            let previous_count = new_pids.len();
            for process in table.values() {
                if process.pid == this
                    || process.pid == root.pid
                    || self.known_pids.contains(&process.pid)
                {
                    continue;
                }
                let parent_in_tree =
                    process.parent == root.pid || self.known_pids.contains(&process.parent);
                let orphan_in_group = groups.contains(&process.group)
                    && adopters.contains(&process.parent)
                    // A descendant cannot be older than the root. Linux
                    // start times tick at 10 ms, so the PID breaks ties.
                    && (process.started, process.pid) > (root.started, root.pid);
                if parent_in_tree || orphan_in_group {
                    self.known_pids.insert(process.pid);
                    groups.insert(process.group);
                    new_pids.push(process.pid);
                }
            }
            if new_pids.len() == previous_count {
                return Ok(new_pids);
            }
        }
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
        let mut monitor = ChildProcessMonitor::new(Pid::from_raw(999_999_999));
        assert!(matches!(
            monitor.poll(),
            Err(crate::Error::ProcessNotFound { pid: 999_999_999 })
        ));
    }

    const INIT: i32 = 1;
    const SHELL: i32 = 50;
    const CHRONON: i32 = 90;
    const ROOT: i32 = 100;

    /// `(pid, parent, group, started)`
    type Row = (i32, i32, i32, u64);

    /// Rows are added to a shell that runs the profiler, which runs the root
    /// in its own process group.
    fn discover(monitor: &mut ChildProcessMonitor, rows: &[Row]) -> Vec<i32> {
        let fixed = [
            (INIT, 0, INIT, 0),
            (SHELL, INIT, SHELL, 1),
            (CHRONON, SHELL, ROOT, 4),
            (ROOT, CHRONON, ROOT, 5),
        ];
        let table = fixed
            .iter()
            .chain(rows)
            .map(|&(pid, parent, group, started)| {
                let entry = ProcessEntry {
                    pid,
                    parent,
                    group,
                    started,
                };
                (pid, entry)
            });
        let mut found = monitor.discover(&table.collect(), CHRONON).unwrap();
        found.sort_unstable();
        found
    }

    fn discover_once(rows: &[Row]) -> Vec<i32> {
        discover(&mut ChildProcessMonitor::new(Pid::from_raw(ROOT)), rows)
    }

    #[test]
    fn monitor_excludes_profiler_launched_by_target() {
        assert_eq!(
            discover_once(&[
                (ROOT, SHELL, ROOT, 5),
                (CHRONON, ROOT, ROOT, 6),
                (101, ROOT, ROOT, 7),
                (102, CHRONON, ROOT, 8),
                (103, 102, ROOT, 9),
            ]),
            [101]
        );
    }

    #[test]
    fn monitor_follows_descendants_through_any_parent() {
        assert_eq!(
            discover_once(&[(101, ROOT, ROOT, 6), (102, 101, 102, 7)]),
            [101, 102]
        );
    }

    #[test]
    fn monitor_claims_orphan_in_the_tree_group_with_its_children() {
        assert_eq!(
            discover_once(&[(101, INIT, ROOT, 6), (102, 101, 102, 7)]),
            [101, 102]
        );
    }

    #[test]
    fn monitor_follows_orphans_in_groups_discovered_during_the_poll() {
        let mut monitor = ChildProcessMonitor::new(Pid::from_raw(ROOT));
        let rows = [
            (101, ROOT, 101, 6),
            (102, INIT, 101, 7),
            (103, 102, 103, 8),
            (104, INIT, 103, 9),
        ];

        assert_eq!(discover(&mut monitor, &rows), [101, 102, 103, 104]);
        assert!(discover(&mut monitor, &rows).is_empty());
    }

    #[test]
    fn monitor_ignores_processes_outside_the_tree() {
        let cases: [(&str, &[Row]); 4] = [
            ("orphan in another group", &[(101, INIT, 101, 6)]),
            (
                "group member older than the root",
                &[(60, INIT, ROOT, 2), (99, INIT, ROOT, 5)],
            ),
            (
                "group member started by an unrelated process",
                &[(70, INIT, 70, 3), (101, 70, ROOT, 6)],
            ),
            ("the profiler's own child", &[(101, CHRONON, ROOT, 6)]),
        ];
        for (case, rows) in cases {
            assert!(discover_once(rows).is_empty(), "{case}");
        }
    }

    #[test]
    fn monitor_keeps_following_a_known_process_after_it_is_reparented() {
        // GIVEN a child that was seen while its parent was alive
        let mut monitor = ChildProcessMonitor::new(Pid::from_raw(ROOT));
        assert_eq!(discover(&mut monitor, &[(101, ROOT, 101, 6)]), [101]);

        // WHEN it is reparented and starts a child of its own
        let found = discover(&mut monitor, &[(101, INIT, 101, 6), (102, 101, 101, 8)]);

        // THEN
        assert_eq!(found, [102]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn process_entry_parses_stat_with_spaces_in_comm() {
        // GIVEN
        let stat = "42 (a b) c) S 7 9 9 0 -1 4194304 1 0 0 0 0 0 0 0 20 0 1 0 12345 0 0";

        // WHEN
        let entry = parse_process_entry(42, stat).unwrap();

        // THEN
        assert_eq!((entry.parent, entry.group, entry.started), (7, 9, 12345));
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
