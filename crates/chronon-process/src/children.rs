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

/// Whether a process still runs on its parent's memory.
///
/// A child started with `vfork` or `posix_spawn` does so until it calls `exec`.
/// Until then, its memory shows the parent.
#[cfg(target_os = "linux")]
#[must_use]
pub fn shares_parent_memory(pid: Pid) -> bool {
    // `enum kcmp_type` in linux/kcmp.h
    const KCMP_VM: libc::c_int = 1;

    let pid = pid.as_raw();
    let Some(parent) = std::fs::read_to_string(proc_pid_path(pid).join("stat"))
        .ok()
        .and_then(|stat| parse_parent_pid_from_stat(&stat))
    else {
        return false;
    };
    // SAFETY: kcmp only takes integers.
    let result = unsafe { libc::syscall(libc::SYS_kcmp, pid, parent, KCMP_VM, 0, 0) };
    let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
    match classify_vm_comparison(result, errno) {
        VmComparison::Shared => true,
        VmComparison::Separate => false,
        // kcmp is missing on this kernel (ENOSYS) or blocked by seccomp, as in
        // Docker's default profile (EPERM/EACCES). It cannot answer, so fall
        // back to the observable effects of the share in /proc.
        VmComparison::Unknown => shares_parent_memory_without_kcmp(pid, parent),
    }
}

/// How a process's address space compares with its parent's, per `kcmp`.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum VmComparison {
    /// They share one address space; the child has not called `exec` yet.
    Shared,
    /// They have separate address spaces.
    Separate,
    /// `kcmp` could not answer.
    Unknown,
}

/// Classify a `kcmp(KCMP_VM)` call from its return value and `errno`.
///
/// `kcmp` returns 0 when the address spaces are the same and a positive ordering
/// value when they differ. On failure it returns -1; a missing syscall
/// (`ENOSYS`) or one blocked by seccomp (`EPERM`/`EACCES`, as under Docker's
/// default profile) leaves the comparison undecided rather than proving the
/// memory separate. Any other error keeps the prior behavior of a definite no.
#[cfg(target_os = "linux")]
fn classify_vm_comparison(result: libc::c_long, errno: libc::c_int) -> VmComparison {
    match result {
        0 => VmComparison::Shared,
        r if r > 0 => VmComparison::Separate,
        _ if matches!(errno, libc::ENOSYS | libc::EPERM | libc::EACCES) => VmComparison::Unknown,
        _ => VmComparison::Separate,
    }
}

/// Approximate [`shares_parent_memory`] from `/proc` when `kcmp` is unavailable.
///
/// `kcmp` is the only exact test for a shared address space, so fall back to the
/// two observable effects of `vfork`/`posix_spawn`: the child borrows the
/// parent's memory, and the kernel suspends the parent in an uninterruptible
/// wait until the child `exec`s or exits. An ordinary `fork` worker instead
/// gets its own copy-on-write image and leaves the parent running, yet still
/// shows the parent's memory map until it diverges — so identical maps alone
/// cannot tell the two apart, and the blocked parent is what distinguishes
/// them. Require both signals, and treat anything unreadable as not shared, to
/// match the other error paths here.
#[cfg(target_os = "linux")]
fn shares_parent_memory_without_kcmp(pid: i32, parent: i32) -> bool {
    parent_blocked_for_vfork(parent) && maps_match_parent(pid, parent)
}

/// Whether any thread of `parent` is suspended in the `clone` that started a
/// `vfork`/`posix_spawn` child, where the kernel holds the parent until the
/// child `exec`s or exits.
///
/// A thread qualifies only when it is both in an uninterruptible wait (`/proc`
/// state `D`) and, per `/proc/<tid>/syscall`, inside `clone`/`clone3`. The state
/// alone is not enough: a thread blocked on unrelated disk I/O is also `D`, and
/// counting it could hold back a real `fork` worker whose maps have not yet
/// diverged. Both files read under ordinary Docker procfs permissions (the
/// syscall needs ptrace access to `parent`, which a profiler of it already
/// has); anything unreadable counts as no, matching the other error paths here.
#[cfg(target_os = "linux")]
fn parent_blocked_for_vfork(parent: i32) -> bool {
    let Ok(threads) = std::fs::read_dir(proc_pid_path(parent).join("task")) else {
        return false;
    };
    threads.flatten().any(|thread| {
        let thread = thread.path();
        let state = std::fs::read_to_string(thread.join("stat"))
            .ok()
            .and_then(|stat| parse_state_from_stat(&stat));
        state == Some('D') && thread_waiting_in_clone(&thread)
    })
}

