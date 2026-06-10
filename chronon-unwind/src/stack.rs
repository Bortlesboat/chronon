//! Unified stack representation for Python and hybrid (Python + Native) profiling.
//!
//! This module provides a unified `StackFrame` type that can represent both
//! Python-only and hybrid stacks. When native unwinding is enabled, stacks
//! may contain native frames interleaved with Python frames. When disabled,
//! stacks contain only Python frames.
//!
//! The key design goal is that consumers don't need to check for two different
//! stack types - there's just one `Stack` type that works uniformly.

use std::rc::Rc;

use crate::types::{FrameInfo, FrameList, FrameListFlamegraphIter, FrameListIter};

/// A single frame in a stack trace.
///
/// Can represent either a Python frame or a native (C/C++/Rust) frame.
/// The `Native` variant is only populated when the `native` feature is enabled
/// and native unwinding succeeds.
#[derive(Debug, Clone)]
pub enum StackFrame {
    /// A Python frame with full source information
    Python(FrameInfo),

    /// A native frame with symbol information
    Native(NativeFrameInfo),
}

/// Information about a native (C/C++/Rust) frame.
///
/// This is a simplified representation containing only the display-relevant
/// information from native unwinding. It's separate from the internal
/// `NativeFrame` type used during unwinding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeFrameInfo {
    /// Function/symbol name (e.g., "malloc", "`PyObject_Call`")
    pub func_name: Rc<str>,

    /// Source file path (if debug info available)
    pub file: Option<Rc<str>>,

    /// Line number in source file (if debug info available)
    pub line: Option<u32>,

    /// Column number in source file (if debug info available)
    pub column: Option<u32>,

    /// Line where the containing function starts (if debug info available)
    pub function_start_line: Option<u32>,

    /// Column where the containing function starts (if debug info available)
    pub function_start_column: Option<u32>,

    /// Module/library name (e.g., "libc.so.6", "libpython3.12.so")
    pub module: Rc<str>,

    /// Module-relative offset of the sampled PC.
    pub offset: Option<u64>,

    /// Program counter address (for unsymbolized frames)
    pub pc: u64,

    /// Whether this frame belongs to the Python runtime (libpython/python binary).
    pub should_ignore: bool,
}

impl NativeFrameInfo {
    /// Create a new native frame info.
    pub fn new(func_name: impl Into<Rc<str>>, module: impl Into<Rc<str>>, pc: u64) -> Self {
        Self {
            func_name: func_name.into(),
            file: None,
            line: None,
            column: None,
            function_start_line: None,
            function_start_column: None,
            module: module.into(),
            offset: None,
            pc,
            should_ignore: false,
        }
    }

    /// Create with file and line information.
    #[must_use]
    pub fn with_location(mut self, file: impl Into<Rc<str>>, line: u32) -> Self {
        self.file = Some(file.into());
        self.line = Some(line);
        self
    }

    /// Get the display name (function name or hex address if unknown).
    #[must_use]
    pub fn display_name(&self) -> &str {
        &self.func_name
    }
}

impl StackFrame {
    /// Get the function name for this frame.
    #[must_use]
    pub fn func_name(&self) -> &str {
        match self {
            StackFrame::Python(f) => f.func_name.as_ref(),
            StackFrame::Native(f) => f.func_name.as_ref(),
        }
    }

    /// Get the file name for this frame.
    pub fn file_name(&self) -> &str {
        match self {
            StackFrame::Python(f) => f.file_name.as_ref(),
            StackFrame::Native(f) => f
                .file
                .as_ref()
                .map(std::convert::AsRef::as_ref)
                .or_else(|| Some(f.module.as_ref()))
                .unwrap_or("<unknown>"),
        }
    }

    /// Get the line number for this frame (if available).
    #[must_use]
    pub fn line(&self) -> Option<u32> {
        match self {
            // line numbers are non-negative by invariant (-1 means unknown)
            StackFrame::Python(f) => Some(f.location.lineno as u32),
            StackFrame::Native(f) => f.line,
        }
    }

