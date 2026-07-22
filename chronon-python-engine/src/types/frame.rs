//! Frame and location information types.

use std::rc::Rc;

use chronon_process::{NativeThreadId, RemoteAddress};

use super::address::FrameAddr;

/// Marker string used for synthetic (placeholder) frames.
/// Used when a frame has no real file location.
pub const SYNTHETIC_FILENAME: &str = "~";

/// Source code location information.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LocationInfo {
    pub lineno: i32,
    pub end_lineno: i32,
    pub column: i32,
    pub end_column: i32,
}

/// Python stack frame information.
///
/// Uses `Rc<str>` for strings so cloning only increments a reference count.
#[derive(Debug, Clone, PartialEq, Eq)]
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
    pub fn new(
        file_name: &str,
        location: LocationInfo,
        func_name: &str,
        opcode: Option<u8>,
        is_entry: bool,
    ) -> Self {
        let basename_start = chronon_process::basename_start(file_name);
        Self {
            file_name: file_name.into(),
            location,
            func_name: func_name.into(),
            opcode,
            is_entry,
            basename_start,
        }
    }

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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StackChunkInfo {
    pub remote_addr: RemoteAddress,
    pub size: usize,
    pub local_copy: Vec<u8>,
}

/// Stack chunk list - just a Vec of chunks.
pub type StackChunkList = Vec<StackChunkInfo>;

/// Frame-cache marker read from a Python thread state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameCacheAnchor {
    pub frame: FrameAddr,
    pub sequence: usize,
}

/// Context for walking a frame chain.
///
/// All fields are public for struct literal construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

    #[test]
    fn test_basename_with_directory() {
        // GIVEN
        let frame = FrameInfo::new(
            "/path/to/file.py",
            LocationInfo::default(),
            "func",
            None,
            false,
        );

        // WHEN / THEN
        assert_eq!(frame.basename(), "file.py");
    }

    #[test]
    fn test_basename_without_directory() {
        // GIVEN
        let frame = FrameInfo::new("file.py", LocationInfo::default(), "func", None, false);

        // WHEN / THEN
        assert_eq!(frame.basename(), "file.py");
    }

    #[test]
    fn basename_offset_preserves_long_paths() {
        let path = format!("{}/file.py", "a".repeat(70_000));
        let frame = FrameInfo::new(&path, LocationInfo::default(), "func", None, false);

        assert_eq!(frame.basename_start, 70_001);
        assert_eq!(frame.basename(), "file.py");
    }

    #[test]
    fn test_is_func_match() {
        // GIVEN
        let frame = FrameInfo::new(
            "test.py",
            LocationInfo::default(),
            "my_function",
            None,
            false,
        );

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
        let regular = FrameInfo::new("test.py", LocationInfo::default(), "func", None, false);

        // WHEN / THEN
        assert!(!regular.is_synthetic());
    }

    #[test]
    fn test_frame_walk_context_fields() {
        let Ok(thread_id) = NativeThreadId::try_from(42) else {
            panic!("valid native thread id was rejected");
        };
        let ctx = FrameWalkContext {
            initial_frame: FrameAddr::new(0x1000),
            base_frame: FrameAddr::NULL,
            gc_frame: FrameAddr::NULL,
            frame_cache_anchor: None,
            thread_id,
            max_addrs: crate::constants::FRAME_CACHE_MAX_FRAMES,
        };

        assert_eq!(ctx.initial_frame, FrameAddr::new(0x1000));
        assert_eq!(ctx.base_frame, FrameAddr::NULL);
    }
}
