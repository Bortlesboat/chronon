//! Core types for binary profile format.
//!
//! Python, native, and kernel frames share one table representation.

use std::num::NonZeroU32;
use std::sync::Arc;

use chronon_process::NativeThreadId;
use chronon_process::ThreadStatus;
use chronon_process::SYNTHETIC_FILENAME;

use super::encoding::DecodedSample;
use super::error::{Error, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(transparent)]
/// A nonzero process ID that fits in the positive `i32` range.
pub struct ProfileProcessId(NonZeroU32);

impl ProfileProcessId {
    #[must_use]
    pub const fn as_u32(self) -> u32 {
        self.0.get()
    }

    #[must_use]
    pub const fn as_i32(self) -> i32 {
        self.0.get() as i32
    }

    pub(super) fn from_wire(value: u32) -> Result<Self> {
        if value > i32::MAX as u32 {
            return Err(Error::InvalidProcessId {
                value: value.into(),
            });
        }
        NonZeroU32::new(value)
            .map(Self)
            .ok_or(Error::InvalidProcessId { value: 0 })
    }
}

impl TryFrom<i32> for ProfileProcessId {
    type Error = Error;

    fn try_from(value: i32) -> Result<Self> {
        let wire = u32::try_from(value).map_err(|_| Error::InvalidProcessId {
            value: value.into(),
        })?;
        Self::from_wire(wire)
    }
}

impl TryFrom<u32> for ProfileProcessId {
    type Error = Error;

    fn try_from(value: u32) -> Result<Self> {
        Self::from_wire(value)
    }
}

/// Stack encoding types for delta compression.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum StackEncoding {
    /// RLE: identical stack repeated N times.
    Repeat = 0x00,
    /// Complete stack listing (first sample or no match).
    Full = 0x01,
    /// Shares N frames from the end of the previous stack.
    Suffix = 0x02,
    /// Remove M frames from the front, then prepend N new frames.
    PopPush = 0x03,
}

impl StackEncoding {
    /// Parse encoding from a byte.
    #[inline]
    #[must_use]
    pub(super) fn from_byte(b: u8) -> Option<Self> {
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
    pub(super) fn as_byte(self) -> u8 {
        self as u8
    }
}

/// Aggregate counts for status flags across stored samples.
///
/// Status flags are independent. One sample can increment several fields,
/// including both `on_cpu` and `cpu_unknown` if the input contains both bits.
#[derive(Default)]
pub struct StatusCounts {
    /// Number of samples recorded.
    pub total_samples: u64,
    /// Samples where the thread held the GIL.
    pub gil_held: u64,
    /// Samples where the thread was waiting for the GIL.
    pub gil_requested: u64,
    /// Samples where the thread was running on a CPU.
    pub on_cpu: u64,
    /// Samples where CPU state could not be determined.
    pub cpu_unknown: u64,
    /// Samples where the thread had an active exception.
    pub has_exception: u64,
    /// Samples captured while the interpreter was in garbage collection.
    pub gc_samples: u64,
}

impl StatusCounts {
    /// Add one sample's status flags to the aggregate.
    #[inline]
    pub fn record(&mut self, status: ThreadStatus) {
        self.total_samples += 1;
        self.gil_held += u64::from(status.contains(ThreadStatus::HAS_GIL));
        self.gil_requested += u64::from(status.contains(ThreadStatus::GIL_REQUESTED));
        self.on_cpu += u64::from(status.contains(ThreadStatus::ON_CPU));
        self.cpu_unknown += u64::from(status.contains(ThreadStatus::UNKNOWN));
        self.has_exception += u64::from(status.contains(ThreadStatus::HAS_EXCEPTION));
        self.gc_samples += u64::from(status.contains(ThreadStatus::IN_GC));
    }
}

/// Sentinel value for "no opcode" in binary format.
pub(super) const OPCODE_NONE: u8 = 255;

/// Frame kind stored in the frame table.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FrameKind {
    /// A Python frame with source information.
    Python = 0,
    /// A native (C/C++/Rust/system) frame.
    Native = 1,
    /// A kernel frame.
    Kernel = 2,
}

impl FrameKind {
    /// Parse a frame kind from a byte.
    #[inline]
    #[must_use]
    pub(super) fn from_byte(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Python),
            1 => Some(Self::Native),
            2 => Some(Self::Kernel),
            _ => None,
        }
    }

    /// Convert a frame kind to its byte representation.
    #[inline]
    #[must_use]
    pub(super) fn as_byte(self) -> u8 {
        self as u8
    }
}

