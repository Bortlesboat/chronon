//! Common utilities for collectors.

use std::fmt::Write;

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
