//! String and frame table encoding/decoding.
//!
//! String table: sequential length-prefixed UTF-8 strings.
//! Frame table: sequential (`file_idx`, `func_idx`, lineno) tuples as varints.

use std::io::{self, Read};

use super::error::{Error, Result};
use super::types::{FrameKind, ProfileFrame, ProfileFramePosition};
use super::varint;
use super::varint::ReadCursor;
use super::VERSION;

// Varint encoding constants
const VARINT_DATA_MASK: u8 = 0x7F; // Mask for extracting 7 data bits
const VARINT_CONTINUATION_BIT: u8 = 0x80; // Continuation bit
const VARINT_SHIFT_BITS: u32 = 7; // Bits to shift per byte
const MAX_VARINT_SHIFT: u32 = 64; // Maximum shift before overflow

/// Read the string table from a byte slice.
///
/// Each string is stored as: [length: varint][utf8_bytes: length]
///
/// # Errors
/// Returns an error if a varint is invalid, data is truncated, or a string is not valid UTF-8.
pub fn read_string_table(data: &[u8], count: u32) -> Result<Vec<String>> {
    let mut strings = Vec::with_capacity(count as usize);
    let mut cursor = ReadCursor::new(data);

    for _ in 0..count {
        let len = varint::decode_u32(&mut cursor)? as usize;
        let bytes = cursor.read_bytes(len)?;
        let s = std::str::from_utf8(bytes).map_err(|_| Error::InvalidUtf8)?;
        strings.push(s.to_owned());
    }

    Ok(strings)
}

fn read_exact_or_eof<R: Read>(reader: &mut R, buf: &mut [u8]) -> Result<()> {
    reader.read_exact(buf).map_err(|e| {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            Error::UnexpectedEof
        } else {
            Error::Io(e)
        }
    })
}

fn decode_u32_from_reader<R: Read>(reader: &mut R) -> Result<u32> {
    let mut result: u64 = 0;
    let mut shift = 0;
    let mut one = [0u8; 1];

    loop {
        if let Err(e) = reader.read_exact(&mut one) {
            return if e.kind() == io::ErrorKind::UnexpectedEof {
                Err(Error::InvalidVarint)
            } else {
                Err(Error::Io(e))
            };
        }

        let byte = one[0];
        result |= u64::from(byte & VARINT_DATA_MASK) << shift;

        if (byte & VARINT_CONTINUATION_BIT) == 0 {
            if result > u64::from(u32::MAX) {
                return Err(Error::InvalidVarint);
            }
            // Validated above: result <= u32::MAX
            return Ok(result as u32);
        }

        shift += VARINT_SHIFT_BITS;
        if shift >= MAX_VARINT_SHIFT {
            return Err(Error::InvalidVarint);
        }
    }
}

fn decode_i32_from_reader<R: Read>(reader: &mut R) -> Result<i32> {
    let zigzag = decode_u32_from_reader(reader)?;
    Ok(((zigzag >> 1) as i32) ^ -((zigzag & 1) as i32))
}

/// Read the string table from a streaming reader.
///
/// Each string is stored as: [length: varint][utf8_bytes: length]
pub fn read_string_table_from_reader<R: Read>(reader: &mut R, count: u32) -> Result<Vec<String>> {
    let mut strings = Vec::with_capacity(count as usize);
    let mut bytes = Vec::new();

    for _ in 0..count {
        // String length fits in usize on supported targets
        let len = decode_u32_from_reader(reader)? as usize;
        bytes.resize(len, 0);
        read_exact_or_eof(reader, &mut bytes[..])?;
        let s = std::str::from_utf8(&bytes).map_err(|_| Error::InvalidUtf8)?;
        strings.push(s.to_owned());
    }

    Ok(strings)
}

