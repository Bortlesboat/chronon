//! Typed parsing for Linux `/proc/<pid>/maps` entries.

use std::fmt;
use std::ops::Range;
use std::path::Path;

/// Whether a mapping is private or shared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcMapSharing {
    Private,
    Shared,
}

/// Access permissions and sharing mode for a mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcMapPermissions {
    readable: bool,
    writable: bool,
    executable: bool,
    sharing: ProcMapSharing,
}

impl ProcMapPermissions {
    /// Return whether the mapping is readable.
    #[must_use]
    pub fn is_readable(self) -> bool {
        self.readable
    }

    /// Return whether the mapping is writable.
    #[must_use]
    pub fn is_writable(self) -> bool {
        self.writable
    }

    /// Return whether the mapping is executable.
    #[must_use]
    pub fn is_executable(self) -> bool {
        self.executable
    }

    /// Return whether the mapping is private or shared.
    #[must_use]
    pub fn sharing(self) -> ProcMapSharing {
        self.sharing
    }
}

impl fmt::Display for ProcMapPermissions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let read = if self.readable { 'r' } else { '-' };
        let write = if self.writable { 'w' } else { '-' };
        let execute = if self.executable { 'x' } else { '-' };
        let sharing = match self.sharing {
            ProcMapSharing::Private => 'p',
            ProcMapSharing::Shared => 's',
        };
        write!(f, "{read}{write}{execute}{sharing}")
    }
}

/// Linux device identity associated with a file-backed mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcMapDevice {
    pub major: u32,
    pub minor: u32,
}

/// A parsed `/proc/<pid>/maps` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcMapEntry {
    pub address_range: Range<usize>,
    pub permissions: ProcMapPermissions,
    pub file_offset: u64,
    pub device: ProcMapDevice,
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

    /// Return the mapping path as written by the kernel, without a deleted suffix.
    #[must_use]
    pub fn path_text(&self) -> &str {
        &self.path
    }

    /// Consume the entry and return its normalized file path, if any.
    #[must_use]
    pub fn into_path(self) -> Option<std::path::PathBuf> {
        (!self.path.is_empty() && !self.is_special()).then(|| self.path.into())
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
pub struct ProcMapsParseError {
    line: usize,
    #[source]
    source: ProcMapLineParseError,
}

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

pub fn proc_maps_entries(content: &str) -> Result<Vec<ProcMapEntry>, ProcMapsParseError> {
    proc_maps_entries_iter(content).collect()
}

pub(crate) fn proc_maps_entries_iter(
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
    let inode = inode_value
        .parse()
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
    let sharing = match bytes[3] {
        b'p' => ProcMapSharing::Private,
        b's' => ProcMapSharing::Shared,
        _ => return Err(invalid()),
    };
    Ok(ProcMapPermissions {
        readable,
        writable,
        executable,
        sharing,
    })
}

fn parse_device(value: &str) -> Result<ProcMapDevice, ProcMapLineParseError> {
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
    Ok(ProcMapDevice {
        major: parse("device major", major_value)?,
        minor: parse("device minor", minor_value)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_spaces_and_deleted_state() {
        let entry = parse_proc_maps_line(
            "7f1234560000-7f1234570000 r-xp 00001000 08:01 12345 /tmp/a mapped library.so (deleted)",
        )
        .unwrap();

        assert_eq!(entry.address_range, 0x7f1234560000..0x7f1234570000);
        assert_eq!(entry.permissions.to_string(), "r-xp");
        assert_eq!(entry.file_offset, 0x1000);
        assert_eq!(entry.device, ProcMapDevice { major: 8, minor: 1 });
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