    /// Get the line number or 0 if not available.
    #[must_use]
    pub fn line_or_zero(&self) -> i32 {
        match self {
            StackFrame::Python(f) => f.location.lineno,
            // Native line numbers (u32) won't exceed i32::MAX in practice
            StackFrame::Native(f) => f.line.map_or(0, |l| l as i32),
        }
    }

    /// Check if this is a Python frame.
    #[must_use]
    pub fn is_python(&self) -> bool {
        matches!(self, StackFrame::Python(_))
    }

    /// Check if this is a native frame.
    #[must_use]
    pub fn is_native(&self) -> bool {
        matches!(self, StackFrame::Native(_))
    }

    /// Get the Python frame info if this is a Python frame.
    #[must_use]
    pub fn as_python(&self) -> Option<&FrameInfo> {
        match self {
            StackFrame::Python(f) => Some(f),
            StackFrame::Native(_) => None,
        }
    }

    /// Get the native frame info if this is a native frame.
    #[must_use]
    pub fn as_native(&self) -> Option<&NativeFrameInfo> {
        match self {
            StackFrame::Python(_) => None,
            StackFrame::Native(f) => Some(f),
        }
    }

    /// Check if the function name matches (exact match).
    #[must_use]
    pub fn is_func(&self, name: &str) -> bool {
        self.func_name() == name
    }

    /// Check if the function name contains a substring.
    #[must_use]
    pub fn func_contains(&self, pattern: &str) -> bool {
        self.func_name().contains(pattern)
    }
}

/// Internal representation of stack frames.
///
/// This enum allows Stack to hold either:
/// - Hybrid frames (Vec<StackFrame>) for native unwinding mode
/// - Python frame lists, which can preserve cached tails without flattening
#[derive(Debug, Clone)]
enum StackRepr {
    /// Hybrid mode or converted frames
    Hybrid(Vec<StackFrame>),
    /// Python-only mode backed by `FrameList`, preserving cached tails without cloning.
    Python(FrameList),
}

impl Default for StackRepr {
    fn default() -> Self {
        StackRepr::Hybrid(Vec::new())
    }
}

/// A complete stack trace (Python-only or hybrid Python + Native).
///
/// This is the unified stack representation used throughout the codebase.
/// When native unwinding is disabled, stacks contain only `StackFrame::Python`.
/// When enabled, stacks may contain both Python and Native frames.
///
/// For Python-only mode with cache hits, frames remain in `FrameList` form to
/// avoid cloning cached callers on every sample.
#[derive(Debug, Clone, Default)]
pub struct Stack {
    repr: StackRepr,
}

impl Stack {
    /// Create a new empty stack.
    #[must_use]
    pub fn new() -> Self {
        Self {
            repr: StackRepr::Hybrid(Vec::new()),
        }
    }

    /// Create a stack with the given frames (for hybrid mode).
    #[must_use]
    pub fn with_frames(frames: Vec<StackFrame>) -> Self {
        Self {
            repr: StackRepr::Hybrid(frames),
        }
    }

    /// Create a stack from a `FrameList` (zero-copy for cache hits).
    ///
    /// This is the preferred constructor for Python-only mode as it avoids
    /// cloning frames when we have a cache hit.
    #[inline]
    #[must_use]
    pub fn from_frame_list(frame_list: FrameList) -> Self {
        if frame_list.is_hybrid() {
            return Self::from(
                frame_list
                    .into_hybrid()
                    .expect("hybrid frame list should yield a hybrid stack"),
            );
        }
        Self {
            repr: StackRepr::Python(frame_list),
        }
    }

    /// Create a stack from Python-only frames (owned).
    #[inline]
    #[must_use]
    pub fn from_python_frames(frames: Vec<FrameInfo>) -> Self {
        Self {
            repr: StackRepr::Python(FrameList::owned(frames)),
        }
    }

    /// Get the number of frames.
    #[must_use]
    pub fn len(&self) -> usize {
        match &self.repr {
            StackRepr::Hybrid(frames) => frames.len(),
            StackRepr::Python(frames) => frames.len(),
        }
    }