/// Write strings to a buffer as a string table.
///
/// Returns the number of bytes written.
pub fn write_string_table(strings: &[String], buf: &mut Vec<u8>) -> usize {
    let start = buf.len();

    for s in strings {
        // String length fits in u32
        let len = s.len() as u32;
        varint::write_u32(buf, len);
        buf.extend_from_slice(s.as_bytes());
    }

    buf.len() - start
}

use super::types::OPCODE_NONE;

#[derive(Clone, Copy)]
struct EncodedFramePosition {
    lineno: i32,
    end_lineno_delta: i32,
    column: i32,
    end_column_delta: i32,
    opcode_byte: u8,
}

impl EncodedFramePosition {
    #[inline]
    fn decode(self) -> ProfileFramePosition {
        let Self {
            lineno,
            end_lineno_delta,
            column,
            end_column_delta,
            opcode_byte,
        } = self;

        ProfileFramePosition {
            lineno,
            end_lineno: if lineno < 0 {
                -1
            } else {
                lineno + end_lineno_delta
            },
            column,
            end_column: if column < 0 {
                -1
            } else {
                column + end_column_delta
            },
            opcode: (opcode_byte != OPCODE_NONE).then_some(opcode_byte),
        }
    }
}

/// Decode a `FrameKind` byte, returning `FrameKind::Python` for v2 files.
#[inline]
fn decode_frame_kind(kind_byte: Option<u8>) -> Result<FrameKind> {
    match kind_byte {
        Some(b) => {
            FrameKind::from_byte(b).ok_or(Error::InvalidLayout("invalid frame kind in frame table"))
        }
        None => Ok(FrameKind::Python),
    }
}

/// Read the frame table from a byte slice (defaults to current VERSION).
///
/// This wrapper always uses the latest format version. It is only
/// exposed for unit tests; production code should call
/// `read_frame_table_with_version` with the version from the file header.
#[cfg(test)]
pub fn read_frame_table(data: &[u8], count: u32) -> Result<Vec<ProfileFrame>> {
    read_frame_table_with_version(data, count, VERSION)
}

/// Read the frame table for a specific on-disk format version.
pub fn read_frame_table_with_version(
    data: &[u8],
    count: u32,
    version: u32,
) -> Result<Vec<ProfileFrame>> {
    let mut frames = Vec::with_capacity(count as usize);
    let mut cursor = ReadCursor::new(data);

    for _ in 0..count {
        let file_name_idx = varint::decode_u32(&mut cursor)?;
        let func_name_idx = varint::decode_u32(&mut cursor)?;
        let lineno = varint::decode_i32(&mut cursor)?;
        let end_lineno_delta = varint::decode_i32(&mut cursor)?;
        let column = varint::decode_i32(&mut cursor)?;
        let end_column_delta = varint::decode_i32(&mut cursor)?;
        let opcode_byte = cursor.read_u8()?;

        let kind_byte = if version >= 3 {
            Some(cursor.read_u8()?)
        } else {
            None
        };
        let kind = decode_frame_kind(kind_byte)?;

        frames.push(ProfileFrame::with_position_and_kind(
            file_name_idx,
            func_name_idx,
            EncodedFramePosition {
                lineno,
                end_lineno_delta,
                column,
                end_column_delta,
                opcode_byte,
            }
            .decode(),
            kind,
        ));
    }

    Ok(frames)
}

/// Read the frame table from a streaming reader (defaults to current VERSION).
///
/// This wrapper always uses the latest format version. It is only
/// exposed for unit tests; production code should call
/// `read_frame_table_from_reader_with_version` with the version from the file header.
#[cfg(test)]
pub fn read_frame_table_from_reader<R: Read>(
    reader: &mut R,
    count: u32,
) -> Result<Vec<ProfileFrame>> {
    read_frame_table_from_reader_with_version(reader, count, VERSION)
}

