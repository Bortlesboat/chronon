//! Frame and location information types.

use std::rc::Rc;

use chronon_process::{NativeThreadId, RemoteAddress};

use super::address::FrameAddr;

/// Marker string used for synthetic (placeholder) frames.
/// Used when a frame has no real file location.
pub const SYNTHETIC_FILENAME: &str = "~";

/// Source code location information.
///
/// Every field uses `-1` for "unknown": synthetic frames have no location at
/// all, and frames recovered from a Python perf map carry a function and file
/// but no line. Read them through the accessors rather than the raw fields so
/// the sentinel never reaches output as if it were a real position.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LocationInfo {
    pub lineno: i32,
    pub end_lineno: i32,
    pub column: i32,
    pub end_column: i32,
}

impl LocationInfo {
    /// Starting line, or `None` when unknown.
    #[inline]
    #[must_use]
    pub fn line(&self) -> Option<i32> {
        Self::known(self.lineno)
    }

    /// Ending line, or `None` when unknown.
    #[inline]
    #[must_use]
    pub fn end_line(&self) -> Option<i32> {
        Self::known(self.end_lineno)
    }

    /// Starting column, or `None` when unknown.
    #[inline]
    #[must_use]
    pub fn column(&self) -> Option<i32> {
        Self::known(self.column)
    }

    /// Ending column, or `None` when unknown.
    #[inline]
    #[must_use]
    pub fn end_column(&self) -> Option<i32> {
        Self::known(self.end_column)
    }

    #[inline]
    fn known(value: i32) -> Option<i32> {
        (value >= 0).then_some(value)
    }
}

/// Python stack frame information.
///
/// Uses `Rc<str>` for strings so cloning only increments a reference count.
#[derive(Debug, Clone, PartialEq)]
pub struct FrameInfo {
    pub file_name: Rc<str>,
    pub location: LocationInfo,
    pub func_name: Rc<str>,
    pub opcode: Option<u8>,
    /// Whether this is an entry frame (marks boundary for native unwinding).
    /// True when this Python frame immediately follows a native/C frame.
    pub is_entry: bool,
    /// Cached offset where the basename starts in `file_name` (after last '/').
    /// Pre-computed to avoid memrchr in hot path.
    pub basename_start: usize,
}

impl FrameInfo {
    #[must_use]
    pub fn synthetic(marker: &str) -> Self {
        Self {
            file_name: SYNTHETIC_FILENAME.into(),
            location: LocationInfo {
                lineno: -1,
                end_lineno: -1,
                column: -1,
                end_column: -1,
            },
            func_name: marker.into(),
            opcode: None,
            is_entry: false, // Synthetic frames are never entry frames
            basename_start: 0,
        }
    }

    /// Get the basename of the file (portion after last '/').
    #[inline]
    #[must_use]
    pub fn basename(&self) -> &str {
        &self.file_name[self.basename_start..]
    }

    #[inline]
    #[must_use]
    pub fn is_func(&self, name: &str) -> bool {
        self.func_name.as_ref() == name
    }

    #[inline]
    #[must_use]
    pub fn is_file(&self, name: &str) -> bool {
        self.file_name.as_ref() == name
    }

    /// Check if this is a synthetic (marker) frame.
    ///
    /// Synthetic frames are placeholders like `<native>` or `<GC>` that mark
    /// transitions or special states in the stack trace. They have no real
    /// file location.
    #[inline]
    #[must_use]
    pub fn is_synthetic(&self) -> bool {
        self.file_name.as_ref() == SYNTHETIC_FILENAME
    }
}

/// Information about a captured stack chunk.
pub struct StackChunkInfo {
    pub remote_addr: RemoteAddress,
    pub size: usize,
    pub local_copy: Vec<u8>,
}

/// Stack chunk list - just a Vec of chunks.
pub type StackChunkList = Vec<StackChunkInfo>;

/// Frame-cache marker read from a Python thread state.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameCacheAnchor {
    pub frame: FrameAddr,
    pub sequence: usize,
}

/// Context for walking a frame chain.
///
/// All fields are public for struct literal construction.
#[derive(Clone, Copy)]
pub struct FrameWalkContext {
    pub initial_frame: FrameAddr,
    pub base_frame: FrameAddr,
    pub gc_frame: FrameAddr,
    pub frame_cache_anchor: Option<FrameCacheAnchor>,
    pub thread_id: NativeThreadId,
    pub max_addrs: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_frame(file_name: &str, func_name: &str) -> FrameInfo {
        FrameInfo {
            file_name: file_name.into(),
            location: LocationInfo::default(),
            func_name: func_name.into(),
            opcode: None,
            is_entry: false,
            basename_start: chronon_process::basename_start(file_name),
        }
    }

    #[test]
    fn test_basename_with_directory() {
        // GIVEN
        let frame = test_frame("/path/to/file.py", "func");

        // WHEN / THEN
        assert_eq!(frame.basename(), "file.py");
    }

    #[test]
    fn test_basename_without_directory() {
        // GIVEN
        let frame = test_frame("file.py", "func");

        // WHEN / THEN
        assert_eq!(frame.basename(), "file.py");
    }

    #[test]
    fn basename_offset_preserves_long_paths() {
        let path = format!("{}/file.py", "a".repeat(70_000));
        let frame = test_frame(&path, "func");

        assert_eq!(frame.basename_start, 70_001);
        assert_eq!(frame.basename(), "file.py");
    }

    #[test]
    fn test_is_func_match() {
        // GIVEN
        let frame = test_frame("test.py", "my_function");

        // WHEN / THEN
        assert!(frame.is_func("my_function"));
        assert!(!frame.is_func("other_function"));
    }

    #[test]
    fn test_is_synthetic() {
        // GIVEN
        let frame = FrameInfo::synthetic("<native>");

        // WHEN / THEN
        assert!(frame.is_synthetic());

        // GIVEN
        let regular = test_frame("test.py", "func");

        // WHEN / THEN
        assert!(!regular.is_synthetic());
    }
}
