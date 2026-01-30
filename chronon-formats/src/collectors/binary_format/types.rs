//! Core types for binary profile format.
//!
//! These types represent the in-memory representation of profile data.
//! Both Python and native frames are stored uniformly as `ProfileFrame`.

use bitflags::bitflags;

/// Stack encoding types for delta compression.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StackEncoding {
    /// RLE: identical stack repeated N times.
    Repeat = 0x00,
    /// Complete stack listing (first sample or no match).
    Full = 0x01,
    /// Shares N frames from bottom of previous stack.
    Suffix = 0x02,
    /// Remove M frames from top, add N new frames.
    PopPush = 0x03,
}

impl StackEncoding {
    /// Parse encoding from a byte.
    #[inline]
    #[must_use]
    pub fn from_byte(b: u8) -> Option<Self> {
        match b {
            0x00 => Some(Self::Repeat),
            0x01 => Some(Self::Full),
            0x02 => Some(Self::Suffix),
            0x03 => Some(Self::PopPush),
            _ => None,
        }
    }

    /// Convert encoding to byte.
    #[inline]
    #[must_use]
    pub fn as_byte(self) -> u8 {
        self as u8
    }
}

bitflags! {
    /// Thread status flags at sample time.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub struct StatusFlags: u8 {
        /// Thread holds the GIL (Global Interpreter Lock).
        const HAS_GIL = 0x01;
        /// Thread is actively running on a CPU core.
        const ON_CPU = 0x02;
        /// Thread state could not be determined.
        const UNKNOWN = 0x04;
        /// Thread is waiting to acquire the GIL.
        const GIL_REQUESTED = 0x08;
        /// Thread has a pending exception.
        const HAS_EXCEPTION = 0x10;
        /// Interpreter is in garbage collection.
        const IN_GC = 0x20;
    }
}

impl Default for StatusFlags {
    fn default() -> Self {
        StatusFlags::empty()
    }
}

impl From<chronon_unwind::python::stack::ThreadStatus> for StatusFlags {
    /// Convert `ThreadStatus` (u32) to `StatusFlags` (u8).
    ///
    /// The bit layouts are identical (`HAS_GIL=0x01`, `ON_CPU=0x02`, UNKNOWN=0x04,
    /// `GIL_REQUESTED=0x08`, `HAS_EXCEPTION=0x10`, `IN_GC=0x20`), so truncation
    /// preserves all flags.
    #[inline]
    // Status flags use only low 6 bits; truncation from u32 to u8 is safe
    fn from(status: chronon_unwind::python::stack::ThreadStatus) -> Self {
        StatusFlags::from_bits_truncate(status.bits() as u8)
    }
}

/// Sentinel value for "no opcode" in binary format.
pub const OPCODE_NONE: u8 = 255;

/// A frame in the profile (stored in frame table).
///
/// Both Python frames and native frames are stored identically.
/// This ensures readers can process all frames uniformly.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ProfileFrame {
    /// Index into string table for file name.
    pub file_name_idx: u32,
    /// Index into string table for function name.
    pub func_name_idx: u32,
    /// Line number (negative values allowed for synthetic frames).
    pub lineno: i32,
    /// End line number (-1 if not available).
    pub end_lineno: i32,
    /// Column offset in UTF-8 bytes (-1 if not available).
    pub column: i32,
    /// End column offset in UTF-8 bytes (-1 if not available).
    pub end_column: i32,
    /// Bytecode opcode (0-254), or None if not captured.
    pub opcode: Option<u8>,
}

impl ProfileFrame {
    /// Create a new profile frame.
    #[inline]
    #[must_use]
    pub fn new(file_name_idx: u32, func_name_idx: u32, lineno: i32) -> Self {
        Self {
            file_name_idx,
            func_name_idx,
            lineno,
            end_lineno: -1,
            column: -1,
            end_column: -1,
            opcode: None,
        }
    }

    /// Create a new profile frame with opcode.
    #[inline]
    #[must_use]
    pub fn with_opcode(
        file_name_idx: u32,
        func_name_idx: u32,
        lineno: i32,
        opcode: Option<u8>,
    ) -> Self {
        Self {
            file_name_idx,
            func_name_idx,
            lineno,
            end_lineno: -1,
            column: -1,
            end_column: -1,
            opcode,
        }
    }

    /// Create a new profile frame with full position info.
    #[inline]
    #[must_use]
    pub fn with_position(
        file_name_idx: u32,
        func_name_idx: u32,
        lineno: i32,
        end_lineno: i32,
        column: i32,
        end_column: i32,
        opcode: Option<u8>,
    ) -> Self {
        Self {
            file_name_idx,
            func_name_idx,
            lineno,
            end_lineno,
            column,
            end_column,
            opcode,
        }
    }
}

/// A single sample record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileSample {
    /// Thread identifier (native thread ID).
    pub thread_id: u64,
    /// Interpreter ID (for sub-interpreters).
    pub interpreter_id: u32,
    /// Timestamp in microseconds (absolute, not delta).
    pub timestamp_us: u64,
    /// Thread status flags.
    pub status: StatusFlags,
    /// Frame indices (innermost first, i.e., leaf function at index 0).
    pub frames: Vec<u32>,
}

impl ProfileSample {
    /// Create a new sample.
    #[must_use]
    pub fn new(
        thread_id: u64,
        interpreter_id: u32,
        timestamp_us: u64,
        status: StatusFlags,
        frames: Vec<u32>,
    ) -> Self {
        Self {
            thread_id,
            interpreter_id,
            timestamp_us,
            status,
            frames,
        }
    }
}

