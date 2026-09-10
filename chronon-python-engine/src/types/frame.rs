//! Frame and location information types.

use chronon_process::RemoteAddress;

pub use chronon_process::{EntryFrameState, FrameInfo, LocationInfo, SYNTHETIC_FILENAME};

/// Information about a captured stack chunk.
pub struct StackChunkInfo {
    pub remote_addr: RemoteAddress,
    pub size: usize,
    /// Complete local copy. Its length is equal to `size`.
    pub local_copy: Vec<u8>,
}

/// Stack chunk list - just a Vec of chunks.
pub type StackChunkList = Vec<StackChunkInfo>;

#[cfg(test)]
mod tests {
    use super::*;

    fn test_frame(file_name: &str, func_name: &str) -> FrameInfo {
        FrameInfo {
            file_name: file_name.into(),
            location: LocationInfo::default(),
            func_name: func_name.into(),
            opcode: None,
            entry_frame: EntryFrameState::NONE,
            basename_start: u32::try_from(chronon_process::basename_start(file_name))
                .unwrap_or(u32::MAX),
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
        let mut frame = test_frame(&path, "func");

        assert_eq!(frame.basename_start(), 70_001);
        assert_eq!(frame.basename(), "file.py");

        frame.basename_start = u32::MAX;
        assert_eq!(frame.basename_start(), 70_001);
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
