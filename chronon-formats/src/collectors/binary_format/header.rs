//! Binary profile format header and footer structures.
//!
//! The header is 64 bytes at the start of the file, the footer is 32 bytes at the end.
//! Both use little-endian byte order with endianness detection via the magic number.

use std::io::{Read, Seek, SeekFrom, Write};

use super::error::{Error, Result};

/// File magic number: "TACH" = 0x54414348 in little-endian.
pub const MAGIC: u32 = 0x5441_4348;

/// Byte-swapped magic for endianness detection.
pub const MAGIC_SWAPPED: u32 = 0x4843_4154;

/// Current format version.
///
/// Version history:
///   v1: Initial format (no longer supported).
///   v2: Added opcode field to frame table.
///   v3: Added frame kind byte to frame table so replay preserves Python/native identity.
///
/// Versioning policy: bump `VERSION` for any frame-table or sample layout change.
/// Advance `MIN_SUPPORTED_VERSION` when backward-compatible reading of older
/// versions becomes unmaintainable or introduces correctness risk.
pub const VERSION: u32 = 3;
/// Oldest frame-table version that is still supported for reading.
pub const MIN_SUPPORTED_VERSION: u32 = 2;

/// Header size in bytes.
pub const HEADER_SIZE: usize = 64;

/// Footer size in bytes.
pub const FOOTER_SIZE: usize = 32;

/// Compression type: no compression.
pub const COMPRESSION_NONE: u32 = 0;

/// Compression type: zstd compression.
pub const COMPRESSION_ZSTD: u32 = 1;

/// Compression type enum for type-safe handling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum CompressionType {
    /// No compression
    None = 0,
    /// Zstd compression
    Zstd = 1,
}

impl CompressionType {
    /// Convert from u32 format code.
    #[inline]
    #[must_use]
    pub fn from_u32(value: u32) -> Option<Self> {
        match value {
            COMPRESSION_NONE => Some(Self::None),
            COMPRESSION_ZSTD => Some(Self::Zstd),
            _ => None,
        }
    }

    /// Convert to u32 format code.
    #[inline]
    #[must_use]
    pub fn to_u32(self) -> u32 {
        self as u32
    }

    /// Get string representation.
    #[inline]
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Zstd => "zstd",
        }
    }
}

/// File header (64 bytes, packed layout).
///
/// Layout (all little-endian):
/// - Offset 0:  magic (4 bytes)
/// - Offset 4:  version (4 bytes)
/// - Offset 8:  `python_version` [major, minor, micro, reserved] (4 bytes)
/// - Offset 12: `start_timestamp_us` (8 bytes)
/// - Offset 20: `sample_interval_us` (8 bytes)
/// - Offset 28: `sample_count` (4 bytes)
/// - Offset 32: `thread_count` (4 bytes)
/// - Offset 36: `string_table_offset` (8 bytes)
/// - Offset 44: `frame_table_offset` (8 bytes)
/// - Offset 52: compression (4 bytes)
/// - Offset 56: reserved (8 bytes)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub magic: u32,
    pub version: u32,
    pub python_version: [u8; 4],
    pub start_timestamp_us: u64,
    pub sample_interval_us: u64,
    pub sample_count: u32,
    pub thread_count: u32,
    pub string_table_offset: u64,
    pub frame_table_offset: u64,
    pub compression: u32,
}

impl Header {
    /// Create a new header with default values.
    #[must_use]
    pub fn new() -> Self {
        Self {
            magic: MAGIC,
            version: VERSION,
            python_version: [0, 0, 0, 0],
            start_timestamp_us: 0,
            sample_interval_us: 0,
            sample_count: 0,
            thread_count: 0,
            string_table_offset: 0,
            frame_table_offset: 0,
            compression: COMPRESSION_NONE,
        }
    }

    /// Set the Python version.
    #[inline]
    pub fn set_python_version(&mut self, major: u8, minor: u8, micro: u8) {
        self.python_version = [major, minor, micro, 0];
    }

    /// Get Python version as (major, minor, micro).
    #[inline]
    #[must_use]
    pub fn python_version_tuple(&self) -> (u8, u8, u8) {
        (
            self.python_version[0],
            self.python_version[1],
            self.python_version[2],
        )
    }

