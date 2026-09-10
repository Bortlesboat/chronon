//! Binary profile format header and footer structures.
//!
//! The header is 64 bytes at the start of the file, the footer is 32 bytes at the end.
//! Both use little-endian byte order with endianness detection via the magic number.
use std::io::{Read, Seek, SeekFrom, Write};

use super::error::{Error, Result};
use super::fields::FieldBuf;
use super::varint::ReadCursor;

/// Numeric file magic `0x54414348`.
///
/// New little-endian files start with `HCAT`. Byte-swapped files start with `TACH`.
pub(super) const MAGIC: u32 = 0x5441_4348;

/// Byte-swapped magic for endianness detection.
const MAGIC_SWAPPED: u32 = 0x4843_4154;

/// Current format version, written into every new file.
///
/// Version 4 adds kernel frame identity and the optional capture-metadata
/// section pointed to by [`Header::metadata_offset`]. The reader also accepts
/// older versions down to [`MIN_SUPPORTED_VERSION`]; a version-3 file simply
/// has no metadata section (its `metadata_offset` reads back as 0).
pub(super) const VERSION: u32 = 4;

/// Oldest format version the reader still accepts.
///
/// Version 3 files predate the capture-metadata section but are otherwise
/// layout-compatible: bytes 56..64 were reserved zeros, which decode as a zero
/// `metadata_offset` (no metadata).
pub(super) const MIN_SUPPORTED_VERSION: u32 = 3;

/// Header size in bytes.
pub(super) const HEADER_SIZE: usize = 64;

/// Footer size in bytes.
pub(super) const FOOTER_SIZE: usize = 32;

/// Compression type: no compression.
pub(super) const COMPRESSION_NONE: u32 = 0;

/// Compression type: zstd compression.
pub(super) const COMPRESSION_ZSTD: u32 = 1;

/// File header (64 bytes, packed layout).
///
/// Layout (all little-endian):
/// - Offset 0:  magic (4 bytes)
/// - Offset 4:  version (4 bytes)
/// - Offset 8:  `python_version` (`major`, `minor`, `micro`, `reserved`) (4 bytes)
/// - Offset 12: `start_timestamp_us` (8 bytes)
/// - Offset 20: `sample_interval_us` (8 bytes)
/// - Offset 28: `sample_count` (4 bytes)
/// - Offset 32: `thread_count` (4 bytes)
/// - Offset 36: `string_table_offset` (8 bytes)
/// - Offset 44: `frame_table_offset` (8 bytes)
/// - Offset 52: compression (4 bytes)
/// - Offset 56: `metadata_offset` (8 bytes; 0 = no capture-metadata section)
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Header {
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
    /// File offset of the capture-metadata section, or 0 when absent.
    ///
    /// When non-zero it points between the frame table and the footer. Version-3
    /// files always read back 0 here (the bytes were reserved zeros).
    pub metadata_offset: u64,
}

impl Header {
    /// Create a new header with default values.
    #[must_use]
    pub(super) fn new() -> Self {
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
            metadata_offset: 0,
        }
    }

    /// Set the Python version.
    #[inline]
    pub(super) fn set_python_version(&mut self, major: u8, minor: u8, micro: u8) {
        self.python_version = [major, minor, micro, 0];
    }

    /// Get Python version as (major, minor, micro).
    #[inline]
    #[must_use]
    pub(super) fn python_version_tuple(&self) -> (u8, u8, u8) {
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
    pub(super) fn read<R: Read>(reader: &mut R) -> Result<(Self, bool)> {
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

        let header = Self::from_bytes(&buf, needs_swap)?;

        if header.version < MIN_SUPPORTED_VERSION || header.version > VERSION {
            return Err(Error::UnsupportedVersion {
                version: header.version,
            });
        }

        Ok((header, needs_swap))
    }

    /// Parse header from bytes.
    fn from_bytes(buf: &[u8; HEADER_SIZE], needs_swap: bool) -> Result<Self> {
        let mut cursor = ReadCursor::new(buf);
        let mut fields = FieldBuf::new(&mut cursor, needs_swap);

        Ok(Self {
            magic: fields.read_u32()?,
            version: fields.read_u32()?,
            python_version: fields.read_array()?,
            start_timestamp_us: fields.read_u64()?,
            sample_interval_us: fields.read_u64()?,
            sample_count: fields.read_u32()?,
            thread_count: fields.read_u32()?,
            string_table_offset: fields.read_u64()?,
            frame_table_offset: fields.read_u64()?,
            compression: fields.read_u32()?,
            metadata_offset: fields.read_u64()?,
        })
    }

    /// Write header to a writer.
    ///
    /// # Errors
    ///
    /// Returns an error if writing fails.
    pub(super) fn write<W: Write>(&self, writer: &mut W) -> Result<()> {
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
        buf[56..64].copy_from_slice(&self.metadata_offset.to_le_bytes());

        writer.write_all(&buf)?;
        Ok(())
    }

    /// Write a placeholder header (all zeros) for later filling.
    ///
    /// # Errors
    ///
    /// Returns an error if writing fails.
    pub(super) fn write_placeholder<W: Write>(writer: &mut W) -> Result<()> {
        let zeros = [0u8; HEADER_SIZE];
        writer.write_all(&zeros)?;
        Ok(())
    }
}

