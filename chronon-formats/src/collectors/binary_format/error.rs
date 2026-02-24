//! Error types for binary profile format operations.

use std::io;

/// Error type for binary profile format operations.
#[derive(Debug)]
pub enum Error {
    /// I/O error during file operations.
    Io(io::Error),
    /// Invalid magic number in file header.
    InvalidMagic { expected: u32, found: u32 },
    /// Unsupported format version.
    UnsupportedVersion { version: u32 },
    /// Invalid or truncated varint.
    InvalidVarint,
    /// Invalid stack encoding byte.
    InvalidEncoding { byte: u8 },
    /// Invalid string index reference.
    InvalidStringIndex { index: u32, count: u32 },
    /// Invalid frame index reference.
    InvalidFrameIndex { index: u32, count: u32 },
    /// Invalid UTF-8 in string table.
    InvalidUtf8,
    /// File is truncated or corrupted.
    UnexpectedEof,
    /// Decompression failed.
    #[cfg(feature = "compression")]
    Decompression(String),
    /// Compression not available (feature disabled).
    #[cfg(not(feature = "compression"))]
    CompressionNotAvailable,
    /// File size mismatch.
    FileSizeMismatch { expected: u64, actual: u64 },
    /// Invalid file layout (offsets/sizes are inconsistent).
    InvalidLayout(&'static str),
    /// Unsupported compression type in file header.
    UnsupportedCompression { code: u32 },
    /// Stack reconstruction error.
    StackError(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(e) => write!(f, "I/O error: {e}"),
            Error::InvalidMagic { expected, found } => {
                write!(
                    f,
                    "Invalid magic: expected 0x{expected:08X}, found 0x{found:08X}"
                )
            }
            Error::UnsupportedVersion { version } => {
                write!(f, "Unsupported format version: {version}")
            }
            Error::InvalidVarint => write!(f, "Invalid or truncated varint"),
            Error::InvalidEncoding { byte } => {
                write!(f, "Invalid stack encoding: 0x{byte:02X}")
            }
            Error::InvalidStringIndex { index, count } => {
                write!(
                    f,
                    "Invalid string index {index} (table has {count} entries)"
                )
            }
            Error::InvalidFrameIndex { index, count } => {
                write!(f, "Invalid frame index {index} (table has {count} entries)")
            }
            Error::InvalidUtf8 => write!(f, "Invalid UTF-8 in string table"),
            Error::UnexpectedEof => write!(f, "Unexpected end of file"),
            #[cfg(feature = "compression")]
            Error::Decompression(msg) => write!(f, "Decompression failed: {msg}"),
            #[cfg(not(feature = "compression"))]
            Error::CompressionNotAvailable => {
                write!(
                    f,
                    "Compression support not available (compile with 'compression' feature)"
                )
            }
            Error::FileSizeMismatch { expected, actual } => {
                write!(
                    f,
                    "File size mismatch: expected {expected}, actual {actual}"
                )
            }
            Error::InvalidLayout(msg) => write!(f, "Invalid file layout: {msg}"),
            Error::UnsupportedCompression { code } => {
                write!(f, "Unsupported compression type: {code}")
            }
            Error::StackError(msg) => write!(f, "Stack reconstruction error: {msg}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

/// Result type alias for binary profile operations.
pub type Result<T> = std::result::Result<T, Error>;