/// Whether the thread directory's `syscall` file reports it suspended in
/// `clone` or `clone3`, the syscall `vfork`/`posix_spawn` enter (`vfork` itself
/// is issued as `clone` with `CLONE_VFORK`). The file's first field is the
/// syscall number, or `running`/`-1` when the thread is not in a syscall.
#[cfg(target_os = "linux")]
fn thread_waiting_in_clone(thread: &Path) -> bool {
    let Ok(syscall) = std::fs::read_to_string(thread.join("syscall")) else {
        return false;
    };
    matches!(
        syscall
            .split_whitespace()
            .next()
            .and_then(|nr| nr.parse::<libc::c_long>().ok()),
        Some(nr) if nr == libc::SYS_clone || nr == libc::SYS_clone3
    )
}

/// The run state from a `/proc/<pid>/stat` line: the single character after the
/// parenthesised comm, e.g. `R`, `S`, or `D`.
#[cfg(target_os = "linux")]
fn parse_state_from_stat(stat: &str) -> Option<char> {
    let after_comm = stat.rfind(')')?;
    stat.get(after_comm + 2..)?.chars().next()
}

/// Whether `pid` and `parent` expose the same `/proc/<pid>/maps`. One of the two
/// signals in [`shares_parent_memory_without_kcmp`]; a read that fails counts as
/// a no, matching the other error paths here.
#[cfg(target_os = "linux")]
fn maps_match_parent(pid: i32, parent: i32) -> bool {
    let maps = |p: i32| std::fs::read_to_string(proc_pid_path(p).join("maps")).ok();
    match (maps(pid), maps(parent)) {
        (Some(child_maps), Some(parent_maps)) => child_maps == parent_maps,
        _ => false,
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

    #[cfg(target_os = "linux")]
    #[test]
    fn classify_vm_comparison_treats_unavailable_kcmp_as_unknown() {
        // Docker's default seccomp profile blocks kcmp (EPERM/EACCES); a kernel
        // without the syscall fails with ENOSYS. None of these prove separate
        // memory, so they are undecided, not a definite "not shared".
        for errno in [libc::EPERM, libc::EACCES, libc::ENOSYS] {
            assert_eq!(classify_vm_comparison(-1, errno), VmComparison::Unknown);
        }
        // A real answer stays definitive.
        assert_eq!(classify_vm_comparison(0, 0), VmComparison::Shared);
        assert_eq!(classify_vm_comparison(1, 0), VmComparison::Separate);
        // Any other failure keeps the prior behavior of a definite no, so a
        // vanished process (ESRCH) is not mistaken for a shared one.
        assert_eq!(
            classify_vm_comparison(-1, libc::ESRCH),
            VmComparison::Separate
        );
    }

    // A `fork` worker that never `exec`s has its own copy-on-write memory and
    // leaves its parent running. The kcmp-free fallback must not mistake it for
    // a `vfork` child on the parent's memory, which would stall or drop its
    // profile. This is the regression a maps-only fallback would cause, so the
    // test shows the worker's map still matches the parent's yet is not shared.
    #[cfg(target_os = "linux")]
    #[test]
    fn fork_worker_is_not_shared_without_kcmp() {
        let mut fds = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0, "pipe failed");
        let [read_fd, write_fd] = fds;

        // Fork an isolated, single-threaded parent so no unrelated thread of the
        // multi-threaded test harness can sit in `D`. It forks a worker that
        // idles without ever exec-ing, then idles itself.
        // SAFETY: the parent and worker call only async-signal-safe functions.
        let parent = unsafe { libc::fork() };
        assert!(parent >= 0, "fork failed");
        if parent == 0 {
            unsafe { libc::close(read_fd) };
            let worker = unsafe { libc::fork() };
            if worker == 0 {
                unsafe {
                    libc::pause();
                    libc::_exit(0);
                }
            }
            unsafe {
                libc::write(
                    write_fd,
                    std::ptr::addr_of!(worker).cast(),
                    std::mem::size_of::<libc::pid_t>(),
                );
                libc::pause();
                libc::_exit(0);
            }
        }
        unsafe { libc::close(write_fd) };
        let mut worker: libc::pid_t = 0;
        let n = unsafe {
            libc::read(
                read_fd,
                std::ptr::addr_of_mut!(worker).cast(),
                std::mem::size_of::<libc::pid_t>(),
            )
        };
        assert_eq!(
            n,
            std::mem::size_of::<libc::pid_t>() as isize,
            "did not receive the worker pid"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));

        // A maps-only check would call this shared; the real fallback does not,
        // because the idle parent is not suspended in a vfork clone.
        assert!(
            maps_match_parent(worker, parent),
            "the worker should start with the parent's memory map"
        );
        assert!(
            !parent_blocked_for_vfork(parent),
            "the idle parent is not waiting on a vfork"
        );
        let shared = shares_parent_memory_without_kcmp(worker, parent);

        // SAFETY: tear down the worker and the parent we forked.
        unsafe {
            libc::kill(worker, libc::SIGKILL);
            libc::kill(parent, libc::SIGKILL);
            libc::waitpid(parent, std::ptr::null_mut(), 0);
            libc::close(read_fd);
        }
        assert!(
            !shared,
            "a fork worker must not look like it shares the parent's memory"
        );
    }

    // The child of this entry point borrows its parent's address space and holds
    // the parent suspended in `clone` until it `exec`s — what `posix_spawn` does.
    // Built with CLONE_VM | CLONE_VFORK so the test can observe the share. It
    // reports its pid, then waits on a release pipe so the test controls the
    // window with no timing race, and only then execs.
    #[cfg(target_os = "linux")]
    extern "C" fn vfork_hold_then_exec(arg: *mut libc::c_void) -> libc::c_int {
        // SAFETY: `arg` points at [notify_write_fd, release_read_fd].
        let fds = unsafe { *(arg as *const [libc::c_int; 2]) };
        let pid = unsafe { libc::getpid() };
        let mut release = 0u8;
        unsafe {
            libc::write(
                fds[0],
                std::ptr::addr_of!(pid).cast(),
                std::mem::size_of::<libc::pid_t>(),
            );
            libc::read(fds[1], std::ptr::addr_of_mut!(release).cast(), 1);
            let argv = [c"true".as_ptr(), std::ptr::null()];
            libc::execve(c"/bin/true".as_ptr(), argv.as_ptr(), std::ptr::null());
            libc::_exit(0);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn vfork_child_is_shared_without_kcmp() {
        let mut notify = [0 as libc::c_int; 2]; // child -> test: its pid
        let mut release = [0 as libc::c_int; 2]; // test -> child: resume to exec
        assert_eq!(unsafe { libc::pipe(notify.as_mut_ptr()) }, 0, "pipe failed");
        assert_eq!(
            unsafe { libc::pipe(release.as_mut_ptr()) },
            0,
            "pipe failed"
        );
        // Allocate before forking so the blocked parent needs no allocator.
        let mut stack = vec![0u8; 1 << 20];
        let stack_top = unsafe { stack.as_mut_ptr().add(stack.len()) }.cast::<libc::c_void>();

        // SAFETY: the forked parent only calls async-signal-safe functions.
        let blocked_parent = unsafe { libc::fork() };
        assert!(blocked_parent >= 0, "fork failed");
        if blocked_parent == 0 {
            let mut child_fds = [notify[1], release[0]];
            unsafe {
                libc::close(notify[0]);
                libc::close(release[1]);
                // CLONE_VFORK suspends this process until the child execs/exits.
                let child = libc::clone(
                    vfork_hold_then_exec,
                    stack_top,
                    libc::CLONE_VM | libc::CLONE_VFORK | libc::SIGCHLD,
                    std::ptr::addr_of_mut!(child_fds).cast(),
                );
                libc::waitpid(child, std::ptr::null_mut(), 0); // reap it, no zombie
                libc::_exit(0);
            }
        }
        unsafe {
            libc::close(notify[1]);
            libc::close(release[0]);
        }
        let mut child: libc::pid_t = 0;
        let n = unsafe {
            libc::read(
                notify[0],
                std::ptr::addr_of_mut!(child).cast(),
                std::mem::size_of::<libc::pid_t>(),
            )
        };
        assert_eq!(
            n,
            std::mem::size_of::<libc::pid_t>() as isize,
            "did not receive the vfork child's pid"
        );

        // The child is parked before exec with the parent suspended in clone.
        let shared = shares_parent_memory_without_kcmp(child, blocked_parent);

        // SAFETY: release the child to exec, then reap the parent.
        unsafe {
            let go = 1u8;
            libc::write(release[1], std::ptr::addr_of!(go).cast(), 1);
            libc::waitpid(blocked_parent, std::ptr::null_mut(), 0);
            libc::close(notify[0]);
            libc::close(release[1]);
        }
        assert!(
            shared,
            "a vfork child on the parent's memory must be detected as shared"
        );
    }
}
