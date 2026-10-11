//! String and frame table encoding/decoding.
//!
//! The string table contains length-prefixed UTF-8 strings. Each frame entry
//! contains two string indices, four signed position values, one opcode byte,
//! and one frame-kind byte.

use std::io::{BufReader, Read, Take, Write};

use super::error::{Error, Result};
use super::types::{FrameKind, ProfileFrame, ProfileFramePosition};
use super::varint;

/// Compressed v5 tables start with their decoded length. The payload is zstd
/// only when shorter than that length; otherwise it is the original table.
/// Uncompressed files store the table bytes directly.
pub(super) fn write_table_section(
    out: &mut impl Write,
    bytes: &[u8],
    compression: bool,
) -> Result<()> {
    if compression {
        out.write_all(&(bytes.len() as u64).to_le_bytes())?;
        let compressed = zstd::bulk::compress(bytes, 3)?;
        if compressed.len() < bytes.len() {
            out.write_all(&compressed)?;
            return Ok(());
        }
    }
    out.write_all(bytes)?;
    Ok(())
}

pub(super) fn read_table_section<R: Read, T>(
    section: &mut Take<R>,
    compression: bool,
    needs_swap: bool,
    parse: impl FnOnce(&mut Take<&mut dyn Read>) -> Result<T>,
) -> Result<T> {
    let raw_size = if compression {
        let mut bytes = [0; 8];
        read_exact_or_eof(section, &mut bytes)?;
        if needs_swap {
            u64::from_be_bytes(bytes)
        } else {
            u64::from_le_bytes(bytes)
        }
    } else {
        section.limit()
    };
    let stored_size = section.limit();
    if raw_size < stored_size {
        return Err(Error::InvalidLayout("table payload exceeds decoded size"));
    }
    let value = if raw_size == stored_size {
        read_complete_table(section, raw_size, parse)?
    } else {
        let mut decoder = zstd::stream::read::Decoder::new(&mut *section)?;
        // Level 3 uses at most a 2 MiB window. Allow 8 MiB without letting a
        // crafted frame header request an unbounded decompression window.
        decoder.window_log_max(23)?;
        let mut reader = BufReader::new(decoder);
        read_complete_table(&mut reader, raw_size, parse)?
    };
    if section.limit() != 0 {
        return Err(Error::UnexpectedEof);
    }
    Ok(value)
}

fn read_complete_table<T>(
    reader: &mut dyn Read,
    raw_size: u64,
    parse: impl FnOnce(&mut Take<&mut dyn Read>) -> Result<T>,
) -> Result<T> {
    let mut bounded = (&mut *reader).take(raw_size);
    let value = parse(&mut bounded)?;
    if bounded.limit() != 0 {
        return Err(Error::InvalidLayout("table has trailing decoded bytes"));
    }
    if bounded.into_inner().read(&mut [0])? != 0 {
        return Err(Error::InvalidLayout("table exceeds decoded size"));
    }
    Ok(value)
}

fn validate_table_count(count: u32, available_bytes: u64, minimum_entry_size: u64) -> Result<()> {
    if u64::from(count) > available_bytes / minimum_entry_size {
        return Err(Error::InvalidLayout("table count exceeds table size"));
    }
    Ok(())
}

fn table_vec<T>(count: u32) -> Result<Vec<T>> {
    let capacity = usize::try_from(count).map_err(|_| Error::ResourceLimit("table entry count"))?;
    let mut values = Vec::new();
    values
        .try_reserve_exact(capacity.min(4096))
        .map_err(|_| Error::ResourceLimit("table entry count"))?;
    Ok(values)
}

fn encoded_u32_len(value: u32) -> usize {
    let bits = u32::BITS - value.leading_zeros();
    bits.max(1).div_ceil(7) as usize
}

fn encoded_i32_len(value: i32) -> usize {
    let zigzag = ((value as u32) << 1) ^ ((value >> 31) as u32);
    encoded_u32_len(zigzag)
}

fn decode_i32_reader<R: Read>(reader: &mut R) -> Result<i32> {
    let zigzag = varint::decode_u32_reader(reader)?;
    Ok(((zigzag >> 1) as i32) ^ -((zigzag & 1) as i32))
}

