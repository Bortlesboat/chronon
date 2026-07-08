//! Error types for binary profile format operations.

use std::io;

/// Error type for binary profile format operations.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// I/O error during file operations.
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    /// Invalid magic number in file header.
    #[error("invalid magic: expected 0x{expected:08X}, found 0x{found:08X}")]
    InvalidMagic { expected: u32, found: u32 },
    /// Unsupported format version.
    #[error("unsupported format version: {version}")]
    UnsupportedVersion { version: u32 },
    /// Invalid or truncated varint.
    #[error("invalid or truncated varint")]
    InvalidVarint,
    /// Invalid stack encoding byte.
    #[error("invalid stack encoding: 0x{byte:02X}")]
    InvalidEncoding { byte: u8 },
    /// Invalid string index reference.
    #[error("invalid string index {index} (table has {count} entries)")]
    InvalidStringIndex { index: u32, count: u32 },
    /// Invalid frame index reference.
    #[error("invalid frame index {index} (table has {count} entries)")]
    InvalidFrameIndex { index: u32, count: u32 },
    #[error("invalid native thread ID {value}")]
    InvalidThreadId { value: u64 },
    #[error("invalid process ID {value}")]
    InvalidProcessId { value: i64 },
    /// Invalid UTF-8 in string table.
    #[error("invalid UTF-8 in string table: {0}")]
    InvalidUtf8(#[source] std::str::Utf8Error),
    /// Invalid UTF-8 in an owned string-table entry.
    #[error("invalid UTF-8 in string table: {0}")]
    InvalidOwnedUtf8(#[source] std::string::FromUtf8Error),
    /// File is truncated or corrupted.
    #[error("unexpected end of file")]
    UnexpectedEof,
    /// Decompression failed.
    #[error("decompression failed: {0}")]
    Decompression(#[source] io::Error),
    /// File size mismatch.
    #[error("file size mismatch: expected {expected}, actual {actual}")]
    FileSizeMismatch { expected: u64, actual: u64 },
    /// Invalid file layout (offsets/sizes are inconsistent).
    #[error("invalid file layout: {0}")]
    InvalidLayout(&'static str),
    /// Unsupported compression type in file header.
    #[error("unsupported compression type: {code}")]
    UnsupportedCompression { code: u32 },
    /// A suffix record references more shared frames than exist.
    #[error("shared frame count {shared_count} exceeds previous stack depth {stack_depth}")]
    SharedFramesExceedStack {
        shared_count: usize,
        stack_depth: usize,
    },
    /// A pop/push record removes more frames than exist.
    #[error("pop count {pop_count} exceeds stack depth {stack_depth}")]
    PopCountExceedsStack {
        pop_count: usize,
        stack_depth: usize,
    },
    /// An integer value cannot be represented by the on-disk format.
    #[error("{0} exceeds the supported range")]
    IntegerOverflow(&'static str),
    /// An encoded allocation exceeds the supported resource limit.
    #[error("{0} exceeds the supported limit")]
    ResourceLimit(&'static str),
}

impl From<Error> for io::Error {
    fn from(error: Error) -> Self {
        match error {
            Error::Io(error) => error,
            error => Self::other(error),
        }
    }
}

/// Result type alias for binary profile operations.
pub type Result<T> = std::result::Result<T, Error>;
