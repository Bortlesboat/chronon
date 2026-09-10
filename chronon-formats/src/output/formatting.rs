//! Shared formatting utilities for collapsed stack format.
//!
//! Low-level formatters write into caller-owned buffers. Reader-side folding
//! allocates only the collapsed stack keys retained by its aggregate.

use std::collections::HashMap;
use std::fmt::Write;
use std::hash::BuildHasher;

use chronon_process::{unresolved_module_display_name, UnresolvedFrameIdentity};

use crate::collectors::binary_format::{FrameKind, ResolvedFrame};

#[inline]
/// Escape bytes that have structural meaning in collapsed-stack text.
///
/// Percent is escaped first so different input strings cannot produce the
/// same encoded component.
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
/// Format: "`func_name` (filename:line)", "`func_name` (filename)" when the
/// line is unknown (negative, as with perf-map frames), or just "`func_name`"
/// for synthetic frames.
#[inline]
pub(crate) fn write_python_frame_collapsed(
    func_name: &str,
    basename: &str,
    lineno: i32,
    is_synthetic: bool,
    buf: &mut String,
) {
    write_collapsed_component(func_name, buf);
    if !is_synthetic && !basename.is_empty() {
        buf.push_str(" (");
        write_collapsed_component(basename, buf);
        write_optional_line(buf, (lineno >= 0).then_some(lineno));
        buf.push(')');
    }
}

/// Append `:line` when the line is known, and nothing when it is not.
#[inline]
fn write_optional_line(buf: &mut String, line: Option<i32>) {
    if let Some(line) = line {
        buf.push(':');
        buf.push_str(itoa::Buffer::new().format(line));
    }
}

/// Write a native frame in collapsed format for flamegraph output.
///
/// Format: `func_name [module]` or `func_name [module:line]` if line is provided.
#[inline]
pub(crate) fn write_native_frame_collapsed(
    func_name: &str,
    module_basename: &str,
    line: Option<i32>,
    buf: &mut String,
) {
    write_collapsed_component(func_name, buf);
    buf.push_str(" [");
    write_collapsed_component(module_basename, buf);
    write_optional_line(buf, line);
    buf.push(']');
}

#[inline]
pub(crate) fn write_unsymbolized_native_frame_collapsed(
    identity: UnresolvedFrameIdentity<&str>,
    buf: &mut String,
) {
    buf.push('<');
    match identity {
        UnresolvedFrameIdentity::ModuleOffset { module, offset } => {
            write_collapsed_component(unresolved_module_display_name(module), buf);
            let _ = write!(buf, "+0x{offset:x}");
        }
        UnresolvedFrameIdentity::Address(pc) => {
            let _ = write!(buf, "0x{pc:x}");
        }
    }
    buf.push('>');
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
        FrameKind::Native | FrameKind::Kernel => write_native_frame_collapsed(
            func_name,
            file_name,
            (frame.line >= 0).then_some(frame.line),
            buf,
        ),
    }
}

/// Fold one root-to-leaf resolved stack into collapsed-stack sample counts.
///
/// `write_frame` retains presentation policy while this function owns separator
/// placement, empty-stack handling, and aggregation.
pub fn fold_collapsed<'a, S, I, F>(
    counts: &mut HashMap<String, u64, S>,
    stack: &mut String,
    frames: I,
    mut write_frame: F,
) where
    S: BuildHasher,
    I: IntoIterator<Item = ResolvedFrame<'a>>,
    F: FnMut(&ResolvedFrame<'a>, &mut String),
{
    stack.clear();
    let mut emitted_any = false;
    for frame in frames {
        if emitted_any {
            stack.push(';');
        }
        write_frame(&frame, stack);
        emitted_any = true;
    }
    if emitted_any {
        if let Some(count) = counts.get_mut(stack.as_str()) {
            *count += 1;
        } else {
            counts.insert(stack.clone(), 1);
        }
    }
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
        // Perf-map frames carry no line info; `-1` means unknown and must not
        // be rendered as if it were a real line number.
        let mut buf = String::new();
        write_python_frame_collapsed("unknown", "file.py", -1, false, &mut buf);
        assert_eq!(buf, "unknown (file.py)");
    }

    #[test]
    fn test_unsymbolized_native_frame_with_module() {
        let mut buf = String::new();
        write_unsymbolized_native_frame_collapsed(
            UnresolvedFrameIdentity::ModuleOffset {
                module: "libexample.so",
                offset: 0x234,
            },
            &mut buf,
        );
        assert_eq!(buf, "<libexample.so+0x234>");
    }

    #[test]
    fn test_python_frame_collapsed_zero_line_is_kept() {
        let mut buf = String::new();
        write_python_frame_collapsed("mod", "file.py", 0, false, &mut buf);
        assert_eq!(buf, "mod (file.py:0)");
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
        let mut stack = String::new();

        let write_frame = |frame: &ResolvedFrame<'_>, buf: &mut String| {
            write_resolved_frame_collapsed_with_labels(
                frame,
                frame.func_name,
                frame
                    .file_name
                    .rsplit('/')
                    .next()
                    .unwrap_or(frame.file_name),
                buf,
            );
        };
        fold_collapsed(&mut counts, &mut stack, frames, write_frame);
        let storage = (stack.as_ptr(), stack.capacity());
        fold_collapsed(&mut counts, &mut stack, frames, write_frame);
        assert_eq!((stack.as_ptr(), stack.capacity()), storage);

        assert_eq!(
            counts,
            HashMap::from([(
                "main%3Bloop (main.py:10);poll%0Await [libc.so:42]".to_owned(),
                2
            )])
        );
    }

    #[test]
    fn test_fold_resolved_frames_preserves_empty_rendered_frame() {
        let frames = [resolved_frame(FrameKind::Python, "", "", 0)];
        let mut counts = HashMap::new();
        let mut stack = String::new();

        fold_collapsed(&mut counts, &mut stack, frames, |frame, buf| {
            write_resolved_frame_collapsed_with_labels(
                frame,
                frame.func_name,
                frame.file_name,
                buf,
            );
        });

        fold_collapsed(&mut counts, &mut stack, [], |_, _| {
            panic!("empty stacks must not render a frame")
        });
        assert_eq!(counts, HashMap::from([(String::new(), 1)]));
    }
}
