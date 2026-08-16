//! Perf spool and Python perf-map lifecycle.

use super::*;

fn remove_file_quiet(path: &Path) {
    let _ = std::fs::remove_file(path);
}

pub(super) fn remove_file_if_unchanged(path: &Path, identity: FileIdentity) {
    if FileIdentity::for_path(path) == Some(identity) {
        remove_file_quiet(path);
    }
}

pub(super) struct SpoolCleanup {
    path: PathBuf,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct FileIdentity {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl FileIdentity {
    pub(super) fn for_path(path: &Path) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;

        let metadata = std::fs::symlink_metadata(path).ok()?;
        if !metadata.file_type().is_file() {
            return None;
        }
        Some(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.size(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }
}

#[derive(Default)]
pub(super) struct PerfMapCleanup {
    spool: Option<PathBuf>,
    processes: FxHashSet<i32>,
    files: FxHashMap<PathBuf, FileIdentity>,
}

impl PerfMapCleanup {
    pub(super) fn new(spool: &Path, root_pid: i32) -> Self {
        let mut cleanup = Self {
            spool: Some(spool.to_path_buf()),
            processes: FxHashSet::default(),
            files: FxHashMap::default(),
        };
        cleanup.track_process(root_pid);
        cleanup
    }

    pub(super) fn track_path(&mut self, path: PathBuf) {
        if let std::collections::hash_map::Entry::Vacant(entry) = self.files.entry(path) {
            if let Some(identity) = FileIdentity::for_path(entry.key()) {
                entry.insert(identity);
            }
        }
    }

    pub(super) fn track_process(&mut self, process_id: i32) {
        self.processes.insert(process_id);
        self.track_path(crate::python_perf_map_path(process_id));
    }

    pub(super) fn track_replay_reader(&mut self, reader: &PerfSpoolReplayReader) {
        self.spool = None;
        // Short-lived descendants do not always leave a Python-runtime record.
        for module in reader.modules() {
            self.track_process(module.process_id);
        }
        for sample in reader.samples() {
            self.track_process(sample.process_id);
        }
    }
}

impl Drop for PerfMapCleanup {
    fn drop(&mut self) {
        if let Some(spool) = self.spool.take() {
            if let Ok(reader) = PerfSpoolReplayReader::open(spool) {
                self.track_replay_reader(&reader);
            }
        }
        for process_id in self.processes.iter().copied().collect::<Vec<_>>() {
            self.track_path(crate::python_perf_map_path(process_id));
        }
        for process_id in &self.processes {
            let pid = chronon_process::Pid::from_raw(*process_id);
            if !matches!(
                chronon_process::state::process_liveness(pid),
                Ok(chronon_process::state::ProcessLiveness::Gone)
            ) {
                continue;
            }
            let path = crate::python_perf_map_path(*process_id);
            let Some(identity) = self.files.get(&path) else {
                continue;
            };
            remove_file_if_unchanged(&path, *identity);
        }
    }
}

impl SpoolCleanup {
    pub(super) fn new(path: PathBuf) -> Self {
        remove_file_quiet(&path);
        reap_abandoned_spools(&path);
        Self { path }
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}

/// Delete spools left behind by runs that died before their `Drop` ran.
///
/// The spool name carries the recorder's pid so concurrent runs sharing one
/// `--output` do not collide, which also means a killed run's spool is no
/// longer overwritten by the next one. Perf spools can be large, so sweep the
/// siblings whose owning process is gone.
fn reap_abandoned_spools(spool_path: &Path) {
    let (Some(dir), Some(name)) = (spool_path.parent(), spool_path.file_name()) else {
        return;
    };
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    // Abandoned siblings share this run's spool name except for the pid, so
    // recover the prefix by stripping our own tail rather than re-parsing the
    // naming scheme.
    let own_tail = spool_name_tail(std::process::id());
    let Some(prefix) = name.to_str().and_then(|name| name.strip_suffix(&own_tail)) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(pid) = file_name
            .to_str()
            .and_then(|name| name.strip_prefix(prefix))
            .and_then(spool_owner_pid)
        else {
            continue;
        };
        if should_reap_spool(spool_owner_liveness(pid)) {
            remove_file_quiet(&entry.path());
        }
    }
}

pub(super) fn spool_owner_liveness(pid: u32) -> Option<chronon_process::state::ProcessLiveness> {
    let pid = i32::try_from(pid).ok()?;
    chronon_process::state::process_liveness(chronon_process::Pid::from_raw(pid)).ok()
}

pub(super) fn should_reap_spool(liveness: Option<chronon_process::state::ProcessLiveness>) -> bool {
    liveness == Some(chronon_process::state::ProcessLiveness::Gone)
}

impl Drop for SpoolCleanup {
    fn drop(&mut self) {
        remove_file_quiet(&self.path);
    }
}