    /// Check if the stack is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Iterate over frames (top to bottom).
    #[must_use]
    pub fn iter(&self) -> StackIter<'_> {
        match &self.repr {
            StackRepr::Hybrid(frames) => StackIter::Hybrid(frames.iter()),
            StackRepr::Python(frames) => StackIter::Python(frames.iter()),
        }
    }

    /// Iterate in flamegraph order (bottom to top).
    #[must_use]
    pub fn iter_flamegraph_order(&self) -> StackIterRev<'_> {
        match &self.repr {
            StackRepr::Hybrid(frames) => StackIterRev::Hybrid(frames.iter().rev()),
            StackRepr::Python(frames) => StackIterRev::Python(frames.iter_flamegraph_order()),
        }
    }

    /// Count Python frames.
    #[must_use]
    pub fn python_frame_count(&self) -> usize {
        match &self.repr {
            StackRepr::Hybrid(frames) => frames.iter().filter(|f| f.is_python()).count(),
            StackRepr::Python(frames) => frames.len(),
        }
    }

    /// Count native frames.
    #[must_use]
    pub fn native_frame_count(&self) -> usize {
        match &self.repr {
            StackRepr::Hybrid(frames) => frames.iter().filter(|f| f.is_native()).count(),
            StackRepr::Python(_) => 0,
        }
    }

    /// Check if this stack contains any native frames.
    pub fn has_native_frames(&self) -> bool {
        match &self.repr {
            StackRepr::Hybrid(frames) => frames.iter().any(StackFrame::is_native),
            StackRepr::Python(_) => false,
        }
    }

    /// Get the top (innermost) frame.
    pub fn top(&self) -> Option<StackFrameRef<'_>> {
        match &self.repr {
            StackRepr::Hybrid(frames) => frames.first().map(StackFrameRef::Hybrid),
            StackRepr::Python(frames) => frames.first().map(StackFrameRef::Python),
        }
    }

    /// Check if any frame matches a predicate on function name.
    #[must_use]
    pub fn any_func_contains(&self, pattern: &str) -> bool {
        match &self.repr {
            StackRepr::Hybrid(frames) => frames.iter().any(|f| f.func_name().contains(pattern)),
            StackRepr::Python(frames) => frames.iter().any(|f| f.func_name.contains(pattern)),
        }
    }

    /// Access the underlying hybrid frames if this is a hybrid stack.
    /// Used for compatibility with code that needs direct frame access.
    #[must_use]
    pub fn as_hybrid_frames(&self) -> Option<&[StackFrame]> {
        match &self.repr {
            StackRepr::Hybrid(frames) => Some(frames),
            _ => None,
        }
    }

    /// Convert to owned Vec<StackFrame> for compatibility with code that needs direct frame access.
    /// This may allocate for non-hybrid representations.
    #[must_use]
    pub fn to_stack_frames(&self) -> Vec<StackFrame> {
        match &self.repr {
            StackRepr::Hybrid(frames) => frames.clone(),
            StackRepr::Python(frames) => frames
                .iter()
                .map(|f| StackFrame::Python(f.clone()))
                .collect(),
        }
    }

    /// Public access to frames for iteration (returns iterator over `StackFrame` for compatibility).
    /// For Python-only stacks, wraps `FrameInfo` in `StackFrame::Python`.
    #[must_use]
    pub fn frames(&self) -> StackFrameIter<'_> {
        match &self.repr {
            StackRepr::Hybrid(frames) => StackFrameIter::Hybrid(frames.iter()),
            StackRepr::Python(frames) => StackFrameIter::Python(frames.iter()),
        }
    }
}

/// Iterator that yields `StackFrame` references.
pub enum StackFrameIter<'a> {
    Hybrid(std::slice::Iter<'a, StackFrame>),
    Python(FrameListIter<'a>),
}

impl<'a> Iterator for StackFrameIter<'a> {
    type Item = StackFrameView<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            StackFrameIter::Hybrid(iter) => iter.next().map(StackFrameView::Hybrid),
            StackFrameIter::Python(iter) => iter.next().map(StackFrameView::Python),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            StackFrameIter::Hybrid(iter) => iter.size_hint(),
            StackFrameIter::Python(iter) => iter.size_hint(),
        }
    }
}

