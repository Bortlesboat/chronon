//! Typed parsing for Linux `/proc/<pid>/maps` entries.

use std::fs::{File, OpenOptions};
use std::io;
use std::ops::Range;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

/// Open a regular file with absolute symlinks resolved inside the target root.
pub fn open_in_root(root: &Path, path: &Path) -> io::Result<File> {
    use rustix::fs::{openat2, Mode, OFlags, ResolveFlags};
    let root = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY)
        .open(root)?;
    let pinned = openat2(
        &root,
        path,
        OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::IN_ROOT | ResolveFlags::NO_MAGICLINKS,
    )?;
    read_regular(File::from(pinned))
}

/// Open a regular file without first reading a device or blocking on a FIFO.
pub fn open_regular(path: &Path) -> io::Result<File> {
    read_regular(
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH)
            .open(path)?,
    )
}

/// Whether target paths use the reader's root and mount namespace.
pub fn shares_filesystem(pid: i32) -> bool {
    let same_file = |suffix: &str, reader: &str| {
        std::fs::metadata(format!("/proc/{pid}/{suffix}"))
            .ok()
            .zip(std::fs::metadata(reader).ok())
            .is_some_and(|(target, reader)| {
                (target.dev(), target.ino()) == (reader.dev(), reader.ino())
            })
    };
    same_file("root", "/") && same_file("ns/mnt", "/proc/self/ns/mnt")
}

fn read_regular(pinned: File) -> io::Result<File> {
    // Inspect the inode before a read-open can block on a FIFO or invoke a device.
    if !pinned.metadata()?.is_file() {
        return Err(io::Error::from(io::ErrorKind::InvalidData));
    }
    File::open(format!("/proc/self/fd/{}", pinned.as_raw_fd()))
}

/// Resolve a mapped image without accepting a same-named replacement or host file.
pub fn open_mapped_file(
    pid: i32,
    path: &Path,
    range: Range<u64>,
    identity: (u64, u64),
) -> io::Result<File> {
    let root = std::path::PathBuf::from(format!("/proc/{pid}/root"));
    let map_file = std::path::PathBuf::from(format!(
        "/proc/{pid}/map_files/{:x}-{:x}",
        range.start, range.end
    ));
    let rooted = root.join(path.strip_prefix("/").unwrap_or(path));
    let mut error = io::Error::from(io::ErrorKind::NotFound);
    for candidate in [&map_file, &rooted, path] {
        let file = if candidate == rooted {
            open_in_root(&root, path).or_else(|error| match error.raw_os_error() {
                Some(libc::ENOSYS | libc::EPERM) => open_regular(candidate),
                _ => Err(error),
            })
        } else {
            open_regular(candidate)
        };
        let verified = file.and_then(|file| {
            let metadata = file.metadata()?;
            if (metadata.dev(), metadata.ino()) != identity {
                return Err(io::Error::from(io::ErrorKind::NotFound));
            }
            Ok(file)
        });
        match verified {
            Ok(file) => return Ok(file),
            Err(failure) => error = failure,
        }
    }
    Err(error)
}

/// Access permissions for a mapping.
pub struct ProcMapPermissions {
    readable: bool,
    writable: bool,
    executable: bool,
}

impl ProcMapPermissions {
    /// Return whether the mapping is readable.
    #[must_use]
    pub fn is_readable(&self) -> bool {
        self.readable
    }

    /// Return whether the mapping is writable.
    #[must_use]
    pub fn is_writable(&self) -> bool {
        self.writable
    }

    /// Return whether the mapping is executable.
    #[must_use]
    pub fn is_executable(&self) -> bool {
        self.executable
    }
}

/// A parsed `/proc/<pid>/maps` entry.
pub struct ProcMapEntry {
    /// Half-open runtime address range.
    pub address_range: Range<usize>,
    /// Read, write, and execute bits from the mapping record.
    pub permissions: ProcMapPermissions,
    /// Offset of the mapping start in its backing file.
    pub file_offset: u64,
    /// Device number of the backing file.
    pub device: u64,
    /// Inode number of the backing file.
    pub inode: u64,
    path: String,
    deleted: bool,
}

impl ProcMapEntry {
    /// Return the normalized file path for a file-backed mapping.
    ///
    /// Anonymous and kernel-special mappings do not have file paths. The
    /// kernel's ` (deleted)` suffix is represented by [`Self::is_deleted`]
    /// instead of being included in this path.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        (!self.path.is_empty() && !self.is_special()).then(|| Path::new(&self.path))
    }

    /// Consume the entry and return its normalized file path, if any.
    #[must_use]
    pub fn into_path(self) -> Option<std::path::PathBuf> {
        (!self.path.is_empty() && !self.is_special()).then(|| self.path.into())
    }

    /// Return the mapping name as recorded, without the ` (deleted)` suffix.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.path
    }

    /// Return whether the kernel marked the mapped file as deleted.
    #[must_use]
    pub fn is_deleted(&self) -> bool {
        self.deleted
    }

    /// Return whether this is a kernel-special mapping such as `[heap]`.
    #[must_use]
    pub fn is_special(&self) -> bool {
        self.path.starts_with('[') && self.path.ends_with(']')
    }
}

