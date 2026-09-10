//! Perf spool and Python perf-map lifecycle.

use super::*;

fn remove_file_quiet(path: &Path) {
    let _ = std::fs::remove_file(path);
}

/// Remove a perf map only if no process replaced or changed it after capture.
pub(super) fn remove_file_if_unchanged(path: &Path, identity: FileIdentity) {
    if FileIdentity::for_path(path) == Some(identity) {
        remove_file_quiet(path);
    }
}

/// File metadata used to avoid removing a perf map replaced by another process.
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

/// Tracks generated Python perf maps and removes unchanged files after exit.
pub(super) struct PerfMapCleanup {
    spool: Option<PathBuf>,
    processes: FxHashSet<i32>,
    files: FxHashMap<i32, FileIdentity>,
}

impl PerfMapCleanup {
    /// Begin tracking perf maps that may belong to this recording.
    pub(super) fn new(spool: &Path, root_pid: i32) -> Self {
        let mut cleanup = Self {
            spool: Some(spool.to_path_buf()),
            processes: FxHashSet::default(),
            files: FxHashMap::default(),
        };
        cleanup.track_process(root_pid);
        cleanup
    }

    /// Include a process that may have produced a Python perf map.
    pub(super) fn track_process(&mut self, process_id: i32) {
        self.processes.insert(process_id);
    }

    /// Include every process referenced by the spool metadata.
    fn track_spool_metadata(&mut self, reader: &Replay) {
        self.processes
            .extend(reader.processes().map(|pid| pid.get()));
    }

    /// Snapshot tracked perf maps after process discovery is complete.
    pub(super) fn finish_tracking(&mut self) {
        self.spool = None;
        self.capture_files();
    }

    fn capture_files(&mut self) {
        for &process_id in &self.processes {
            let path = crate::python_perf_map_path(process_id);
            if let Some(identity) = FileIdentity::for_path(&path) {
                self.files.insert(process_id, identity);
            }
        }
    }
}

impl Drop for PerfMapCleanup {
    fn drop(&mut self) {
        // An unfinished recording can still name child processes in its spool.
        // Read those IDs before checking which perf maps are safe to remove.
        if let Some(spool) = self.spool.take() {
            if let Ok(reader) = Replay::open(spool) {
                self.track_spool_metadata(&reader);
            }
            self.capture_files();
        }
        for (&process_id, &identity) in &self.files {
            // A live process can still append to its map. Its eventual owner or
            // a later cleanup pass must remove that file.
            let pid = chronon_process::Pid::from_raw(process_id);
            if !matches!(
                chronon_process::state::process_liveness(pid),
                Ok(chronon_process::state::ProcessLiveness::Gone)
            ) {
                continue;
            }
            let path = crate::python_perf_map_path(process_id);
            remove_file_if_unchanged(&path, identity);
        }
    }
}

/// Create a spool writer and the path guard that removes it on drop.
pub(super) fn temporary_spool() -> Result<(tempfile::TempPath, Spool)> {
    let spool = tempfile::NamedTempFile::new()?;
    let (file, path) = spool.into_parts();
    Ok((path, Spool::disposable(file)?))
}
