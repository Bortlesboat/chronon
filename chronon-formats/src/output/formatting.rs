//! Shared formatting utilities for collapsed stack format.
//!
//! This module provides zero-allocation formatting for flamegraph output.
//! All functions use `itoa` for fast integer formatting.

/// Write a Python frame in collapsed format for flamegraph output.
///
/// Format: "`func_name` (filename:line)" or just "`func_name`" for synthetic frames.
#[inline]
pub fn write_python_frame_collapsed(
    func_name: &str,
    basename: &str,
    lineno: i32,
    is_synthetic: bool,
    buf: &mut String,
) {
    if is_synthetic || basename.is_empty() {
        buf.push_str(func_name);
    } else {
        buf.push_str(func_name);
        buf.push_str(" (");
        buf.push_str(basename);
        buf.push(':');
        buf.push_str(itoa::Buffer::new().format(lineno));
        buf.push(')');
    }
}

/// Write a native frame in collapsed format for flamegraph output.
///
/// Format: "`func_name` [module]" or "`func_name` [module:line]" if line is provided.
#[inline]
pub fn write_native_frame_collapsed(
    func_name: &str,
    module_basename: &str,
    line: Option<i32>,
    buf: &mut String,
) {
    buf.push_str(func_name);
    buf.push_str(" [");
    buf.push_str(module_basename);
    if let Some(line) = line {
        buf.push(':');
        buf.push_str(itoa::Buffer::new().format(line));
    }
    buf.push(']');
}

/// Write an unsymbolized native frame (just the address).
#[inline]
pub fn write_unsymbolized_frame(pc: u64, buf: &mut String) {
    use std::fmt::Write;
    let _ = write!(buf, "<0x{pc:x}>");
}

/// Extract basename from a path (everything after the last '/').
///
/// Uses memchr for fast byte scanning.
#[inline]
#[must_use]
pub fn extract_basename(path: &str) -> &str {
    memchr::memrchr(b'/', path.as_bytes()).map_or(path, |i| &path[i + 1..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_python_frame_collapsed_normal() {
        let mut buf = String::new();
        write_python_frame_collapsed("my_function", "module.py", 42, false, &mut buf);
        assert_eq!(buf, "my_function (module.py:42)");
    }

    #[test]
    fn test_python_frame_collapsed_synthetic() {
        let mut buf = String::new();
        write_python_frame_collapsed("__init__", "module.py", 10, true, &mut buf);
        assert_eq!(buf, "__init__");
    }

    #[test]
    fn test_python_frame_collapsed_negative_line() {
        let mut buf = String::new();
        write_python_frame_collapsed("unknown", "file.py", -1, false, &mut buf);
        assert_eq!(buf, "unknown (file.py:-1)");
    }

    #[test]
    fn test_python_frame_collapsed_special_chars_in_func() {
        let mut buf = String::new();
        write_python_frame_collapsed("<listcomp>", "gen.py", 10, false, &mut buf);
        assert_eq!(buf, "<listcomp> (gen.py:10)");
    }

    #[test]
    fn test_native_frame_collapsed_no_line() {
        let mut buf = String::new();
        write_native_frame_collapsed("malloc", "libc.so.6", None, &mut buf);
        assert_eq!(buf, "malloc [libc.so.6]");
    }

    #[test]
    fn test_native_frame_collapsed_with_line() {
        let mut buf = String::new();
        write_native_frame_collapsed("main", "myapp", Some(42), &mut buf);
        assert_eq!(buf, "main [myapp:42]");
    }

    #[test]
    fn test_unsymbolized_frame_normal() {
        let mut buf = String::new();
        write_unsymbolized_frame(0x7fff_1234_5678, &mut buf);
        assert_eq!(buf, "<0x7fff12345678>");
    }

    #[test]
    fn test_unsymbolized_frame_zero() {
        let mut buf = String::new();
        write_unsymbolized_frame(0, &mut buf);
        assert_eq!(buf, "<0x0>");
    }

    #[test]
    fn test_extract_basename_unix_path() {
        assert_eq!(extract_basename("/home/user/project/main.py"), "main.py");
    }

    #[test]
    fn test_extract_basename_no_slash() {
        assert_eq!(extract_basename("script.py"), "script.py");
    }

    #[test]
    fn test_extract_basename_trailing_slash() {
        assert_eq!(extract_basename("/path/to/dir/"), "");
    }

    #[test]
    fn test_extract_basename_empty() {
        assert_eq!(extract_basename(""), "");
    }

    #[test]
    fn test_extract_basename_just_slash() {
        assert_eq!(extract_basename("/"), "");
    }

    #[test]
    fn test_extract_basename_double_slash() {
        assert_eq!(extract_basename("//file"), "file");
    }

    #[test]
    fn test_extract_basename_unicode() {
        assert_eq!(extract_basename("/путь/到/файл.py"), "файл.py");
    }

    #[test]
    fn test_multiple_frames_accumulate() {
        let mut buf = String::new();
        write_python_frame_collapsed("func1", "a.py", 1, false, &mut buf);
        buf.push(';');
        write_python_frame_collapsed("func2", "b.py", 2, false, &mut buf);
        assert_eq!(buf, "func1 (a.py:1);func2 (b.py:2)");
    }

    #[test]
    fn test_mixed_frame_types() {
        let mut buf = String::new();
        write_python_frame_collapsed("py_func", "mod.py", 10, false, &mut buf);
        buf.push(';');
        write_native_frame_collapsed("c_func", "libfoo.so", Some(20), &mut buf);
        assert_eq!(buf, "py_func (mod.py:10);c_func [libfoo.so:20]");
    }
}