pub(super) fn read_exact_or_eof<R: Read>(reader: &mut R, bytes: &mut [u8]) -> Result<()> {
    reader.read_exact(bytes).map_err(|error| {
        if error.kind() == std::io::ErrorKind::UnexpectedEof {
            Error::UnexpectedEof
        } else {
            Error::Io(error)
        }
    })
}

pub(super) fn read_u8<R: Read>(reader: &mut R) -> Result<u8> {
    let mut byte = [0];
    read_exact_or_eof(reader, &mut byte)?;
    Ok(byte[0])
}

pub(super) fn read_string<R: Read>(reader: &mut Take<R>) -> Result<String> {
    let len = varint::decode_u32_reader(reader)?;
    if u64::from(len) > reader.limit() {
        return Err(Error::UnexpectedEof);
    }
    // Fit short strings without read_to_end growing again just to check EOF.
    // Cap the initial allocation: compressed input can claim a much larger
    // string than it contains. Beyond this cap, grow only as bytes arrive.
    let mut bytes = Vec::with_capacity((len as usize).min(128));
    reader
        .by_ref()
        .take(u64::from(len))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 != u64::from(len) {
        return Err(Error::UnexpectedEof);
    }
    String::from_utf8(bytes).map_err(Error::InvalidOwnedUtf8)
}

pub(super) fn read_string_table_from_bounded_reader<R: Read>(
    reader: &mut std::io::Take<R>,
    count: u32,
) -> Result<Vec<String>> {
    validate_table_count(count, reader.limit(), 1)?;
    let mut strings = table_vec(count)?;
    for _ in 0..count {
        strings.push(read_string(reader)?);
    }
    Ok(strings)
}

/// Write strings to a buffer as a string table.
///
/// Returns the number of bytes written.
pub(super) fn write_string_table<T: AsRef<str>>(strings: &[T], buf: &mut Vec<u8>) -> Result<usize> {
    let start = buf.len();
    let additional = strings.iter().try_fold(0usize, |total, string| {
        let string = string.as_ref();
        let len = u32::try_from(string.len())
            .map_err(|_| Error::IntegerOverflow("string byte length"))?;
        total
            .checked_add(encoded_u32_len(len))
            .and_then(|size| size.checked_add(string.len()))
            .ok_or(Error::IntegerOverflow("string table size"))
    })?;
    buf.try_reserve(additional)
        .map_err(|_| Error::ResourceLimit("string table size"))?;

    for string in strings {
        let string = string.as_ref();
        let len = u32::try_from(string.len())
            .map_err(|_| Error::IntegerOverflow("string byte length"))?;
        append_length_prefixed_string(string, len, buf);
    }

    Ok(buf.len() - start)
}

pub(super) fn write_length_prefixed_string(value: &str, buf: &mut Vec<u8>) -> Result<()> {
    let len =
        u32::try_from(value.len()).map_err(|_| Error::IntegerOverflow("string byte length"))?;
    let additional = encoded_u32_len(len)
        .checked_add(value.len())
        .ok_or(Error::IntegerOverflow("string byte length"))?;
    buf.try_reserve(additional)
        .map_err(|_| Error::ResourceLimit("string byte length"))?;
    append_length_prefixed_string(value, len, buf);
    Ok(())
}

#[inline]
fn append_length_prefixed_string(value: &str, len: u32, buf: &mut Vec<u8>) {
    varint::write_u32(buf, len);
    buf.extend_from_slice(value.as_bytes());
}

use super::types::OPCODE_NONE;

struct EncodedFramePosition {
    lineno: i32,
    end_lineno_delta: i32,
    column: i32,
    end_column_delta: i32,
    opcode_byte: u8,
}

impl EncodedFramePosition {
    fn from_position(position: ProfileFramePosition) -> Result<Self> {
        let end_lineno_delta = if position.lineno < 0 {
            0
        } else {
            position
                .end_lineno
                .checked_sub(position.lineno)
                .ok_or(Error::IntegerOverflow("frame line delta"))?
        };
        let end_column_delta = if position.column < 0 {
            0
        } else {
            position
                .end_column
                .checked_sub(position.column)
                .ok_or(Error::IntegerOverflow("frame column delta"))?
        };
        Ok(Self {
            lineno: position.lineno,
            end_lineno_delta,
            column: position.column,
            end_column_delta,
            opcode_byte: position.opcode.unwrap_or(OPCODE_NONE),
        })
    }