#[derive(Debug, thiserror::Error)]
#[error("invalid /proc maps line {line}: {source}")]
/// Parse error with a one-based input line number.
pub struct ProcMapsParseError {
    line: usize,
    #[source]
    source: ProcMapLineParseError,
}

/// Reason one `/proc/PID/maps` line could not be parsed.
#[derive(Debug, thiserror::Error)]
pub enum ProcMapLineParseError {
    #[error("missing {0}")]
    MissingField(&'static str),
    #[error("invalid address range {0:?}")]
    InvalidAddressRange(String),
    #[error("invalid permissions {0:?}")]
    InvalidPermissions(String),
    #[error("invalid hexadecimal {field} {value:?}")]
    InvalidHex {
        field: &'static str,
        value: String,
        #[source]
        source: std::num::ParseIntError,
    },
    #[error("invalid decimal {field} {value:?}")]
    InvalidDecimal {
        field: &'static str,
        value: String,
        #[source]
        source: std::num::ParseIntError,
    },
    #[error("invalid device {0:?}")]
    InvalidDevice(String),
}

/// Parses every line and fails if any line is invalid.
pub fn proc_maps_entries(content: &str) -> Result<Vec<ProcMapEntry>, ProcMapsParseError> {
    proc_maps_entries_iter(content).collect()
}

/// Returns one parse result per input line, with one-based line numbers in errors.
pub fn proc_maps_entries_iter(
    content: &str,
) -> impl Iterator<Item = Result<ProcMapEntry, ProcMapsParseError>> + '_ {
    content.lines().enumerate().map(|(line, value)| {
        parse_proc_maps_line(value).map_err(|source| ProcMapsParseError {
            line: line + 1,
            source,
        })
    })
}

/// Parse one `/proc/<pid>/maps` line.
/// Parses one mapping while preserving spaces in its optional path.
pub fn parse_proc_maps_line(line: &str) -> Result<ProcMapEntry, ProcMapLineParseError> {
    let mut rest = line;
    let address_range = take_field(&mut rest, "address range")?;
    let permissions = parse_permissions(take_field(&mut rest, "permissions")?)?;
    let file_offset_value = take_field(&mut rest, "file offset")?;
    let file_offset = u64::from_str_radix(file_offset_value, 16).map_err(|source| {
        ProcMapLineParseError::InvalidHex {
            field: "file offset",
            value: file_offset_value.to_owned(),
            source,
        }
    })?;
    let device = parse_device(take_field(&mut rest, "device")?)?;
    let inode_value = take_field(&mut rest, "inode")?;
    let inode =
        inode_value
            .parse::<u64>()
            .map_err(|source| ProcMapLineParseError::InvalidDecimal {
                field: "inode",
                value: inode_value.to_owned(),
                source,
            })?;
    let path = rest.trim_start();

    let (start_value, end_value) = address_range
        .split_once('-')
        .ok_or_else(|| ProcMapLineParseError::InvalidAddressRange(address_range.to_owned()))?;
    let start = usize::from_str_radix(start_value, 16).map_err(|source| {
        ProcMapLineParseError::InvalidHex {
            field: "range start",
            value: start_value.to_owned(),
            source,
        }
    })?;
    let end = usize::from_str_radix(end_value, 16).map_err(|source| {
        ProcMapLineParseError::InvalidHex {
            field: "range end",
            value: end_value.to_owned(),
            source,
        }
    })?;
    if start >= end {
        return Err(ProcMapLineParseError::InvalidAddressRange(
            address_range.to_owned(),
        ));
    }

    let (path, deleted) = match path.strip_suffix(" (deleted)") {
        Some(path) => (path.to_string(), true),
        None => (path.to_string(), false),
    };

    Ok(ProcMapEntry {
        address_range: start..end,
        permissions,
        file_offset,
        device,
        inode,
        path,
        deleted,
    })
}

fn take_field<'a>(
    rest: &mut &'a str,
    field: &'static str,
) -> Result<&'a str, ProcMapLineParseError> {
    *rest = rest.trim_start();
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    if end == 0 {
        return Err(ProcMapLineParseError::MissingField(field));
    }
    let field = &rest[..end];
    *rest = &rest[end..];
    Ok(field)
}

fn parse_permissions(value: &str) -> Result<ProcMapPermissions, ProcMapLineParseError> {
    let invalid = || ProcMapLineParseError::InvalidPermissions(value.to_owned());
    let bytes: [u8; 4] = value.as_bytes().try_into().map_err(|_| invalid())?;
    let readable = match bytes[0] {
        b'r' => true,
        b'-' => false,
        _ => return Err(invalid()),
    };
    let writable = match bytes[1] {
        b'w' => true,
        b'-' => false,
        _ => return Err(invalid()),
    };
    let executable = match bytes[2] {
        b'x' => true,
        b'-' => false,
        _ => return Err(invalid()),
    };
    match bytes[3] {
        b'p' | b's' => {}
        _ => return Err(invalid()),
    }
    Ok(ProcMapPermissions {
        readable,
        writable,
        executable,
    })
}