    /// Read header from a reader and return (header, `needs_swap`).
    ///
    /// # Errors
    ///
    /// Returns an error if reading fails or the header is invalid.
    pub fn read<R: Read>(reader: &mut R) -> Result<(Self, bool)> {
        let mut buf = [0u8; HEADER_SIZE];
        reader.read_exact(&mut buf)?;

        // Check magic and determine endianness
        let magic = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let needs_swap = if magic == MAGIC {
            false
        } else if magic == MAGIC_SWAPPED {
            true
        } else {
            return Err(Error::InvalidMagic {
                expected: MAGIC,
                found: magic,
            });
        };

        let header = Self::from_bytes(&buf, needs_swap);

        if !(MIN_SUPPORTED_VERSION..=VERSION).contains(&header.version) {
            return Err(Error::UnsupportedVersion {
                version: header.version,
            });
        }

        Ok((header, needs_swap))
    }

    /// Parse header from bytes.
    fn from_bytes(buf: &[u8; HEADER_SIZE], needs_swap: bool) -> Self {
        let read_u32 = |offset: usize| -> u32 {
            let val = u32::from_le_bytes([
                buf[offset],
                buf[offset + 1],
                buf[offset + 2],
                buf[offset + 3],
            ]);
            if needs_swap {
                val.swap_bytes()
            } else {
                val
            }
        };

        let read_u64 = |offset: usize| -> u64 {
            let val = u64::from_le_bytes([
                buf[offset],
                buf[offset + 1],
                buf[offset + 2],
                buf[offset + 3],
                buf[offset + 4],
                buf[offset + 5],
                buf[offset + 6],
                buf[offset + 7],
            ]);
            if needs_swap {
                val.swap_bytes()
            } else {
                val
            }
        };

        Self {
            magic: read_u32(0),
            version: read_u32(4),
            python_version: [buf[8], buf[9], buf[10], buf[11]],
            start_timestamp_us: read_u64(12),
            sample_interval_us: read_u64(20),
            sample_count: read_u32(28),
            thread_count: read_u32(32),
            string_table_offset: read_u64(36),
            frame_table_offset: read_u64(44),
            compression: read_u32(52),
        }
    }

    /// Write header to a writer.
    ///
    /// # Errors
    ///
    /// Returns an error if writing fails.
    pub fn write<W: Write>(&self, writer: &mut W) -> Result<()> {
        let mut buf = [0u8; HEADER_SIZE];

        // Write fields at their offsets (little-endian)
        buf[0..4].copy_from_slice(&self.magic.to_le_bytes());
        buf[4..8].copy_from_slice(&self.version.to_le_bytes());
        buf[8..12].copy_from_slice(&self.python_version);
        buf[12..20].copy_from_slice(&self.start_timestamp_us.to_le_bytes());
        buf[20..28].copy_from_slice(&self.sample_interval_us.to_le_bytes());
        buf[28..32].copy_from_slice(&self.sample_count.to_le_bytes());
        buf[32..36].copy_from_slice(&self.thread_count.to_le_bytes());
        buf[36..44].copy_from_slice(&self.string_table_offset.to_le_bytes());
        buf[44..52].copy_from_slice(&self.frame_table_offset.to_le_bytes());
        buf[52..56].copy_from_slice(&self.compression.to_le_bytes());
        // buf[56..64] is reserved (zeros)

        writer.write_all(&buf)?;
        Ok(())
    }

    /// Write a placeholder header (all zeros) for later filling.
    ///
    /// # Errors
    ///
    /// Returns an error if writing fails.
    pub fn write_placeholder<W: Write>(writer: &mut W) -> Result<()> {
        let zeros = [0u8; HEADER_SIZE];
        writer.write_all(&zeros)?;
        Ok(())
    }
}

impl Default for Header {
    fn default() -> Self {
        Self::new()
    }
}

/// File footer (32 bytes).
///
/// Layout (all little-endian):
/// - Offset 0:  `string_count` (4 bytes)
/// - Offset 4:  `frame_count` (4 bytes)
/// - Offset 8:  `total_file_size` (8 bytes)
/// - Offset 16: checksum (16 bytes, reserved)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Footer {
    pub string_count: u32,
    pub frame_count: u32,
    pub total_file_size: u64,
    pub checksum: [u8; 16],
}

