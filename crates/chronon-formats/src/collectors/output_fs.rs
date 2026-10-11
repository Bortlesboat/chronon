//! Atomic output and collector sidecar files.

use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

#[inline]
#[must_use]
/// Append `.` and `suffix` to the complete path, without replacing extensions.
pub fn sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut base = path.as_os_str().to_os_string();
    base.push(".");
    base.push(suffix);
    PathBuf::from(base)
}

static NEXT_TEMPORARY_ID: AtomicU64 = AtomicU64::new(0);

pub(super) fn create_unique_sidecar<T>(
    destination: &Path,
    suffix: &str,
    mut create: impl FnMut(&Path) -> io::Result<T>,
) -> io::Result<(PathBuf, T)> {
    // The caller must use create-new semantics in `create`. A collision only
    // advances the process-local sequence and never replaces an existing path.
    loop {
        let id = NEXT_TEMPORARY_ID.fetch_add(1, Ordering::Relaxed);
        let unique_suffix = format!("{suffix}.{}.{id}", std::process::id());
        let path = sidecar_path(destination, &unique_suffix);
        match create(&path) {
            Ok(value) => return Ok((path, value)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
}

/// Reserve a fresh, uniquely-named file in `parent`. The name is `.{suffix}.{pid}.{id}`.
fn reserve_unique_file(parent: &Path, suffix: &str) -> io::Result<(PathBuf, File)> {
    loop {
        let id = NEXT_TEMPORARY_ID.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!(".{suffix}.{}.{id}", std::process::id()));
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
}

pub(crate) fn write_atomic(
    destination: &Path,
    temporary_suffix: &str,
    capacity: usize,
    write: impl FnOnce(&mut BufWriter<File>) -> io::Result<()>,
) -> io::Result<()> {
    let (cleanup, file) = TemporaryFileGuard::create_file(destination, temporary_suffix)?;
    let mut writer = BufWriter::with_capacity(capacity, file);
    write(&mut writer)?;
    writer.flush()?;
    drop(writer);

    cleanup.persist()
}

/// A file staged at a temporary path that will eventually replace `destination`.
///
/// Deletes the temporary file on drop unless it has been persisted. Streaming
/// collectors write into [`Self::path`] for the whole run and call
/// [`Self::persist`] to promote it onto `destination` once the output is
/// complete. Any early return (an I/O error, a panic, or dropping the collector
/// without finishing) unlinks the temporary instead of leaving a partial file
/// at the destination name.
pub(super) struct TemporaryFileGuard {
    path: PathBuf,
    destination: PathBuf,
    armed: bool,
}

impl TemporaryFileGuard {
    pub(super) fn new(path: PathBuf, destination: PathBuf) -> Self {
        Self {
            path,
            destination,
            armed: true,
        }
    }

    /// Reserve a temporary file beside `destination` and wrap it in a guard.
    pub(super) fn create_file(destination: &Path, suffix: &str) -> io::Result<(Self, File)> {
        let destination = std::path::absolute(destination)?;
        let parent: &Path = destination.parent().unwrap_or_else(|| Path::new("."));
        let (path, file) = reserve_unique_file(parent, suffix)?;
        Ok((Self::new(path, destination), file))
    }

    #[cfg(any(feature = "chrometrace", test))]
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// Rename the temporary file onto its destination, consuming the guard.
    ///
    /// The guard is disarmed only after a successful rename, so a rename failure
    /// drops the still-armed guard: [`Drop`] removes the temporary and any
    /// pre-existing file at the destination survives untouched. Taking `self` by
    /// value makes a double-persist or post-persist use a compile error.
    pub(super) fn persist(mut self) -> io::Result<()> {
        if let Ok(existing) = std::fs::metadata(&self.destination) {
            std::fs::set_permissions(&self.path, existing.permissions())?;
        }
        std::fs::rename(&self.path, &self.destination)?;
        self.armed = false;
        Ok(())
    }
}

impl Drop for TemporaryFileGuard {
    fn drop(&mut self) {
        if self.armed {
            remove_file_quiet(&self.path);
        }
    }
}

#[inline]
pub(super) fn remove_file_quiet(path: &Path) {
    let _ = std::fs::remove_file(path);
}

#[inline]
pub(super) fn stream_file(writer: &mut impl Write, path: &Path) -> io::Result<()> {
    let mut file = std::io::BufReader::new(std::fs::File::open(path)?);
    std::io::copy(&mut file, writer)?;
    Ok(())
}