    fn encoded_len(&self) -> usize {
        encoded_i32_len(self.lineno)
            + encoded_i32_len(self.end_lineno_delta)
            + encoded_i32_len(self.column)
            + encoded_i32_len(self.end_column_delta)
            + 1
    }

    fn write(&self, buf: &mut Vec<u8>) {
        varint::write_i32(buf, self.lineno);
        varint::write_i32(buf, self.end_lineno_delta);
        varint::write_i32(buf, self.column);
        varint::write_i32(buf, self.end_column_delta);
        buf.push(self.opcode_byte);
    }

    #[inline]
    fn decode(self) -> Result<ProfileFramePosition> {
        let Self {
            lineno,
            end_lineno_delta,
            column,
            end_column_delta,
            opcode_byte,
        } = self;

        let end_lineno = if lineno < 0 {
            -1
        } else {
            lineno
                .checked_add(end_lineno_delta)
                .ok_or(Error::IntegerOverflow("frame end line"))?
        };
        let end_column = if column < 0 {
            -1
        } else {
            column
                .checked_add(end_column_delta)
                .ok_or(Error::IntegerOverflow("frame end column"))?
        };

        Ok(ProfileFramePosition {
            lineno,
            end_lineno,
            column,
            end_column,
            opcode: (opcode_byte != OPCODE_NONE).then_some(opcode_byte),
        })
    }
}

#[inline]
fn decode_frame_kind(kind_byte: u8) -> Result<FrameKind> {
    FrameKind::from_byte(kind_byte).ok_or(Error::InvalidLayout("invalid frame kind in frame table"))
}

pub(super) fn read_frame_table_from_bounded_reader<R: Read>(
    reader: &mut std::io::Take<R>,
    count: u32,
) -> Result<Vec<ProfileFrame>> {
    validate_table_count(count, reader.limit(), 8)?;
    let mut frames = table_vec(count)?;
    for _ in 0..count {
        let file_name_idx = varint::decode_u32_reader(reader)?;
        let func_name_idx = varint::decode_u32_reader(reader)?;
        let lineno = decode_i32_reader(reader)?;
        let end_lineno_delta = decode_i32_reader(reader)?;
        let column = decode_i32_reader(reader)?;
        let end_column_delta = decode_i32_reader(reader)?;
        let opcode_byte = read_u8(reader)?;
        let kind = decode_frame_kind(read_u8(reader)?)?;

        let frame = ProfileFrame {
            file_name_idx,
            func_name_idx,
            position: EncodedFramePosition {
                lineno,
                end_lineno_delta,
                column,
                end_column_delta,
                opcode_byte,
            }
            .decode()?,
            kind,
        };
        frames.push(frame);
    }

    Ok(frames)
}