/// A view into a frame that provides StackFrame-like interface.
#[derive(Debug, Clone)]
pub enum StackFrameView<'a> {
    Hybrid(&'a StackFrame),
    Python(&'a FrameInfo),
}

impl StackFrameView<'_> {
    #[must_use]
    pub fn func_name(&self) -> &str {
        match self {
            StackFrameView::Hybrid(f) => f.func_name(),
            StackFrameView::Python(f) => f.func_name.as_ref(),
        }
    }

    #[must_use]
    pub fn file_name(&self) -> &str {
        match self {
            StackFrameView::Hybrid(f) => f.file_name(),
            StackFrameView::Python(f) => f.file_name.as_ref(),
        }
    }

    #[must_use]
    pub fn is_func(&self, name: &str) -> bool {
        self.func_name() == name
    }

    #[must_use]
    pub fn is_python(&self) -> bool {
        match self {
            StackFrameView::Hybrid(f) => f.is_python(),
            StackFrameView::Python(_) => true,
        }
    }

    #[must_use]
    pub fn is_native(&self) -> bool {
        match self {
            StackFrameView::Hybrid(f) => f.is_native(),
            StackFrameView::Python(_) => false,
        }
    }

    #[must_use]
    pub fn as_python(&self) -> Option<&FrameInfo> {
        match self {
            StackFrameView::Hybrid(f) => f.as_python(),
            StackFrameView::Python(f) => Some(f),
        }
    }
}

/// A reference to a frame (either hybrid `StackFrame` or Python `FrameInfo`).
#[derive(Debug)]
pub enum StackFrameRef<'a> {
    Hybrid(&'a StackFrame),
    Python(&'a FrameInfo),
}

impl StackFrameRef<'_> {
    #[must_use]
    pub fn func_name(&self) -> &str {
        match self {
            StackFrameRef::Hybrid(f) => f.func_name(),
            StackFrameRef::Python(f) => f.func_name.as_ref(),
        }
    }

    #[must_use]
    pub fn file_name(&self) -> &str {
        match self {
            StackFrameRef::Hybrid(f) => f.file_name(),
            StackFrameRef::Python(f) => f.file_name.as_ref(),
        }
    }

    #[must_use]
    pub fn line_or_zero(&self) -> i32 {
        match self {
            StackFrameRef::Hybrid(f) => f.line_or_zero(),
            StackFrameRef::Python(f) => f.location.lineno,
        }
    }

    #[must_use]
    pub fn as_python(&self) -> Option<&FrameInfo> {
        match self {
            StackFrameRef::Hybrid(f) => f.as_python(),
            StackFrameRef::Python(f) => Some(f),
        }
    }
}

/// Iterator over stack frames.
pub enum StackIter<'a> {
    Hybrid(std::slice::Iter<'a, StackFrame>),
    Python(FrameListIter<'a>),
}

impl<'a> Iterator for StackIter<'a> {
    type Item = StackFrameRef<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            StackIter::Hybrid(iter) => iter.next().map(StackFrameRef::Hybrid),
            StackIter::Python(iter) => iter.next().map(StackFrameRef::Python),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            StackIter::Hybrid(iter) => iter.size_hint(),
            StackIter::Python(iter) => iter.size_hint(),
        }
    }
}

impl<'a> IntoIterator for &'a Stack {
    type Item = StackFrameRef<'a>;
    type IntoIter = StackIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// Reverse iterator over stack frames (flamegraph order).
pub enum StackIterRev<'a> {
    Hybrid(std::iter::Rev<std::slice::Iter<'a, StackFrame>>),
    Python(FrameListFlamegraphIter<'a>),
}

impl<'a> Iterator for StackIterRev<'a> {
    type Item = StackFrameRef<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            StackIterRev::Hybrid(iter) => iter.next().map(StackFrameRef::Hybrid),
            StackIterRev::Python(iter) => iter.next().map(StackFrameRef::Python),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            StackIterRev::Hybrid(iter) => iter.size_hint(),
            StackIterRev::Python(iter) => iter.size_hint(),
        }
    }
}

