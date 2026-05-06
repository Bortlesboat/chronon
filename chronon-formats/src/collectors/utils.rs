//! Common utilities for collectors.

use std::fmt::Write as FmtWrite;
use std::io::{self, Read, Write as IoWrite};
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// Dedup key for frame interners.
///
/// Hashes by string contents (`Rc<str>` derefs to `str` for `Hash` + `Eq`),
/// not by `Rc` pointer identity, so logically-equal frames produced by
/// separate symbolizer invocations collapse to one entry. Native frames
/// deliberately omit the per-PC byte offset: two samples landing on
/// different return addresses inside the same function are one flame node,
/// not siblings.
#[derive(Hash, Eq, PartialEq, Clone)]
pub enum FrameKey {
    Python {
        func: Rc<str>,
        file: Rc<str>,
        line: i32,
        col: i32,
    },
    NativeSymbol {
        name: Rc<str>,
        module: Rc<str>,
        file: Option<Rc<str>>,
        line: i32,
        col: i32,
    },
    NativeAddress {
        pc: u64,
    },
}

/// 64-bit FNV-1a prime for stack fingerprinting.
pub const FNV_PRIME: u64 = 0x0100_0000_01b3;
/// 64-bit FNV-1a offset basis.
pub const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;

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

/// Packs a (process_id, thread_id) pair into a single u128 key for use as
/// a HashMap key in multi-process merged profiles.
///
/// Layout: `[process_id:u32 | thread_id:u64]`
///
/// The intermediate `i32 -> u32` cast on process_id prevents sign-extension
/// that would corrupt the upper 32 bits (where process_id lives).
#[inline]
#[must_use]
pub fn process_thread_key(process_id: i32, thread_id: u64) -> u128 {
    ((process_id as u32 as u128) << 64) | u128::from(thread_id)
}

/// Extract the thread ID (lower 64 bits) from a composite process-thread key.
#[inline]
#[must_use]
pub fn thread_id_from_key(key: u128) -> u64 {
    key as u64
}

#[inline]
pub fn remove_file_quiet(path: &Path) {
    let _ = std::fs::remove_file(path);
}

#[inline]
pub fn stream_file(writer: &mut impl IoWrite, path: &Path) -> io::Result<()> {
    let mut file = std::io::BufReader::new(std::fs::File::open(path)?);
    std::io::copy(&mut file, writer)?;
    Ok(())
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

/// Insert a process display name into the given map, trimming whitespace
/// and skipping empty names.
#[inline]
pub fn insert_process_name<S: std::hash::BuildHasher>(
    map: &mut std::collections::HashMap<i32, String, S>,
    process_id: i32,
    process_name: &str,
) {
    let trimmed = process_name.trim();
    if trimmed.is_empty() {
        return;
    }
    map.insert(process_id, trimmed.to_string());
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn test_process_thread_key_basic() {
        // Normal positive values
        let key = process_thread_key(100, 200);
        assert_eq!(key >> 64, 100); // upper bits = pid
        assert_eq!(thread_id_from_key(key), 200);
    }

    #[test]
    fn test_process_thread_key_zero() {
        let key = process_thread_key(0, 0);
        assert_eq!(key, 0);
    }

    #[test]
    fn test_process_thread_key_no_collision() {
        // Different (pid, tid) pairs must produce different keys
        let k1 = process_thread_key(1, 2);
        let k2 = process_thread_key(2, 1);
        assert_ne!(k1, k2);

        // Same tid, different pid
        let k3 = process_thread_key(100, 1);
        let k4 = process_thread_key(200, 1);
        assert_ne!(k3, k4);
    }

    #[test]
    fn test_process_thread_key_negative_pid() {
        // Negative pid wraps via u32 cast (should not sign-extend)
        let key = process_thread_key(-1, 1);
        // -1i32 as u32 = 0xFFFF_FFFF, so upper bits = 0xFFFF_FFFF
        assert_eq!(key >> 64, 0xFFFF_FFFF);
        assert_eq!(thread_id_from_key(key), 1);
    }

    #[test]
    fn test_process_thread_key_preserves_full_64_bit_thread_id() {
        let thread_id = 0x1_0000_0001;
        let key = process_thread_key(123, thread_id);
        assert_eq!(key >> 64, 123);
        assert_eq!(thread_id_from_key(key), thread_id);
    }

    #[test]
    fn test_insert_process_name_normal() {
        let mut map = std::collections::HashMap::new();
        insert_process_name(&mut map, 1, "python3");
        assert_eq!(map.get(&1).unwrap(), "python3");
    }

    #[test]
    fn test_insert_process_name_trims_whitespace() {
        let mut map = std::collections::HashMap::new();
        insert_process_name(&mut map, 1, "  python3  \n");
        assert_eq!(map.get(&1).unwrap(), "python3");
    }

    #[test]
    fn test_insert_process_name_skips_empty() {
        let mut map = std::collections::HashMap::new();
        insert_process_name(&mut map, 1, "");
        assert!(map.is_empty());
    }

    #[test]
    fn test_insert_process_name_skips_whitespace_only() {
        let mut map = std::collections::HashMap::new();
        insert_process_name(&mut map, 1, "   \t\n  ");
        assert!(map.is_empty());
    }

    #[test]
    fn test_insert_process_name_overwrites() {
        let mut map = std::collections::HashMap::new();
        insert_process_name(&mut map, 1, "old");
        insert_process_name(&mut map, 1, "new");
        assert_eq!(map.get(&1).unwrap(), "new");
    }
}