/// Write frames to a buffer as a frame table.
///
/// Each frame is stored as:
/// `[file_idx: varint][func_idx: varint][line: zigzag]`
/// `[end_line_delta: zigzag][column: zigzag][end_column_delta: zigzag]`
/// `[opcode: u8][kind: u8]`.
///
/// End positions are stored relative to their start. A negative start stores a
/// zero delta and decodes to the negative sentinel. Opcode 255 means no opcode.
/// The return value is the number of appended bytes.
pub(super) fn write_frame_table(frames: &[ProfileFrame], buf: &mut Vec<u8>) -> Result<usize> {
    let start = buf.len();
    // Validate every delta and reserve the full table before appending. An
    // error cannot leave a partial frame table in the caller's buffer.
    let additional = frames.iter().try_fold(0usize, |total, frame| {
        let position = EncodedFramePosition::from_position(frame.position)?;
        let frame_size = encoded_u32_len(frame.file_name_idx)
            + encoded_u32_len(frame.func_name_idx)
            + position.encoded_len()
            + 1;
        total
            .checked_add(frame_size)
            .ok_or(Error::IntegerOverflow("frame table size"))
    })?;
    buf.try_reserve(additional)
        .map_err(|_| Error::ResourceLimit("frame table size"))?;

    for frame in frames {
        let position = EncodedFramePosition::from_position(frame.position)?;
        varint::write_u32(buf, frame.file_name_idx);
        varint::write_u32(buf, frame.func_name_idx);
        position.write(buf);
        buf.push(frame.kind.as_byte());
    }

    Ok(buf.len() - start)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_string_table(data: &[u8], count: u32) -> Result<Vec<String>> {
        let mut reader = data.take(data.len() as u64);
        read_string_table_from_bounded_reader(&mut reader, count)
    }

    fn read_frame_table(data: &[u8], count: u32) -> Result<Vec<ProfileFrame>> {
        let mut reader = data.take(data.len() as u64);
        read_frame_table_from_bounded_reader(&mut reader, count)
    }

    #[test]
    fn empty_tables_do_not_buffer_declared_section_size() {
        let mut strings = std::io::empty().take(u64::MAX);
        assert!(read_string_table_from_bounded_reader(&mut strings, 0)
            .expect("empty string table")
            .is_empty());

        let mut frames = std::io::empty().take(u64::MAX);
        assert!(read_frame_table_from_bounded_reader(&mut frames, 0)
            .expect("empty frame table")
            .is_empty());
    }

    fn decode_section(bytes: &[u8], count: u32, swapped: bool) -> Result<Vec<String>> {
        let mut section = bytes.take(bytes.len() as u64);
        read_table_section(&mut section, true, swapped, |reader| {
            read_string_table_from_bounded_reader(reader, count)
        })
    }

    #[test]
    fn compressed_table_sections_roundtrip_including_raw_fallback() {
        for strings in [vec![], vec!["x".to_owned()], vec!["repeated".repeat(1000)]] {
            let mut raw = Vec::new();
            write_string_table(&strings, &mut raw).unwrap();
            let mut section = Vec::new();
            write_table_section(&mut section, &raw, true).unwrap();
            assert_eq!(
                decode_section(&section, strings.len() as u32, false).unwrap(),
                strings
            );
            section[..8].reverse();
            assert_eq!(
                decode_section(&section, strings.len() as u32, true).unwrap(),
                strings
            );
        }
    }

    #[test]
    fn compressed_table_rejects_truncation_and_incorrect_lengths() {
        let mut raw = Vec::new();
        write_string_table(&["repeated".repeat(1000)], &mut raw).unwrap();
        let mut section = Vec::new();
        write_table_section(&mut section, &raw, true).unwrap();
        assert!(section.len() < raw.len());
        for end in 0..section.len() {
            assert!(
                decode_section(&section[..end], 1, false).is_err(),
                "end={end}"
            );
        }
        for size in [0, raw.len() as u64 - 1, raw.len() as u64 + 1, u64::MAX] {
            let mut corrupt = section.clone();
            corrupt[..8].copy_from_slice(&size.to_le_bytes());
            assert!(decode_section(&corrupt, 1, false).is_err(), "size={size}");
        }
        assert!(decode_section(&section, 0, false).is_err());
        section.push(0);
        assert!(decode_section(&section, 1, false).is_err());
    }

    #[test]
    fn compressed_tables_reject_unfulfilled_lengths() {
        // Reject huge declared lengths and entry counts with only a few decoded bytes.
        for raw in [vec![0; 32], vec![255, 255, 255, 255, 15]] {
            let mut section = u64::MAX.to_le_bytes().to_vec();
            section.extend(zstd::bulk::compress(&raw, 3).unwrap());
            assert!(decode_section(&section, u32::MAX, false).is_err());
        }
    }

    fn python_frame(
        file_name_idx: u32,
        func_name_idx: u32,
        lineno: i32,
        end_lineno: i32,
        column: i32,
        end_column: i32,
        opcode: Option<u8>,
    ) -> ProfileFrame {
        ProfileFrame {
            file_name_idx,
            func_name_idx,
            position: ProfileFramePosition {
                lineno,
                end_lineno,
                column,
                end_column,
                opcode,
            },
            kind: FrameKind::Python,
        }
    }

    fn python_line(file_name_idx: u32, func_name_idx: u32, lineno: i32) -> ProfileFrame {
        ProfileFrame {
            file_name_idx,
            func_name_idx,
            position: ProfileFramePosition::line_only(lineno),
            kind: FrameKind::Python,
        }
    }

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
        let written = write_string_table(&strings, &mut buf).expect("encode string table");
        assert!(written > 0);

        // Test array count fits in u32
        let count = strings.len() as u32;
        let decoded = read_string_table(&buf, count).unwrap();
        assert_eq!(decoded, strings);
    }

    #[test]
    fn test_frame_table_roundtrip() {
        let frames = vec![
            python_line(0, 1, 10),
            python_line(2, 3, -1),                        // synthetic frame
            python_frame(4, 5, 10, 10, 5, 15, Some(100)), // with position
            python_frame(100, 200, 12345, 12346, 0, 50, None),
        ];

        let mut buf = Vec::new();
        let written = write_frame_table(&frames, &mut buf).expect("encode frame table");
        assert!(written > 0);

        // Test array count fits in u32
        let count = frames.len() as u32;
        let decoded = read_frame_table(&buf, count).unwrap();
        assert_eq!(decoded, frames);
    }

    #[test]
    fn rejects_overflowing_frame_deltas() {
        let frames = vec![python_frame(0, 0, i32::MAX, i32::MIN, 0, 0, None)];
        let mut encoded = vec![99];
        let error = write_frame_table(&frames, &mut encoded).unwrap_err();

        assert!(matches!(error, Error::IntegerOverflow("frame line delta")));
        assert_eq!(encoded, [99]);
    }

    #[test]
    fn rejects_excessive_table_entry_count() {
        let error = read_string_table(&[], 1).unwrap_err();

        assert!(matches!(error, Error::InvalidLayout(_)));
    }

    #[test]
    fn rejects_excessive_encoded_string_length_before_allocation() {
        let mut encoded = Vec::new();
        varint::write_u32(&mut encoded, 1_000_000);
        let available = encoded.len() as u64;
        let mut reader = std::io::Cursor::new(encoded).take(available);

        let error = read_string_table_from_bounded_reader(&mut reader, 1).unwrap_err();

        assert!(matches!(error, Error::UnexpectedEof));
    }

    #[test]
    fn test_string_table_utf8() {
        let strings = vec![
            "hello".to_string(),
            "こんにちは".to_string(), // Japanese
            "🦀".to_string(),         // emoji
        ];

        let mut buf = Vec::new();
        write_string_table(&strings, &mut buf).expect("encode string table");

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
        write_string_table(&strings, &mut buf).expect("encode string table");
        // 1 byte length + 127 bytes data = 128 bytes
        assert_eq!(buf.len(), 128);

        let decoded = read_string_table(&buf, 1).unwrap();
        assert_eq!(decoded[0], s);
    }

    #[test]
    fn string_table_preserves_invalid_utf8_source() {
        let mut encoded = Vec::new();
        varint::write_u32(&mut encoded, 3);
        encoded.extend_from_slice(&[0xE2, 0x82, 0x28]);

        let error = read_string_table(&encoded, 1).unwrap_err();
        let Error::InvalidOwnedUtf8(source) = error else {
            panic!("expected owned UTF-8 error");
        };
        assert_eq!(source.utf8_error().valid_up_to(), 0);
        assert_eq!(source.into_bytes(), [0xE2, 0x82, 0x28]);
    }

    #[test]
    fn test_string_table_truncated_varint() {
        // Varint with continuation bit set but no more bytes
        let buf = vec![0x80]; // Continuation bit set, needs more bytes

        let result = read_string_table(&buf, 1);
        assert!(matches!(result, Err(Error::InvalidVarint)));
    }

    #[test]
    fn streaming_table_rejects_tenth_byte_varint_overflow() {
        let mut encoded = [0x80; 10];
        encoded[9] = 0x02;

        let error = read_string_table(&encoded, 1).unwrap_err();

        assert!(matches!(error, Error::InvalidVarint));
    }

    #[test]
    fn test_frame_table_lineno_sentinel_column_real() {
        // lineno=-1 but column is real
        let frame = python_frame(1, 2, -1, -1, 5, 10, Some(42));
        let frames = vec![frame.clone()];

        let mut buf = Vec::new();
        write_frame_table(&frames, &mut buf).expect("encode frame table");

        let decoded = read_frame_table(&buf, 1).unwrap();
        assert_eq!(decoded[0], frame);
    }

    #[test]
    fn test_frame_table_negative_delta() {
        // end_lineno < lineno (negative delta)
        let frame = python_frame(0, 0, 100, 90, 50, 40, None);
        let frames = vec![frame.clone()];

        let mut buf = Vec::new();
        write_frame_table(&frames, &mut buf).expect("encode frame table");

        let decoded = read_frame_table(&buf, 1).unwrap();
        assert_eq!(decoded[0], frame);
    }

    #[test]
    fn test_frame_table_max_indices() {
        // Maximum file/func indices
        let frame = python_frame(u32::MAX, u32::MAX, 1, 1, 0, 0, Some(1));
        let frames = vec![frame.clone()];

        let mut buf = Vec::new();
        write_frame_table(&frames, &mut buf).expect("encode frame table");

        let decoded = read_frame_table(&buf, 1).unwrap();
        assert_eq!(decoded[0], frame);
    }

    #[test]
    fn test_frame_table_opcode_254() {
        // Opcode = 254 (valid, maximum before OPCODE_NONE)
        let frame = python_frame(0, 0, 1, 1, 0, 0, Some(254));
        let frames = vec![frame.clone()];

        let mut buf = Vec::new();
        write_frame_table(&frames, &mut buf).expect("encode frame table");

        let decoded = read_frame_table(&buf, 1).unwrap();
        assert_eq!(decoded[0], frame);
    }

    #[test]
    fn test_frame_table_opcode_none() {
        // Opcode = None (encoded as 255)
        let frame = python_frame(0, 0, 1, 1, 0, 0, None);
        let frames = vec![frame.clone()];

        let mut buf = Vec::new();
        write_frame_table(&frames, &mut buf).expect("encode frame table");

        // Verify that 255 (OPCODE_NONE) is written as the second-to-last byte
        // The last byte stores the frame kind.
        let len = buf.len();
        assert_eq!(buf[len - 2], OPCODE_NONE);

        let decoded = read_frame_table(&buf, 1).unwrap();
        assert_eq!(decoded[0], frame);
    }

    #[test]
    fn rejects_frame_count_exceeding_table_size() {
        // Even the shortest frame needs eight bytes.
        let result = read_frame_table(&[0; 7], 1);
        assert!(matches!(
            result,
            Err(Error::InvalidLayout("table count exceeds table size"))
        ));
    }

    #[test]
    fn test_frame_table_mixed_sentinels() {
        // Various combinations of sentinel values
        let frames = vec![
            python_frame(0, 0, -1, -1, -1, -1, None),
            python_frame(1, 1, 10, 20, -1, -1, Some(50)),
            python_frame(2, 2, -1, -1, 5, 15, None),
            python_frame(3, 3, 100, 100, 0, 50, Some(0)),
        ];

        let mut buf = Vec::new();
        write_frame_table(&frames, &mut buf).expect("encode frame table");

        let decoded = read_frame_table(&buf, 4).unwrap();
        assert_eq!(decoded, frames);
    }

    #[test]
    fn test_roundtrip_large_string_table() {
        // Stress test with 1000+ strings
        let strings: Vec<String> = (0..1000).map(|i| format!("string_number_{i:04}")).collect();

        let mut buf = Vec::new();
        write_string_table(&strings, &mut buf).expect("encode string table");

        let decoded = read_string_table(&buf, 1000).unwrap();
        assert_eq!(decoded, strings);
    }

    #[test]
    fn test_roundtrip_large_frame_table() {
        // Stress test with 1000+ frames
        let frames: Vec<ProfileFrame> = (0..1000)
            .map(|i| {
                python_frame(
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
        write_frame_table(&frames, &mut buf).expect("encode frame table");

        let decoded = read_frame_table(&buf, 1000).unwrap();
        assert_eq!(decoded, frames);
    }

    #[test]
    fn test_string_table_count_mismatch_too_few() {
        // Provide more data than count specifies
        let strings = vec!["one".to_string(), "two".to_string(), "three".to_string()];

        let mut buf = Vec::new();
        write_string_table(&strings, &mut buf).expect("encode string table");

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
        write_string_table(&strings, &mut buf).expect("encode string table");

        // Ask for 5 strings but only 1 exists
        // Varint decoder returns InvalidVarint when trying to read past data
        let result = read_string_table(&buf, 5);
        assert!(matches!(result, Err(Error::InvalidVarint)));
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
        write_string_table(&strings, &mut buf).expect("encode string table");

        // Test array count fits in u32
        let count = strings.len() as u32;
        let decoded = read_string_table(&buf, count).unwrap();
        assert_eq!(decoded, strings);
    }
}