/// Convert from `HybridStack` (used by `native_unwinding::hybrid::merge_stacks`).
impl From<crate::native::HybridStack> for Stack {
    fn from(hybrid: crate::native::HybridStack) -> Self {
        use crate::native::HybridFrame;

        let frames = hybrid
            .frames
            .into_iter()
            .map(|f| match f {
                HybridFrame::Python(pf) => StackFrame::Python(pf),
                HybridFrame::Native(nf) => {
                    let info = NativeFrameInfo {
                        func_name: nf
                            .symbol
                            .as_ref()
                            .map_or_else(|| format!("<0x{:x}>", nf.pc).into(), |s| s.name.clone()),
                        file: nf.symbol.as_ref().and_then(|s| s.file.clone()),
                        line: nf.symbol.as_ref().and_then(|s| s.line),
                        column: nf.symbol.as_ref().and_then(|s| s.column),
                        function_start_line: nf.symbol.as_ref().and_then(|s| s.function_start_line),
                        function_start_column: nf
                            .symbol
                            .as_ref()
                            .and_then(|s| s.function_start_column),
                        module: nf
                            .symbol
                            .as_ref()
                            .map_or_else(|| "<unknown>".into(), |s| s.module.clone()),
                        offset: nf.symbol.as_ref().map(|s| s.offset),
                        pc: nf.pc,
                        should_ignore: matches!(nf.symbol.as_ref(), Some(sym) if sym.should_ignore),
                    };
                    StackFrame::Native(info)
                }
            })
            .collect();

        Stack::with_frames(frames)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::LocationInfo;

    fn make_python_frame(name: &str, file: &str, line: i32) -> FrameInfo {
        // File paths are short; index+1 fits in u16
        let basename_start = memchr::memrchr(b'/', file.as_bytes()).map_or(0, |i| (i + 1) as u16);
        FrameInfo {
            file_name: Rc::from(file),
            location: LocationInfo {
                lineno: line,
                end_lineno: line,
                column: 0,
                end_column: 0,
            },
            func_name: Rc::from(name),
            opcode: None,
            is_entry: false,
            basename_start,
        }
    }

    #[test]
    fn test_stack_from_python_frames() {
        let frames = vec![
            make_python_frame("foo", "test.py", 10),
            make_python_frame("bar", "test.py", 20),
        ];
        let stack = Stack::from_python_frames(frames);

        assert_eq!(stack.len(), 2);
        assert_eq!(stack.python_frame_count(), 2);
        assert_eq!(stack.native_frame_count(), 0);
        assert!(!stack.has_native_frames());
    }

    #[test]
    fn test_stack_frame_accessors() {
        let pf = StackFrame::Python(make_python_frame("my_func", "app.py", 42));
        assert_eq!(pf.func_name(), "my_func");
        assert_eq!(pf.file_name(), "app.py");
        assert_eq!(pf.line(), Some(42));
        assert!(pf.is_python());
        assert!(!pf.is_native());

        let nf = StackFrame::Native(NativeFrameInfo::new("malloc", "libc.so.6", 0x1234));
        assert_eq!(nf.func_name(), "malloc");
        assert!(nf.is_native());
        assert!(!nf.is_python());
    }

    #[test]
    fn test_any_func_contains() {
        let stack = Stack::from_python_frames(vec![
            make_python_frame("gc_collect", "gc.py", 1),
            make_python_frame("main", "app.py", 10),
        ]);

        assert!(stack.any_func_contains("gc_collect"));
        assert!(stack.any_func_contains("main"));
        assert!(!stack.any_func_contains("nonexistent"));
    }

    #[test]
    fn test_stack_frame_func_contains() {
        let pf = StackFrame::Python(make_python_frame("process_request", "handler.py", 100));
        assert!(pf.func_contains("process"));
        assert!(pf.func_contains("request"));
        assert!(pf.func_contains("process_request"));
        assert!(!pf.func_contains("handle"));

        let nf = StackFrame::Native(NativeFrameInfo::new(
            "PyEval_EvalFrame",
            "libpython.so",
            0x1000,
        ));
        assert!(nf.func_contains("Eval"));
        assert!(nf.func_contains("Frame"));
        assert!(!nf.func_contains("Call"));
    }

    #[test]
    fn test_stack_frame_as_python() {
        let frame = make_python_frame("foo", "test.py", 1);
        let pf = StackFrame::Python(frame.clone());
        assert!(pf.as_python().is_some());
        assert_eq!(pf.as_python().unwrap(), &frame);

        let nf = StackFrame::Native(NativeFrameInfo::new("bar", "lib.so", 0x1000));
        assert!(nf.as_python().is_none());
    }

    #[test]
    fn test_stack_frame_as_native() {
        let native_info = NativeFrameInfo::new("malloc", "libc.so", 0x2000);
        let nf = StackFrame::Native(native_info.clone());
        assert!(nf.as_native().is_some());
        assert_eq!(nf.as_native().unwrap(), &native_info);

        let pf = StackFrame::Python(make_python_frame("foo", "test.py", 1));
        assert!(pf.as_native().is_none());
    }

    #[test]
    fn test_stack_frame_line_or_zero() {
        let pf = StackFrame::Python(make_python_frame("foo", "test.py", 42));
        assert_eq!(pf.line_or_zero(), 42);

        let nf_with_line = StackFrame::Native(
            NativeFrameInfo::new("func", "mod.so", 0x1000).with_location("file.c", 100),
        );
        assert_eq!(nf_with_line.line_or_zero(), 100);

        let nf_no_line = StackFrame::Native(NativeFrameInfo::new("func", "mod.so", 0x1000));
        assert_eq!(nf_no_line.line_or_zero(), 0);
    }

    #[test]
    fn test_stack_frame_is_func() {
        let pf = StackFrame::Python(make_python_frame("exact_match", "test.py", 1));
        assert!(pf.is_func("exact_match"));
        assert!(!pf.is_func("exact"));
        assert!(!pf.is_func("match"));

        let nf = StackFrame::Native(NativeFrameInfo::new("native_func", "lib.so", 0x1000));
        assert!(nf.is_func("native_func"));
        assert!(!nf.is_func("native"));
    }

    #[test]
    fn test_stack_is_empty() {
        let empty_stack = Stack::new();
        assert!(empty_stack.is_empty());

        let non_empty_stack =
            Stack::from_python_frames(vec![make_python_frame("foo", "test.py", 1)]);
        assert!(!non_empty_stack.is_empty());
    }

    #[test]
    fn test_stack_with_frames() {
        let frames = vec![
            StackFrame::Python(make_python_frame("foo", "test.py", 1)),
            StackFrame::Native(NativeFrameInfo::new("bar", "lib.so", 0x1000)),
        ];
        let stack = Stack::with_frames(frames);

        assert_eq!(stack.len(), 2);
        assert!(stack.has_native_frames());
        assert_eq!(stack.python_frame_count(), 1);
        assert_eq!(stack.native_frame_count(), 1);
    }

    #[test]
    fn test_stack_top() {
        let stack = Stack::from_python_frames(vec![
            make_python_frame("top", "test.py", 1),
            make_python_frame("bottom", "test.py", 2),
        ]);

        let top = stack.top();
        assert!(top.is_some());
        assert_eq!(top.unwrap().func_name(), "top");

        let empty_stack = Stack::new();
        assert!(empty_stack.top().is_none());
    }

    #[test]
    fn test_stack_iter() {
        let stack = Stack::from_python_frames(vec![
            make_python_frame("first", "test.py", 1),
            make_python_frame("second", "test.py", 2),
            make_python_frame("third", "test.py", 3),
        ]);

        let names: Vec<String> = stack.iter().map(|f| f.func_name().to_string()).collect();
        assert_eq!(names, vec!["first", "second", "third"]);
    }

    #[test]
    fn test_stack_iter_flamegraph_order() {
        let stack = Stack::from_python_frames(vec![
            make_python_frame("first", "test.py", 1),
            make_python_frame("second", "test.py", 2),
            make_python_frame("third", "test.py", 3),
        ]);

        // Flamegraph order is reversed (bottom to top)
        let names: Vec<String> = stack
            .iter_flamegraph_order()
            .map(|f| f.func_name().to_string())
            .collect();
        assert_eq!(names, vec!["third", "second", "first"]);
    }

    #[test]
    fn test_stack_from_frame_list_preserves_cached_tail_order() {
        let cached = Rc::new(vec![
            make_python_frame("cached_parent", "cache.py", 10),
            make_python_frame("cached_root", "cache.py", 20),
        ]);
        let frame_list = FrameList::chain(
            vec![make_python_frame("fresh_leaf", "new.py", 1)],
            cached,
            0,
        );

        let stack = Stack::from_frame_list(frame_list);

        assert_eq!(stack.len(), 3);
        let stack_order: Vec<_> = stack.iter().map(|f| f.func_name().to_string()).collect();
        assert_eq!(
            stack_order,
            vec!["fresh_leaf", "cached_parent", "cached_root"]
        );
        let flamegraph_order: Vec<_> = stack
            .iter_flamegraph_order()
            .map(|f| f.func_name().to_string())
            .collect();
        assert_eq!(
            flamegraph_order,
            vec!["cached_root", "cached_parent", "fresh_leaf"]
        );
    }

    #[test]
    fn test_stack_from_frame_list_preserves_cached_tail_sharing() {
        let cached = Rc::new(vec![
            make_python_frame("cached_parent", "cache.py", 10),
            make_python_frame("cached_root", "cache.py", 20),
        ]);
        assert_eq!(Rc::strong_count(&cached), 1);

        let frame_list = FrameList::chain(
            vec![make_python_frame("fresh_leaf", "new.py", 1)],
            Rc::clone(&cached),
            0,
        );
        assert_eq!(Rc::strong_count(&cached), 2);

        let stack = Stack::from_frame_list(frame_list);
        assert_eq!(Rc::strong_count(&cached), 2);

        let stack_clone = stack.clone();
        assert_eq!(Rc::strong_count(&cached), 3);

        drop(stack);
        assert_eq!(Rc::strong_count(&cached), 2);
        drop(stack_clone);
        assert_eq!(Rc::strong_count(&cached), 1);
    }

    #[test]
    fn test_stack_iter_size_hint() {
        let stack = Stack::from_python_frames(vec![
            make_python_frame("a", "test.py", 1),
            make_python_frame("b", "test.py", 2),
        ]);

        let iter = stack.iter();
        assert_eq!(iter.size_hint(), (2, Some(2)));

        let iter_rev = stack.iter_flamegraph_order();
        assert_eq!(iter_rev.size_hint(), (2, Some(2)));
    }

    #[test]
    fn test_stack_frames_iterator() {
        let stack = Stack::from_python_frames(vec![
            make_python_frame("foo", "test.py", 1),
            make_python_frame("bar", "test.py", 2),
        ]);

        let mut count = 0;
        for frame_view in stack.frames() {
            assert!(frame_view.is_python());
            count += 1;
        }
        assert_eq!(count, 2);
    }

    #[test]
    fn test_stack_iter_empty() {
        let stack = Stack::new();

        assert_eq!(stack.iter().count(), 0);
        assert_eq!(stack.iter_flamegraph_order().count(), 0);
        assert_eq!(stack.frames().count(), 0);
    }

    #[test]
    fn test_stack_frame_ref_accessors() {
        let pf = make_python_frame("my_func", "/path/to/file.py", 42);
        let ref_python = StackFrameRef::Python(&pf);

        assert_eq!(ref_python.func_name(), "my_func");
        assert_eq!(ref_python.file_name(), "/path/to/file.py");
        assert_eq!(ref_python.line_or_zero(), 42);

        let nf = StackFrame::Native(
            NativeFrameInfo::new("native_func", "lib.so", 0x1000).with_location("file.c", 100),
        );
        let ref_native = StackFrameRef::Hybrid(&nf);

        assert_eq!(ref_native.func_name(), "native_func");
        assert_eq!(ref_native.line_or_zero(), 100);
    }

    #[test]
    fn test_stack_frame_ref_as_python() {
        let pf = make_python_frame("foo", "test.py", 1);
        let ref_python = StackFrameRef::Python(&pf);
        assert!(ref_python.as_python().is_some());

        let nf = StackFrame::Native(NativeFrameInfo::new("bar", "lib.so", 0x1000));
        let ref_native = StackFrameRef::Hybrid(&nf);
        assert!(ref_native.as_python().is_none());

        let sf_python = StackFrame::Python(make_python_frame("baz", "test.py", 2));
        let ref_hybrid_python = StackFrameRef::Hybrid(&sf_python);
        assert!(ref_hybrid_python.as_python().is_some());
    }

    #[test]
    fn test_stack_frame_view_accessors() {
        let pf = make_python_frame("view_func", "/app/views.py", 50);
        let view = StackFrameView::Python(&pf);

        assert_eq!(view.func_name(), "view_func");
        assert_eq!(view.file_name(), "/app/views.py");
        assert!(view.is_func("view_func"));
        assert!(!view.is_func("other"));
    }

    #[test]
    fn test_stack_frame_view_type_checks() {
        let pf = make_python_frame("foo", "test.py", 1);
        let python_view = StackFrameView::Python(&pf);
        assert!(python_view.is_python());
        assert!(!python_view.is_native());

        let nf = StackFrame::Native(NativeFrameInfo::new("bar", "lib.so", 0x1000));
        let hybrid_view = StackFrameView::Hybrid(&nf);
        assert!(!hybrid_view.is_python());
        assert!(hybrid_view.is_native());

        let sf_python = StackFrame::Python(make_python_frame("baz", "test.py", 2));
        let hybrid_python_view = StackFrameView::Hybrid(&sf_python);
        assert!(hybrid_python_view.is_python());
        assert!(!hybrid_python_view.is_native());
    }

    #[test]
    fn test_stack_as_hybrid_frames() {
        // Hybrid stack should return Some
        let hybrid_stack = Stack::with_frames(vec![StackFrame::Python(make_python_frame(
            "foo", "test.py", 1,
        ))]);
        assert!(hybrid_stack.as_hybrid_frames().is_some());
        assert_eq!(hybrid_stack.as_hybrid_frames().unwrap().len(), 1);

        // Python-only stack should return None
        let python_stack = Stack::from_python_frames(vec![make_python_frame("bar", "test.py", 2)]);
        assert!(python_stack.as_hybrid_frames().is_none());
    }

    #[test]
    fn test_stack_to_stack_frames() {
        // Test with hybrid stack
        let hybrid_stack = Stack::with_frames(vec![
            StackFrame::Python(make_python_frame("foo", "test.py", 1)),
            StackFrame::Native(NativeFrameInfo::new("bar", "lib.so", 0x1000)),
        ]);
        let frames = hybrid_stack.to_stack_frames();
        assert_eq!(frames.len(), 2);
        assert!(frames[0].is_python());
        assert!(frames[1].is_native());

        // Test with Python-only stack (should wrap in StackFrame::Python)
        let python_stack = Stack::from_python_frames(vec![make_python_frame("baz", "test.py", 2)]);
        let frames = python_stack.to_stack_frames();
        assert_eq!(frames.len(), 1);
        assert!(frames[0].is_python());
        assert_eq!(frames[0].func_name(), "baz");
    }

    #[test]
    fn test_stack_from_frame_list_preserves_native_only_hybrid_frames() {
        let native = crate::native::NativeFrame {
            pc: 0x1234,
            sp: 0,
            symbol: Some(
                crate::native::NativeSymbol::new(
                    "rust_native_leaf",
                    crate::native::SourceLocation {
                        file: Some("fixture.rs".into()),
                        line: Some(42),
                        ..Default::default()
                    },
                    "libfixture.so",
                    0,
                    false,
                    false,
                )
                .into(),
            ),
            is_python_runtime: false,
        };
        let frame_list = FrameList::from_hybrid(crate::native::HybridStack::with_frames(vec![
            crate::native::HybridFrame::Native(native),
        ]));

        let stack = Stack::from_frame_list(frame_list);

        assert_eq!(stack.len(), 1);
        assert!(stack.has_native_frames());
        let frames = stack.to_stack_frames();
        assert_eq!(frames.len(), 1);
        assert!(frames[0].is_native());
        assert_eq!(frames[0].func_name(), "rust_native_leaf");
    }
}