/// Source position and optional Python opcode stored in a frame-table entry.
///
/// Negative position values mean missing data. Opcode byte 255 is reserved as
/// `None`, so an actual opcode with that value cannot be represented.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ProfileFramePosition {
    /// Start line, or a negative value when missing.
    pub lineno: i32,
    /// End line, or a negative value when missing.
    pub end_lineno: i32,
    /// Start column, or a negative value when missing.
    pub column: i32,
    /// End column, or a negative value when missing.
    pub end_column: i32,
    /// Python opcode, when present and representable.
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
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ProfileFrame {
    /// Python, native, or kernel frame domain.
    pub kind: FrameKind,
    /// Index into string table for file name.
    pub file_name_idx: u32,
    /// Index into string table for function name.
    pub func_name_idx: u32,
    /// Position and opcode data.
    pub position: ProfileFramePosition,
}

/// A frame index resolved against a [`ProfileReader`](super::reader::ProfileReader).
///
/// String fields borrow the reader's string table, so resolving frames does not
/// allocate. Missing optional positions are represented as `None` instead of
/// the on-disk negative sentinel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ResolvedFrame<'a> {
    /// Python, native, or kernel frame domain.
    pub kind: FrameKind,
    /// Source file or native module path.
    pub file_name: &'a str,
    /// Python or native function name.
    pub func_name: &'a str,
    /// Source line, or a negative value when unavailable. Line zero is valid.
    pub line: i32,
    /// End source line, when available.
    pub end_line: Option<i32>,
    /// Start source column, when available.
    pub column: Option<i32>,
    /// End source column, when available.
    pub end_column: Option<i32>,
    /// Python bytecode opcode, when captured.
    pub opcode: Option<u8>,
}

impl ResolvedFrame<'_> {
    /// Return whether this is a native frame.
    #[inline]
    #[must_use]
    pub fn is_native(&self) -> bool {
        matches!(self.kind, FrameKind::Native | FrameKind::Kernel)
    }

    /// Return whether this is a synthetic Python frame.
    #[inline]
    #[must_use]
    pub(crate) fn is_synthetic(&self) -> bool {
        self.kind == FrameKind::Python && self.file_name == SYNTHETIC_FILENAME
    }
}

impl ProfileFrame {
    /// Create a new profile frame with full position info and an explicit kind.
    #[inline]
    #[must_use]
    pub(super) fn with_position_and_kind(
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
#[derive(Clone, Debug, PartialEq)]
pub struct ProfileSample {
    /// Thread identifier (native thread ID).
    pub thread_id: NativeThreadId,
    /// Positive process ID.
    pub process_id: ProfileProcessId,
    /// Timestamp in microseconds (absolute, not delta).
    pub timestamp_us: u64,
    /// Thread status flags.
    pub status: ThreadStatus,
    /// Frame indices in root-to-leaf order.
    pub frames: Arc<[u32]>,
}

/// Borrowed view of a decoded sample, used by the lending cursor.
///
/// Frame indices reference internal decoder state and are valid until
/// the next call to [`SampleCursor::next_sample`](super::reader::SampleCursor::next_sample).
/// Call [`to_owned()`](Self::to_owned) to create an independent
/// [`ProfileSample`] when the data must outlive the iterator.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SampleRef<'a> {
    /// Thread identifier.
    pub thread_id: NativeThreadId,
    /// Process identity (OS process ID as u32).
    pub process_id: ProfileProcessId,
    /// Timestamp in microseconds (absolute).
    pub timestamp_us: u64,
    /// Thread status flags.
    pub status: ThreadStatus,
    /// Frame indices in root-to-leaf order, borrowed from decoder state.
    pub frames: &'a [u32],
}

/// Borrowed view of a decoded REPEAT record chunk.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RepeatRunRef<'a> {
    /// Thread identifier.
    pub thread_id: NativeThreadId,
    /// Process identity (OS process ID as u32).
    pub process_id: ProfileProcessId,
    /// Shared frame indices in root-to-leaf order, borrowed from decoder state.
    pub frames: &'a [u32],
    /// Logical samples contained in this chunk of the REPEAT run.
    pub entries: &'a [DecodedSample],
}

/// Borrowed replay-facing view of a decoded record.
#[derive(Clone, Copy, Debug, PartialEq)]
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

    #[test]
    fn status_counts_record_each_flag() {
        let mut counts = StatusCounts::default();
        counts.record(
            ThreadStatus::HAS_GIL
                | ThreadStatus::GIL_REQUESTED
                | ThreadStatus::ON_CPU
                | ThreadStatus::UNKNOWN
                | ThreadStatus::HAS_EXCEPTION
                | ThreadStatus::IN_GC,
        );
        counts.record(ThreadStatus::empty());

        assert_eq!(counts.total_samples, 2);
        assert_eq!(counts.gil_held, 1);
        assert_eq!(counts.gil_requested, 1);
        assert_eq!(counts.on_cpu, 1);
        assert_eq!(counts.cpu_unknown, 1);
        assert_eq!(counts.has_exception, 1);
        assert_eq!(counts.gc_samples, 1);
    }
}