impl Footer {
    /// Create a new footer with given values.
    #[must_use]
    pub fn new(string_count: u32, frame_count: u32, total_file_size: u64) -> Self {
        Self {
            string_count,
            frame_count,
            total_file_size,
            checksum: [0; 16],
        }
    }

    /// Read footer from the end of a file.
    ///
    /// # Errors
    ///
    /// Returns an error if seeking or reading fails.
    pub fn read<R: Read + Seek>(reader: &mut R, needs_swap: bool) -> Result<Self> {
        // FOOTER_SIZE is a small constant that fits in i64
        let footer_offset = -(FOOTER_SIZE as i64);
        reader.seek(SeekFrom::End(footer_offset))?;

        let mut buf = [0u8; FOOTER_SIZE];
        reader.read_exact(&mut buf)?;

        Ok(Self::from_bytes(&buf, needs_swap))
    }

    /// Parse footer from bytes.
    fn from_bytes(buf: &[u8; FOOTER_SIZE], needs_swap: bool) -> Self {
        let read_u32 = |offset: usize| -> u32 {
            let val = u32::from_le_bytes([
                buf[offset],
                buf[offset + 1],
                buf[offset + 2],
                buf[offset + 3],
            ]);
            if needs_swap {
                val.swap_bytes()
            } else {
                val
            }
        };

        let read_u64 = |offset: usize| -> u64 {
            let val = u64::from_le_bytes([
                buf[offset],
                buf[offset + 1],
                buf[offset + 2],
                buf[offset + 3],
                buf[offset + 4],
                buf[offset + 5],
                buf[offset + 6],
                buf[offset + 7],
            ]);
            if needs_swap {
                val.swap_bytes()
            } else {
                val
            }
        };

        Self {
            string_count: read_u32(0),
            frame_count: read_u32(4),
            total_file_size: read_u64(8),
            checksum: [
                buf[16], buf[17], buf[18], buf[19], buf[20], buf[21], buf[22], buf[23], buf[24],
                buf[25], buf[26], buf[27], buf[28], buf[29], buf[30], buf[31],
            ],
        }
    }

    /// Write footer to a writer.
    ///
    /// # Errors
    ///
    /// Returns an error if writing fails.
    pub fn write<W: Write>(&self, writer: &mut W) -> Result<()> {
        let mut buf = [0u8; FOOTER_SIZE];

        buf[0..4].copy_from_slice(&self.string_count.to_le_bytes());
        buf[4..8].copy_from_slice(&self.frame_count.to_le_bytes());
        buf[8..16].copy_from_slice(&self.total_file_size.to_le_bytes());
        buf[16..32].copy_from_slice(&self.checksum);

        writer.write_all(&buf)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn test_header_roundtrip() {
        let mut header = Header::new();
        header.set_python_version(3, 12, 0);
        header.start_timestamp_us = 1_234_567_890;
        header.sample_interval_us = 1000;
        header.sample_count = 42;
        header.thread_count = 2;
        header.string_table_offset = 1000;
        header.frame_table_offset = 2000;
        header.compression = COMPRESSION_ZSTD;

        let mut buf = Vec::new();
        header.write(&mut buf).unwrap();
        assert_eq!(buf.len(), HEADER_SIZE);

        let mut cursor = Cursor::new(&buf);
        let (read_header, needs_swap) = Header::read(&mut cursor).unwrap();

        assert!(!needs_swap);
        assert_eq!(read_header, header);
    }

    #[test]
    fn test_footer_roundtrip() {
        let footer = Footer::new(100, 200, 5000);

        let mut buf = Vec::new();
        footer.write(&mut buf).unwrap();
        assert_eq!(buf.len(), FOOTER_SIZE);

        // Simulate a file with just header + footer
        let mut file_buf = vec![0u8; HEADER_SIZE];
        file_buf.extend_from_slice(&buf);

        let mut cursor = Cursor::new(&file_buf);
        let read_footer = Footer::read(&mut cursor, false).unwrap();

        assert_eq!(read_footer, footer);
    }
}
