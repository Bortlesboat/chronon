//! Shared formatting utilities for collapsed stack format.
//!
//! Low-level formatters write into caller-owned buffers. Reader-side folding
//! allocates only the collapsed stack keys retained by its aggregate.

use std::collections::HashMap;
use std::hash::BuildHasher;

use crate::collectors::binary_format::{FrameKind, ResolvedFrame};

#[inline]
fn write_collapsed_component(component: &str, buf: &mut String) {
    if !component
        .as_bytes()
        .iter()
        .any(|b| matches!(b, b'%' | b';' | b'\n' | b'\r'))
    {
        buf.push_str(component);
        return;
    }

    for ch in component.chars() {
        match ch {
            '%' => buf.push_str("%25"),
            ';' => buf.push_str("%3B"),
            '\n' => buf.push_str("%0A"),
            '\r' => buf.push_str("%0D"),
            _ => buf.push(ch),
        }
    }
}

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
        write_collapsed_component(func_name, buf);
    } else {
        write_collapsed_component(func_name, buf);
        buf.push_str(" (");
        write_collapsed_component(basename, buf);
        buf.push(':');
        buf.push_str(itoa::Buffer::new().format(lineno));
        buf.push(')');
    }
}

/// Write a native frame in collapsed format for flamegraph output.
///
/// Format: `func_name [module]` or `func_name [module:line]` if line is provided.
#[inline]
pub fn write_native_frame_collapsed(
    func_name: &str,
    module_basename: &str,
    line: Option<i32>,
    buf: &mut String,
) {
    write_collapsed_component(func_name, buf);
    buf.push_str(" [");
    write_collapsed_component(module_basename, buf);
    if let Some(line) = line {
        buf.push(':');
        buf.push_str(itoa::Buffer::new().format(line));
    }
    buf.push(']');
}

/// Write a resolved stored frame with caller-selected labels.
///
/// The frame kind controls Python versus native syntax. Labels pass through the
/// same structural escaping used by live collapsed-stack collectors.
#[inline]
pub fn write_resolved_frame_collapsed_with_labels(
    frame: &ResolvedFrame<'_>,
    func_name: &str,
    file_name: &str,
    buf: &mut String,
) {
    match frame.kind {
        FrameKind::Python => write_python_frame_collapsed(
            func_name,
            file_name,
            frame.line,
            frame.is_synthetic(),
            buf,
        ),
        FrameKind::Native => write_native_frame_collapsed(
            func_name,
            file_name,
            (frame.line >= 0).then_some(frame.line),
            buf,
        ),
    }
}

/// Write a resolved stored frame using its function name and file basename.
#[inline]
pub fn write_resolved_frame_collapsed(frame: &ResolvedFrame<'_>, buf: &mut String) {
    write_resolved_frame_collapsed_with_labels(
        frame,
        frame.func_name,
        extract_basename(frame.file_name),
        buf,
    );
}

/// Fold one root-to-leaf resolved stack into collapsed-stack sample counts.
///
/// `write_frame` retains presentation policy while this function owns separator
/// placement, empty-stack handling, and aggregation. Call
/// [`write_resolved_frame_collapsed`] for the canonical stored-profile labels.
pub fn fold_collapsed<'a, S, I, F>(
    counts: &mut HashMap<String, u64, S>,
    frames: I,
    mut write_frame: F,
) where
    S: BuildHasher,
    I: IntoIterator<Item = ResolvedFrame<'a>>,
    F: FnMut(&ResolvedFrame<'a>, &mut String),
{
    let mut stack = String::new();
    let mut emitted_any = false;
    for frame in frames {
        if emitted_any {
            stack.push(';');
        }
        write_frame(&frame, &mut stack);
        emitted_any = true;
    }
    if emitted_any {
        *counts.entry(stack).or_insert(0) += 1;
    }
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

    fn resolved_frame<'a>(
        kind: FrameKind,
        file_name: &'a str,
        func_name: &'a str,
        line: i32,
    ) -> ResolvedFrame<'a> {
        ResolvedFrame {
            kind,
            file_name,
            func_name,
            line,
            end_line: None,
            column: None,
            end_column: None,
            opcode: None,
        }
    }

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
    fn test_collapsed_components_escape_structural_delimiters_injectively() {
        let mut buf = String::new();
        write_python_frame_collapsed("py;func\nname%", "odd\rfile.py", 42, false, &mut buf);
        buf.push(';');
        write_native_frame_collapsed("native;func", "lib\nname", None, &mut buf);
        assert_eq!(
            buf,
            "py%3Bfunc%0Aname%25 (odd%0Dfile.py:42);native%3Bfunc [lib%0Aname]"
        );

        let mut escaped = String::new();
        let mut literal = String::new();
        write_python_frame_collapsed("a;b", "", 0, true, &mut escaped);
        write_python_frame_collapsed("a:b", "", 0, true, &mut literal);
        assert_ne!(escaped, literal);

        literal.clear();
        write_python_frame_collapsed("a%3Bb", "", 0, true, &mut literal);
        assert_ne!(escaped, literal);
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

    #[test]
    fn test_fold_resolved_frames_uses_canonical_formatting() {
        let frames = [
            resolved_frame(FrameKind::Python, "/src/main.py", "main;loop", 10),
            resolved_frame(FrameKind::Native, "/lib/libc.so", "poll\nwait", 42),
        ];
        let mut counts = HashMap::new();

        fold_collapsed(&mut counts, frames, write_resolved_frame_collapsed);
        fold_collapsed(&mut counts, frames, write_resolved_frame_collapsed);

        assert_eq!(
            counts.get("main%3Bloop (main.py:10);poll%0Await [libc.so:42]"),
            Some(&2)
        );
    }

    #[test]
    fn test_fold_resolved_frames_preserves_empty_rendered_frame() {
        let frames = [resolved_frame(FrameKind::Python, "", "", 0)];
        let mut counts = HashMap::new();

        fold_collapsed(&mut counts, frames, write_resolved_frame_collapsed);

        assert_eq!(counts.get(""), Some(&1));
    }
}