fn parse_device(value: &str) -> Result<u64, ProcMapLineParseError> {
    let (major_value, minor_value) = value
        .split_once(':')
        .ok_or_else(|| ProcMapLineParseError::InvalidDevice(value.to_owned()))?;
    let parse = |field, value: &str| {
        u32::from_str_radix(value, 16).map_err(|source| ProcMapLineParseError::InvalidHex {
            field,
            value: value.to_owned(),
            source,
        })
    };
    Ok(libc::makedev(
        parse("device major", major_value)?,
        parse("device minor", minor_value)?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_files_preserve_root_and_mapping_identity() {
        use std::io::Read;
        let root = tempfile::tempdir().unwrap();
        let image = root.path().join("image");
        std::fs::write(&image, b"target bytes").unwrap();
        std::os::unix::fs::symlink("/image", root.path().join("alias")).unwrap();
        let mut contents = String::new();
        open_in_root(root.path(), Path::new("/alias"))
            .unwrap()
            .read_to_string(&mut contents)
            .unwrap();
        assert_eq!(contents, "target bytes");
        assert!(open_in_root(Path::new("/"), Path::new("/dev/zero")).is_err());
        let metadata = image.metadata().unwrap();
        let identity = (metadata.dev(), metadata.ino());
        let pid = std::process::id() as i32;
        assert!(open_mapped_file(pid, &image, 0..1, identity).is_ok());
        std::fs::rename(&image, root.path().join("old")).unwrap();
        std::fs::write(&image, b"replacement").unwrap();
        assert!(open_mapped_file(pid, &image, 0..1, identity).is_err());
    }

    #[test]
    fn preserves_spaces_and_deleted_state() {
        let entry = parse_proc_maps_line(
            "7f1234560000-7f1234570000 r-xp 00001000 08:01 12345 /tmp/a mapped library.so (deleted)",
        )
        .unwrap();

        assert_eq!(entry.address_range, 0x7f1234560000..0x7f1234570000);
        assert!(entry.permissions.is_readable());
        assert!(!entry.permissions.is_writable());
        assert!(entry.permissions.is_executable());
        assert_eq!(entry.file_offset, 0x1000);
        assert_eq!(entry.device, libc::makedev(8, 1));
        assert_eq!(entry.inode, 12345);
        assert_eq!(entry.path(), Some(Path::new("/tmp/a mapped library.so")));
        assert!(entry.is_deleted());
    }

    #[test]
    fn parses_anonymous_and_special_mappings() {
        let Ok(entries) = proc_maps_entries(
            "1000-2000 rw-p 00000000 00:00 0\n2000-3000 r--p 00000000 00:00 0 [heap]\n",
        ) else {
            panic!("valid process mappings were rejected");
        };
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].path(), None);
        assert!(entries[1].is_special());
    }

    #[test]
    fn parses_multiple_entries_in_order() {
        let entries = proc_maps_entries(
            "560000000000-560000001000 r--p 00000000 08:01 1234 /usr/bin/python3\n\
             560000001000-560000100000 r-xp 00001000 08:01 1234 /usr/bin/python3\n\
             7fffffff0000-7ffffffff000 r-xs 00000000 00:00 0 [vdso]\n",
        )
        .unwrap();

        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].address_range, 0x5600_0000_0000..0x5600_0000_1000);
        assert_eq!(entries[1].file_offset, 0x1000);
        assert!(entries[1].permissions.is_executable());
        assert!(entries[2].is_special());
    }

    #[test]
    fn entry_iterator_does_not_parse_unconsumed_tail() {
        let mut entries =
            proc_maps_entries_iter("1000-2000 r-xp 0 00:00 0 /usr/lib/libpython3.15.so\ninvalid\n");

        assert_eq!(
            entries.next().unwrap().unwrap().path(),
            Some(Path::new("/usr/lib/libpython3.15.so"))
        );
        assert!(entries.next().unwrap().is_err());
    }

    #[test]
    fn rejects_invalid_ranges_and_permissions() {
        assert!(parse_proc_maps_line("2000-1000 r-xp 0 00:00 0 /tmp/x").is_err());
        assert!(parse_proc_maps_line("1000-2000 r-yp 0 00:00 0 /tmp/x").is_err());
    }

    #[test]
    fn rejects_malformed_numeric_fields() {
        assert!(parse_proc_maps_line("1000-2000 r-xp invalid 00:00 0 /tmp/x").is_err());
        assert!(parse_proc_maps_line("1000-2000 r-xp 0 invalid 0 /tmp/x").is_err());
        assert!(parse_proc_maps_line("1000-2000 r-xp 0 00:00 invalid /tmp/x").is_err());
    }
}
