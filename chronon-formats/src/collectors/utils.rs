//! Common utilities for collectors.

use std::fmt::Write as FmtWrite;
use std::io::{self, Read, Write as IoWrite};
use std::path::{Path, PathBuf};

/// 64-bit FNV-1a prime for stack fingerprinting.
pub const FNV_PRIME: u64 = 0x0100_0000_01b3;
/// 64-bit FNV-1a offset basis.
pub const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;

#[inline]
#[must_use]
pub fn basename_start_index(path: &str) -> usize {
    memchr::memrchr(b'/', path.as_bytes()).map_or(0, |i| i + 1)
}

#[inline]
#[must_use]
pub fn escape_json_string(s: &str) -> String {
    let mut result = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => result.push_str("\\\""),
            '\\' => result.push_str("\\\\"),
            '\n' => result.push_str("\\n"),
            '\r' => result.push_str("\\r"),
            '\t' => result.push_str("\\t"),
            c if c.is_control() => {
                let _ = write!(result, "\\u{:04x}", c as u32);
            }
            c => result.push(c),
        }
    }
    result
}

#[inline]
pub fn write_escaped_json(writer: &mut impl IoWrite, s: &str) -> io::Result<()> {
    let bytes = s.as_bytes();
    let mut start = 0usize;

    for (i, &b) in bytes.iter().enumerate() {
        let escape: &[u8] = match b {
            b'"' => br#"\""#,
            b'\\' => br"\\",
            b'\n' => br"\n",
            b'\r' => br"\r",
            b'\t' => br"\t",
            b if b < 0x20 => {
                if start < i {
                    writer.write_all(&bytes[start..i])?;
                }
                writer.write_fmt(format_args!("\\u{:04x}", b))?;
                start = i + 1;
                continue;
            }
            _ => continue,
        };

        if start < i {
            writer.write_all(&bytes[start..i])?;
        }
        writer.write_all(escape)?;
        start = i + 1;
    }

    if start < bytes.len() {
        writer.write_all(&bytes[start..])?;
    }

    Ok(())
}

#[inline]
#[must_use]
pub fn sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut base = path.as_os_str().to_os_string();
    base.push(".");
    base.push(suffix);
    PathBuf::from(base)
}

#[inline]
pub fn remove_file_quiet(path: &Path) {
    let _ = std::fs::remove_file(path);
}

#[inline]
pub fn read_u64_opt(
    reader: &mut impl Read,
    truncated_msg: &'static str,
) -> io::Result<Option<u64>> {
    let mut bytes = [0u8; 8];
    let mut read = 0usize;
    while read < bytes.len() {
        let n = reader.read(&mut bytes[read..])?;
        if n == 0 {
            if read == 0 {
                return Ok(None);
            }
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, truncated_msg));
        }
        read += n;
    }
    Ok(Some(u64::from_le_bytes(bytes)))
}

#[inline]
pub fn read_u64(reader: &mut impl Read) -> io::Result<u64> {
    let mut bytes = [0u8; 8];
    reader.read_exact(&mut bytes)?;
    Ok(u64::from_le_bytes(bytes))
}

#[inline]
pub fn read_u32(reader: &mut impl Read) -> io::Result<u32> {
    let mut bytes = [0u8; 4];
    reader.read_exact(&mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}

#[inline]
pub fn read_i32(reader: &mut impl Read) -> io::Result<i32> {
    let mut bytes = [0u8; 4];
    reader.read_exact(&mut bytes)?;
    Ok(i32::from_le_bytes(bytes))
}

#[inline]
pub fn read_f64(reader: &mut impl Read) -> io::Result<f64> {
    let mut bytes = [0u8; 8];
    reader.read_exact(&mut bytes)?;
    Ok(f64::from_le_bytes(bytes))
}

#[inline]
pub fn read_and_validate_magic(
    reader: &mut impl Read,
    expected: &[u8],
    invalid_msg: &'static str,
) -> io::Result<()> {
    let mut buf = [0u8; 16];
    assert!(
        expected.len() <= buf.len(),
        "spool magic exceeds stack buffer"
    );
    let magic = &mut buf[..expected.len()];
    reader.read_exact(magic)?;
    if magic == expected {
        Ok(())
    } else {
        Err(io::Error::new(io::ErrorKind::InvalidData, invalid_msg))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_basename_start_index() {
        assert_eq!(basename_start_index("/usr/lib/python3.13/lib.so"), 20);
        assert_eq!(basename_start_index("module.so"), 0);
        assert_eq!(basename_start_index("/single/path.so"), 8);
        assert_eq!(basename_start_index(""), 0);
    }

    #[test]
    fn test_escape_json_string_basic() {
        assert_eq!(escape_json_string("hello"), "hello");
        assert_eq!(escape_json_string("hello\"world"), "hello\\\"world");
        assert_eq!(escape_json_string("path\\to\\file"), "path\\\\to\\\\file");
    }

    #[test]
    fn test_escape_json_string_control_chars() {
        assert_eq!(escape_json_string("line1\nline2"), "line1\\nline2");
        assert_eq!(escape_json_string("col1\tcol2"), "col1\\tcol2");
        assert_eq!(escape_json_string("text\rmore"), "text\\rmore");
    }
}