/// File footer (32 bytes).
///
/// Layout (all little-endian):
/// - Offset 0:  `string_count` (4 bytes)
/// - Offset 4:  `frame_count` (4 bytes)
/// - Offset 8:  `total_file_size` (8 bytes)
/// - Offset 16: checksum (16 bytes, reserved)
#[derive(Debug, PartialEq)]
pub(super) struct Footer {
    pub(super) string_count: u32,
    pub(super) frame_count: u32,
    pub(super) total_file_size: u64,
    checksum: [u8; 16],
}

impl Footer {
    /// Create a new footer with given values.
    #[must_use]
    pub(super) fn new(string_count: u32, frame_count: u32, total_file_size: u64) -> Self {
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
    pub(super) fn read<R: Read + Seek>(reader: &mut R, needs_swap: bool) -> Result<Self> {
        // FOOTER_SIZE is a small constant that fits in i64
        let footer_offset = -(FOOTER_SIZE as i64);
        reader.seek(SeekFrom::End(footer_offset))?;

        let mut buf = [0u8; FOOTER_SIZE];
        reader.read_exact(&mut buf)?;

        Self::from_bytes(&buf, needs_swap)
    }

    /// Parse footer from bytes.
    fn from_bytes(buf: &[u8; FOOTER_SIZE], needs_swap: bool) -> Result<Self> {
        let mut cursor = ReadCursor::new(buf);
        let mut fields = FieldBuf::new(&mut cursor, needs_swap);

        Ok(Self {
            string_count: fields.read_u32()?,
            frame_count: fields.read_u32()?,
            total_file_size: fields.read_u64()?,
            checksum: fields.read_array()?,
        })
    }

    /// Write footer to a writer.
    ///
    /// # Errors
    ///
    /// Returns an error if writing fails.
    pub(super) fn write<W: Write>(&self, writer: &mut W) -> Result<()> {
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
        header.metadata_offset = 3000;

        let mut buf = Vec::new();
        header.write(&mut buf).unwrap();
        assert_eq!(buf.len(), HEADER_SIZE);

        let mut cursor = Cursor::new(&buf);
        let (read_header, needs_swap) = Header::read(&mut cursor).unwrap();

        assert!(!needs_swap);
        assert_eq!(read_header, header);
    }

    #[test]
    fn accepts_supported_profile_versions() {
        for version in [MIN_SUPPORTED_VERSION, VERSION] {
            let mut header = Header::new();
            header.version = version;
            let mut buf = Vec::new();
            header.write(&mut buf).unwrap();

            let (decoded, needs_swap) = Header::read(&mut Cursor::new(buf)).unwrap();

            assert_eq!(decoded.version, version);
            assert!(!needs_swap);
        }
    }

    #[test]
    fn rejects_unsupported_profile_versions() {
        for version in [MIN_SUPPORTED_VERSION - 1, VERSION + 1] {
            let mut header = Header::new();
            header.version = version;
            let mut buf = Vec::new();
            header.write(&mut buf).unwrap();

            let error = Header::read(&mut Cursor::new(buf)).unwrap_err();

            assert!(
                matches!(error, Error::UnsupportedVersion { version: found } if found == version)
            );
        }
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

    #[test]
    fn cross_endian_header_and_footer_roundtrip() {
        let mut header = Header::new();
        header.set_python_version(3, 15, 2);
        header.start_timestamp_us = 0x0102_0304_0506_0708;
        header.sample_interval_us = 0x1112_1314_1516_1718;
        header.sample_count = 0x2122_2324;
        header.thread_count = 0x3132_3334;
        header.string_table_offset = 0x4142_4344_4546_4748;
        header.frame_table_offset = 0x5152_5354_5556_5758;
        header.compression = COMPRESSION_ZSTD;
        header.metadata_offset = 0x6162_6364_6566_6768;

        let mut header_bytes = Vec::new();
        header.write(&mut header_bytes).unwrap();
        for range in [
            0..4,
            4..8,
            12..20,
            20..28,
            28..32,
            32..36,
            36..44,
            44..52,
            52..56,
            56..64,
        ] {
            header_bytes[range].reverse();
        }

        let (decoded_header, needs_swap) = Header::read(&mut Cursor::new(header_bytes)).unwrap();
        assert!(needs_swap);
        assert_eq!(decoded_header, header);

        let footer = Footer::new(0x6162_6364, 0x7172_7374, 0x8182_8384_8586_8788);
        let mut footer_bytes = Vec::new();
        footer.write(&mut footer_bytes).unwrap();
        for range in [0..4, 4..8, 8..16] {
            footer_bytes[range].reverse();
        }

        let decoded_footer = Footer::read(&mut Cursor::new(footer_bytes), true).unwrap();
        assert_eq!(decoded_footer, footer);
    }
}