/// Read the frame table from a streaming reader for a specific version.
pub fn read_frame_table_from_reader_with_version<R: Read>(
    reader: &mut R,
    count: u32,
    version: u32,
) -> Result<Vec<ProfileFrame>> {
    let mut frames = Vec::with_capacity(count as usize);

    for _ in 0..count {
        let file_name_idx = decode_u32_from_reader(reader)?;
        let func_name_idx = decode_u32_from_reader(reader)?;
        let lineno = decode_i32_from_reader(reader)?;
        let end_lineno_delta = decode_i32_from_reader(reader)?;
        let column = decode_i32_from_reader(reader)?;
        let end_column_delta = decode_i32_from_reader(reader)?;

        let mut opcode_buf = [0u8; 1];
        read_exact_or_eof(reader, &mut opcode_buf)?;
        let opcode_byte = opcode_buf[0];

        let kind_byte = if version >= 3 {
            let mut kind_buf = [0u8; 1];
            read_exact_or_eof(reader, &mut kind_buf)?;
            Some(kind_buf[0])
        } else {
            None
        };
        let kind = decode_frame_kind(kind_byte)?;

        frames.push(ProfileFrame::with_position_and_kind(
            file_name_idx,
            func_name_idx,
            EncodedFramePosition {
                lineno,
                end_lineno_delta,
                column,
                end_column_delta,
                opcode_byte,
            }
            .decode(),
            kind,
        ));
    }

    Ok(frames)
}

/// Write frames to a buffer as a frame table.
///
/// Each frame is stored as:
/// [`file_idx`: varint][func_idx: varint][lineno: zigzag][end_lineno_delta: zigzag][column: zigzag][end_column_delta: zigzag][opcode: u8]
///
/// Delta encoding: stores (`end_lineno` - lineno) and (`end_column` - column) instead of absolute values.
/// This is more efficient since deltas are typically small (0 for single-line, ~5-20 for column width).
/// Returns the number of bytes written.
pub fn write_frame_table(frames: &[ProfileFrame], buf: &mut Vec<u8>) -> usize {
    write_frame_table_with_version(frames, buf, VERSION)
}

