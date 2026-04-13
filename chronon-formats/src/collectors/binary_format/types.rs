//! Core types for binary profile format.
//!
//! These types represent the in-memory representation of profile data.
//! Both Python and native frames are stored uniformly as `ProfileFrame`.

use std::sync::Arc;

use bitflags::bitflags;

use super::encoding::DecodedSample;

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

/// Frame kind stored in the frame table.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FrameKind {
    /// A Python frame with source information.
    Python = 0,
    /// A native (C/C++/Rust/system) frame.
    Native = 1,
}

impl FrameKind {
    /// Parse a frame kind from a byte.
    #[inline]
    #[must_use]
    pub fn from_byte(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Python),
            1 => Some(Self::Native),
            _ => None,
        }
    }

    /// Convert a frame kind to its byte representation.
    #[inline]
    #[must_use]
    pub fn as_byte(self) -> u8 {
        self as u8
    }
}

/// A frame in the profile (stored in frame table).
///
/// Both Python frames and native frames are stored identically.
/// This ensures readers can process all frames uniformly.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ProfileFramePosition {
    pub lineno: i32,
    pub end_lineno: i32,
    pub column: i32,
    pub end_column: i32,
    pub opcode: Option<u8>,
}

impl ProfileFramePosition {
    #[inline]
    #[must_use]
    pub fn line_only(lineno: i32) -> Self {
        Self {
            lineno,
            end_lineno: -1,
            column: -1,
            end_column: -1,
            opcode: None,
        }
    }

    #[inline]
    #[must_use]
    pub fn with_opcode(lineno: i32, opcode: Option<u8>) -> Self {
        Self {
            opcode,
            ..Self::line_only(lineno)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ProfileFrame {
    /// Whether this frame is Python or native.
    pub kind: FrameKind,
    /// Index into string table for file name.
    pub file_name_idx: u32,
    /// Index into string table for function name.
    pub func_name_idx: u32,
    /// Position and opcode data.
    pub position: ProfileFramePosition,
}

impl ProfileFrame {
    /// Create a new profile frame.
    #[inline]
    #[must_use]
    pub fn new(file_name_idx: u32, func_name_idx: u32, lineno: i32) -> Self {
        Self::with_position_and_kind(
            file_name_idx,
            func_name_idx,
            ProfileFramePosition::line_only(lineno),
            FrameKind::Python,
        )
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
        Self::with_position_and_kind(
            file_name_idx,
            func_name_idx,
            ProfileFramePosition::with_opcode(lineno, opcode),
            FrameKind::Python,
        )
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
        Self::with_position_and_kind(
            file_name_idx,
            func_name_idx,
            ProfileFramePosition {
                lineno,
                end_lineno,
                column,
                end_column,
                opcode,
            },
            FrameKind::Python,
        )
    }

    /// Create a new profile frame with full position info and an explicit kind.
    #[inline]
    #[must_use]
    pub fn with_position_and_kind(
        file_name_idx: u32,
        func_name_idx: u32,
        position: ProfileFramePosition,
        kind: FrameKind,
    ) -> Self {
        Self {
            kind,
            file_name_idx,
            func_name_idx,
            position,
        }
    }
}

/// A single sample record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileSample {
    /// Thread identifier (native thread ID).
    pub thread_id: u64,
    /// OS process ID (as u32) for subprocess merging. Zero for single-process
    /// profiles.
    pub process_id: u32,
    /// Timestamp in microseconds (absolute, not delta).
    pub timestamp_us: u64,
    /// Thread status flags.
    pub status: StatusFlags,
    /// Frame indices (innermost first, i.e., leaf function at index 0).
    pub frames: Arc<[u32]>,
}

impl ProfileSample {
    /// Create a new sample.
    #[must_use]
    pub fn new(
        thread_id: u64,
        process_id: u32,
        timestamp_us: u64,
        status: StatusFlags,
        frames: Vec<u32>,
    ) -> Self {
        Self {
            thread_id,
            process_id,
            timestamp_us,
            status,
            frames: frames.into(),
        }
    }
}

/// Borrowed view of a decoded sample, used by the lending cursor.
///
/// Frame indices reference internal decoder state and are valid until
/// the next call to [`LendingIterator::next`](super::reader::LendingIterator).
/// Call [`to_owned()`](Self::to_owned) to create an independent
/// [`ProfileSample`] when the data must outlive the iterator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SampleRef<'a> {
    /// Thread identifier.
    pub thread_id: u64,
    /// Process identity (OS process ID as u32).
    pub process_id: u32,
    /// Timestamp in microseconds (absolute).
    pub timestamp_us: u64,
    /// Thread status flags.
    pub status: StatusFlags,
    /// Frame indices (innermost first), borrowed from decoder state.
    pub frames: &'a [u32],
}

/// Borrowed view of a decoded REPEAT record chunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RepeatRunRef<'a> {
    /// Thread identifier.
    pub thread_id: u64,
    /// Process identity (OS process ID as u32).
    pub process_id: u32,
    /// Shared frame indices (innermost first), borrowed from decoder state.
    pub frames: &'a [u32],
    /// Logical samples contained in this chunk of the REPEAT run.
    pub entries: &'a [DecodedSample],
}

/// Borrowed replay-facing view of a decoded record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplayRecordRef<'a> {
    /// A normal decoded sample record.
    Sample(SampleRef<'a>),
    /// A decoded REPEAT chunk that preserves shared-stack grouping.
    Repeat(RepeatRunRef<'a>),
}

impl SampleRef<'_> {
    /// Convert to an owned [`ProfileSample`], cloning frame data into an `Arc`.
    #[inline]
    #[must_use]
    pub fn to_owned(&self) -> ProfileSample {
        ProfileSample {
            thread_id: self.thread_id,
            process_id: self.process_id,
            timestamp_us: self.timestamp_us,
            status: self.status,
            frames: Arc::from(self.frames),
        }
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
}