/// A resolved frame with actual strings (for output).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedFrame {
    /// File name.
    pub file_name: String,
    /// Function name.
    pub func_name: String,
    /// Line number.
    pub lineno: i32,
    /// End line number (-1 if not available).
    pub end_lineno: i32,
    /// Column offset in UTF-8 bytes (-1 if not available).
    pub column: i32,
    /// End column offset in UTF-8 bytes (-1 if not available).
    pub end_column: i32,
    /// Bytecode opcode (0-254), or None if not captured.
    pub opcode: Option<u8>,
}

impl ResolvedFrame {
    /// Create a new resolved frame.
    #[must_use]
    pub fn new(file_name: String, func_name: String, lineno: i32) -> Self {
        Self {
            file_name,
            func_name,
            lineno,
            end_lineno: -1,
            column: -1,
            end_column: -1,
            opcode: None,
        }
    }

    /// Create a new resolved frame with opcode.
    #[must_use]
    pub fn with_opcode(
        file_name: String,
        func_name: String,
        lineno: i32,
        opcode: Option<u8>,
    ) -> Self {
        Self {
            file_name,
            func_name,
            lineno,
            end_lineno: -1,
            column: -1,
            end_column: -1,
            opcode,
        }
    }

    /// Create a new resolved frame with full position info.
    #[must_use]
    pub fn with_position(
        file_name: String,
        func_name: String,
        lineno: i32,
        end_lineno: i32,
        column: i32,
        end_column: i32,
        opcode: Option<u8>,
    ) -> Self {
        Self {
            file_name,
            func_name,
            lineno,
            end_lineno,
            column,
            end_column,
            opcode,
        }
    }
}

/// A resolved sample with actual strings (for output).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedSample {
    /// Thread identifier.
    pub thread_id: u64,
    /// Interpreter ID.
    pub interpreter_id: u32,
    /// Timestamp in microseconds.
    pub timestamp_us: u64,
    /// Thread status flags.
    pub status: StatusFlags,
    /// Resolved frames (innermost first).
    pub frames: Vec<ResolvedFrame>,
}

/// Complete decoded profile with all data.
#[derive(Debug, PartialEq, Eq)]
pub struct Profile {
    /// Python version (major, minor, micro).
    pub python_version: (u8, u8, u8),
    /// Start timestamp in microseconds.
    pub start_timestamp_us: u64,
    /// Sample interval in microseconds.
    pub sample_interval_us: u64,
    /// String table (file names and function names).
    pub strings: Vec<String>,
    /// Frame table.
    pub frames: Vec<ProfileFrame>,
    /// All samples.
    pub samples: Vec<ProfileSample>,
}

impl Profile {
    /// Create an empty profile.
    #[must_use]
    pub fn new() -> Self {
        Self {
            python_version: (0, 0, 0),
            start_timestamp_us: 0,
            sample_interval_us: 0,
            strings: Vec::new(),
            frames: Vec::new(),
            samples: Vec::new(),
        }
    }

    /// Resolve a frame index to actual strings.
    #[must_use]
    pub fn resolve_frame(&self, frame_idx: u32) -> Option<ResolvedFrame> {
        let frame = self.frames.get(frame_idx as usize)?;
        let file_name = self.strings.get(frame.file_name_idx as usize)?.clone();
        let func_name = self.strings.get(frame.func_name_idx as usize)?.clone();
        Some(ResolvedFrame::with_position(
            file_name,
            func_name,
            frame.lineno,
            frame.end_lineno,
            frame.column,
            frame.end_column,
            frame.opcode,
        ))
    }

    /// Resolve all frames in a sample.
    #[must_use]
    pub fn resolve_sample(&self, sample: &ProfileSample) -> Option<ResolvedSample> {
        let frames: Option<Vec<_>> = sample
            .frames
            .iter()
            .map(|&idx| self.resolve_frame(idx))
            .collect();

        Some(ResolvedSample {
            thread_id: sample.thread_id,
            interpreter_id: sample.interpreter_id,
            timestamp_us: sample.timestamp_us,
            status: sample.status,
            frames: frames?,
        })
    }

    /// Get thread count (unique thread IDs).
    #[must_use]
    pub fn thread_count(&self) -> usize {
        use std::collections::HashSet;
        self.samples
            .iter()
            .map(|s| s.thread_id)
            .collect::<HashSet<_>>()
            .len()
    }
}

impl Default for Profile {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_stack_encoding_roundtrip() {
        for enc in [
            StackEncoding::Repeat,
            StackEncoding::Full,
            StackEncoding::Suffix,
            StackEncoding::PopPush,
        ] {
            let byte = enc.as_byte();
            let parsed = StackEncoding::from_byte(byte).unwrap();
            assert_eq!(parsed, enc);
        }
    }

    #[test]
    fn test_stack_encoding_invalid() {
        assert!(StackEncoding::from_byte(0x04).is_none());
        assert!(StackEncoding::from_byte(0xFF).is_none());
    }

    #[test]
    fn test_profile_resolve() {
        let mut profile = Profile::new();
        profile.strings = vec![
            "test.py".to_string(),
            "main".to_string(),
            "helper".to_string(),
        ];
        profile.frames = vec![
            ProfileFrame::new(0, 1, 10), // test.py:main:10
            ProfileFrame::new(0, 2, 20), // test.py:helper:20
        ];
        profile.samples = vec![ProfileSample::new(
            123,
            0,
            1000,
            StatusFlags::HAS_GIL,
            vec![1, 0], // helper -> main (innermost first)
        )];

        let resolved = profile.resolve_sample(&profile.samples[0]).unwrap();
        assert_eq!(
            resolved.frames,
            vec![
                ResolvedFrame::new("test.py".to_string(), "helper".to_string(), 20),
                ResolvedFrame::new("test.py".to_string(), "main".to_string(), 10),
            ]
        );
    }
}