/// Write frames to a buffer for a specific on-disk format version.
pub fn write_frame_table_with_version(
    frames: &[ProfileFrame],
    buf: &mut Vec<u8>,
    version: u32,
) -> usize {
    let start = buf.len();

    for frame in frames {
        varint::write_u32(buf, frame.file_name_idx);
        varint::write_u32(buf, frame.func_name_idx);
        varint::write_i32(buf, frame.position.lineno);

        // Delta encode end_lineno (0 if lineno is sentinel -1)
        let end_lineno_delta = if frame.position.lineno < 0 {
            0
        } else {
            frame.position.end_lineno - frame.position.lineno
        };
        varint::write_i32(buf, end_lineno_delta);

        varint::write_i32(buf, frame.position.column);

        // Delta encode end_column (0 if column is sentinel -1)
        let end_column_delta = if frame.position.column < 0 {
            0
        } else {
            frame.position.end_column - frame.position.column
        };
        varint::write_i32(buf, end_column_delta);

        // Write opcode byte (255 = None)
        buf.push(frame.position.opcode.unwrap_or(OPCODE_NONE));
        if version >= 3 {
            buf.push(frame.kind.as_byte());
        }
    }

    buf.len() - start
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_string_table_roundtrip() {
        let strings = vec![
            "test.py".to_string(),
            "main".to_string(),
            "helper_function".to_string(),
            String::new(), // empty string
            "/path/to/file.py".to_string(),
        ];

        let mut buf = Vec::new();
        let written = write_string_table(&strings, &mut buf);
        assert!(written > 0);

        // Test array count fits in u32
        let count = strings.len() as u32;
        let decoded = read_string_table(&buf, count).unwrap();
        assert_eq!(decoded, strings);
    }

    #[test]
    fn test_frame_table_roundtrip() {
        let frames = vec![
            ProfileFrame::new(0, 1, 10),
            ProfileFrame::new(2, 3, -1), // synthetic frame
            ProfileFrame::with_position(4, 5, 10, 10, 5, 15, Some(100)), // with position
            ProfileFrame::with_position(100, 200, 12345, 12346, 0, 50, None),
        ];

        let mut buf = Vec::new();
        let written = write_frame_table(&frames, &mut buf);
        assert!(written > 0);

        // Test array count fits in u32
        let count = frames.len() as u32;
        let decoded = read_frame_table(&buf, count).unwrap();
        assert_eq!(decoded, frames);
    }

    #[test]
    fn test_string_table_utf8() {
        let strings = vec![
            "hello".to_string(),
            "こんにちは".to_string(), // Japanese
            "🦀".to_string(),         // emoji
        ];

        let mut buf = Vec::new();
        write_string_table(&strings, &mut buf);

        // Test array count fits in u32
        let count = strings.len() as u32;
        let decoded = read_string_table(&buf, count).unwrap();
        assert_eq!(decoded, strings);
    }

    #[test]
    fn test_string_table_truncated() {
        let mut buf = Vec::new();
        varint::write_u32(&mut buf, 100); // Length says 100 bytes
        buf.extend_from_slice(b"short"); // But only 5 bytes of data

        let result = read_string_table(&buf, 1);
        assert!(matches!(result, Err(Error::UnexpectedEof)));
    }

    #[test]
    fn test_string_table_varint_boundary_127() {
        // Length=127 fits in 1-byte varint (max single-byte value)
        let s = "a".repeat(127);
        let strings = vec![s.clone()];

        let mut buf = Vec::new();
        write_string_table(&strings, &mut buf);
        // 1 byte length + 127 bytes data = 128 bytes
        assert_eq!(buf.len(), 128);

        let decoded = read_string_table(&buf, 1).unwrap();
        assert_eq!(decoded[0], s);
    }

    #[test]
    fn test_string_table_invalid_utf8_incomplete() {
        // Invalid UTF-8: incomplete multibyte sequence
        let mut buf = Vec::new();
        varint::write_u32(&mut buf, 3);
        // Start of 3-byte UTF-8 sequence but missing continuation bytes
        buf.extend_from_slice(&[0xE2, 0x82, 0x28]); // Invalid: 0x28 is not a continuation byte

        let result = read_string_table(&buf, 1);
        assert!(matches!(result, Err(Error::InvalidUtf8)));
    }

    #[test]
    fn test_string_table_truncated_varint() {
        // Varint with continuation bit set but no more bytes
        let buf = vec![0x80]; // Continuation bit set, needs more bytes

        let result = read_string_table(&buf, 1);
        // Varint decoder returns InvalidVarint for truncated data
        assert!(matches!(result, Err(Error::InvalidVarint)));
    }

    #[test]
    fn test_frame_table_all_sentinels() {
        // All fields are sentinel values (-1)
        let frame = ProfileFrame::with_position(0, 0, -1, -1, -1, -1, None);
        let frames = vec![frame.clone()];

        let mut buf = Vec::new();
        write_frame_table(&frames, &mut buf);

        let decoded = read_frame_table(&buf, 1).unwrap();
        assert_eq!(decoded[0], frame);
    }

    #[test]
    fn test_frame_table_lineno_sentinel_column_real() {
        // lineno=-1 but column is real
        let frame = ProfileFrame::with_position(1, 2, -1, -1, 5, 10, Some(42));
        let frames = vec![frame.clone()];

        let mut buf = Vec::new();
        write_frame_table(&frames, &mut buf);

        let decoded = read_frame_table(&buf, 1).unwrap();
        assert_eq!(decoded[0], frame);
    }

    #[test]
    fn test_frame_table_negative_delta() {
        // end_lineno < lineno (negative delta)
        let frame = ProfileFrame::with_position(0, 0, 100, 90, 50, 40, None);
        let frames = vec![frame.clone()];

        let mut buf = Vec::new();
        write_frame_table(&frames, &mut buf);

        let decoded = read_frame_table(&buf, 1).unwrap();
        assert_eq!(decoded[0], frame);
    }

    #[test]
    fn test_frame_table_max_indices() {
        // Maximum file/func indices
        let frame = ProfileFrame::with_position(u32::MAX, u32::MAX, 1, 1, 0, 0, Some(1));
        let frames = vec![frame.clone()];

        let mut buf = Vec::new();
        write_frame_table(&frames, &mut buf);

        let decoded = read_frame_table(&buf, 1).unwrap();
        assert_eq!(decoded[0], frame);
    }

    #[test]
    fn test_frame_table_opcode_254() {
        // Opcode = 254 (valid, maximum before OPCODE_NONE)
        let frame = ProfileFrame::with_position(0, 0, 1, 1, 0, 0, Some(254));
        let frames = vec![frame.clone()];

        let mut buf = Vec::new();
        write_frame_table(&frames, &mut buf);

        let decoded = read_frame_table(&buf, 1).unwrap();
        assert_eq!(decoded[0], frame);
    }

    #[test]
    fn test_frame_table_opcode_none() {
        // Opcode = None (encoded as 255)
        let frame = ProfileFrame::with_position(0, 0, 1, 1, 0, 0, None);
        let frames = vec![frame.clone()];

        let mut buf = Vec::new();
        write_frame_table(&frames, &mut buf);

        // Verify that 255 (OPCODE_NONE) is written as the second-to-last byte
        // (last byte is the FrameKind byte in v3 format)
        let len = buf.len();
        assert_eq!(buf[len - 2], OPCODE_NONE);

        let decoded = read_frame_table(&buf, 1).unwrap();
        assert_eq!(decoded[0], frame);
    }

    #[test]
    fn test_frame_table_truncated_at_file_idx() {
        // EOF during first varint (file_idx)
        let buf = vec![0x80]; // Incomplete varint

        let result = read_frame_table(&buf, 1);
        // Varint decoder returns InvalidVarint for truncated data
        assert!(matches!(result, Err(Error::InvalidVarint)));
    }

    #[test]
    fn test_frame_table_truncated_at_opcode() {
        // EOF right before opcode byte
        let mut buf = Vec::new();
        varint::write_u32(&mut buf, 0); // file_idx
        varint::write_u32(&mut buf, 0); // func_idx
        varint::write_i32(&mut buf, 1); // lineno
        varint::write_i32(&mut buf, 0); // end_lineno_delta
        varint::write_i32(&mut buf, 0); // column
        varint::write_i32(&mut buf, 0); // end_column_delta
                                        // Missing opcode byte

        let result = read_frame_table(&buf, 1);
        assert!(matches!(result, Err(Error::UnexpectedEof)));
    }

    #[test]
    fn test_frame_table_mixed_sentinels() {
        // Various combinations of sentinel values
        let frames = vec![
            ProfileFrame::with_position(0, 0, -1, -1, -1, -1, None),
            ProfileFrame::with_position(1, 1, 10, 20, -1, -1, Some(50)),
            ProfileFrame::with_position(2, 2, -1, -1, 5, 15, None),
            ProfileFrame::with_position(3, 3, 100, 100, 0, 50, Some(0)),
        ];

        let mut buf = Vec::new();
        write_frame_table(&frames, &mut buf);

        let decoded = read_frame_table(&buf, 4).unwrap();
        assert_eq!(decoded, frames);
    }

    #[test]
    fn test_roundtrip_large_string_table() {
        // Stress test with 1000+ strings
        let strings: Vec<String> = (0..1000).map(|i| format!("string_number_{i:04}")).collect();

        let mut buf = Vec::new();
        write_string_table(&strings, &mut buf);

        let decoded = read_string_table(&buf, 1000).unwrap();
        assert_eq!(decoded, strings);
    }

    #[test]
    fn test_roundtrip_large_frame_table() {
        // Stress test with 1000+ frames
        let frames: Vec<ProfileFrame> = (0..1000)
            .map(|i| {
                ProfileFrame::with_position(
                    i as u32,
                    i as u32 * 2,
                    i % 1000,
                    i % 1000 + 5,
                    i % 100,
                    i % 100 + 20,
                    if i % 3 == 0 {
                        None
                    } else {
                        Some((i % 255) as u8)
                    },
                )
            })
            .collect();

        let mut buf = Vec::new();
        write_frame_table(&frames, &mut buf);

        let decoded = read_frame_table(&buf, 1000).unwrap();
        assert_eq!(decoded, frames);
    }

    #[test]
    fn test_string_table_count_mismatch_too_few() {
        // Provide more data than count specifies
        let strings = vec!["one".to_string(), "two".to_string(), "three".to_string()];

        let mut buf = Vec::new();
        write_string_table(&strings, &mut buf);

        // Only ask for 2 strings - should succeed but not read all data
        let decoded = read_string_table(&buf, 2).unwrap();
        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[0], "one");
        assert_eq!(decoded[1], "two");
    }

    #[test]
    fn test_string_table_count_mismatch_too_many() {
        // Ask for more strings than available
        let strings = vec!["only_one".to_string()];

        let mut buf = Vec::new();
        write_string_table(&strings, &mut buf);

        // Ask for 5 strings but only 1 exists
        // Varint decoder returns InvalidVarint when trying to read past data
        let result = read_string_table(&buf, 5);
        assert!(matches!(result, Err(Error::InvalidVarint)));
    }

    #[test]
    fn test_v2_frames_default_to_python_kind() {
        // Write frame table bytes using the v2 format (no FrameKind byte).
        let frames = vec![
            ProfileFrame::with_position_and_kind(
                0,
                1,
                ProfileFramePosition::line_only(10),
                FrameKind::Native,
            ),
            ProfileFrame::with_position(2, 3, 20, 25, 4, 10, Some(42)),
            ProfileFrame::with_position(4, 5, -1, -1, -1, -1, None),
        ];

        let mut buf = Vec::new();
        write_frame_table_with_version(&frames, &mut buf, 2);

        // Read back using version 2: all frames must have kind == FrameKind::Python
        // regardless of what was written, because v2 has no kind field.
        let decoded = read_frame_table_with_version(&buf, 3, 2).unwrap();
        for (i, frame) in decoded.iter().enumerate() {
            assert_eq!(
                frame.kind,
                FrameKind::Python,
                "frame {i} should default to Python kind when read as v2"
            );
        }

        // Verify that the position data still round-trips correctly.
        assert_eq!(decoded[0].file_name_idx, 0);
        assert_eq!(decoded[0].func_name_idx, 1);
        assert_eq!(decoded[0].position.lineno, 10);

        assert_eq!(decoded[1].position.lineno, 20);
        assert_eq!(decoded[1].position.end_lineno, 25);
        assert_eq!(decoded[1].position.column, 4);
        assert_eq!(decoded[1].position.end_column, 10);
        assert_eq!(decoded[1].position.opcode, Some(42));

        assert_eq!(decoded[2].position.lineno, -1);
        assert_eq!(decoded[2].position.opcode, None);
    }

    #[test]
    fn test_string_table_unicode_edge_cases() {
        // Various Unicode edge cases
        let strings = vec![
            String::new(),                    // empty
            "\u{0000}".to_string(),           // null character
            "\u{FEFF}".to_string(),           // BOM
            "\u{200B}".to_string(),           // zero-width space
            "\u{1F600}\u{1F601}".to_string(), // multiple emoji
            "a\u{0308}".to_string(),          // combining diaeresis
            "\u{10FFFF}".to_string(),         // max codepoint
        ];

        let mut buf = Vec::new();
        write_string_table(&strings, &mut buf);

        // Test array count fits in u32
        let count = strings.len() as u32;
        let decoded = read_string_table(&buf, count).unwrap();
        assert_eq!(decoded, strings);
    }
}
