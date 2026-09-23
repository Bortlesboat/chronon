//! Variable-length integer encoding (LEB128 and `ZigZag`).
//!
//! This module provides high-performance varint encoding/decoding used throughout
//! the binary profile format. All functions are inlined for hot path performance.

use std::io::Read;

use super::error::{Error, Result};

/// Maximum bytes needed for a 64-bit varint (ceil(64/7) = 10).
const MAX_VARINT_LEN: usize = 10;

/// Lightweight read cursor over a byte slice.
///
/// Provides bounds-checked sequential byte access with save/restore
/// support for error recovery in binary format decoders.
pub(super) struct ReadCursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> ReadCursor<'a> {
    /// Create a new cursor starting at position 0.
    pub(super) fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    /// Create a new cursor starting at the given offset.
    pub(super) fn from_offset(data: &'a [u8], pos: usize) -> Self {
        Self { data, pos }
    }

    /// Current position in the buffer.
    #[inline]
    pub(super) fn pos(&self) -> usize {
        self.pos
    }

    /// Set the current position (for save/restore on error).
    #[inline]
    pub(super) fn set_pos(&mut self, pos: usize) {
        self.pos = pos;
    }

    /// Number of bytes remaining after the current position.
    #[inline]
    pub(super) fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    /// Read a single byte, advancing the position.
    #[inline]
    pub(super) fn read_u8(&mut self) -> Result<u8> {
        if self.pos >= self.data.len() {
            return Err(Error::UnexpectedEof);
        }
        let byte = self.data[self.pos];
        self.pos += 1;
        Ok(byte)
    }

    /// Read `n` bytes as a slice, advancing the position.
    #[inline]
    pub(super) fn read_bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        self.check_remaining(n)?;
        let start = self.pos;
        self.pos += n;
        Ok(&self.data[start..self.pos])
    }

    /// Check that at least `n` bytes remain, returning `UnexpectedEof` otherwise.
    #[inline]
    pub(super) fn check_remaining(&self, n: usize) -> Result<()> {
        if self.remaining() < n {
            return Err(Error::UnexpectedEof);
        }
        Ok(())
    }
}

/// Supplies bytes while normalizing truncated varints to `InvalidVarint`.
trait VarintRead {
    fn read_varint_byte(&mut self) -> Result<u8>;
}

impl VarintRead for ReadCursor<'_> {
    #[inline]
    fn read_varint_byte(&mut self) -> Result<u8> {
        if self.pos >= self.data.len() {
            return Err(Error::InvalidVarint);
        }
        let byte = self.data[self.pos];
        self.pos += 1;
        Ok(byte)
    }
}

struct IoVarintReader<'a, R>(&'a mut R);

impl<R: Read> VarintRead for IoVarintReader<'_, R> {
    #[inline]
    fn read_varint_byte(&mut self) -> Result<u8> {
        let mut byte = [0];
        self.0.read_exact(&mut byte).map_err(|error| {
            if error.kind() == std::io::ErrorKind::UnexpectedEof {
                Error::InvalidVarint
            } else {
                Error::Io(error)
            }
        })?;
        Ok(byte[0])
    }
}

/// Encode an unsigned 64-bit integer as LEB128.
///
/// Returns the number of bytes written.
#[inline]
fn encode_u64(buf: &mut [u8], mut value: u64) -> usize {
    // Fast path for single-byte values (0-127) - most common case
    if value < 0x80 {
        // Binary format field fits in u8
        {
            buf[0] = value as u8;
        }
        return 1;
    }

    let mut i = 0;
    // Binary format field: low 7 bits fit in u8
    while value >= 0x80 {
        buf[i] = (value as u8 & 0x7F) | 0x80;
        value >>= 7;
        i += 1;
    }
    // Binary format field: remaining value fits in u8
    {
        buf[i] = value as u8;
    }
    i + 1
}

/// Encode a signed 32-bit integer using `ZigZag` encoding then LEB128.
///
/// `ZigZag` maps signed integers to unsigned: 0 -> 0, -1 -> 1, 1 -> 2, -2 -> 3, etc.
/// This ensures small-magnitude values (positive or negative) encode in few bytes.
#[inline]
fn encode_i32(buf: &mut [u8], value: i32) -> usize {
    // ZigZag intentionally reinterprets signed bits as unsigned.
    let zigzag = ((value as u32) << 1) ^ ((value >> 31) as u32);
    encode_u64(buf, u64::from(zigzag))
}

#[inline]
fn decode_u64_from(reader: &mut impl VarintRead) -> Result<u64> {
    let mut result: u64 = 0;
    let mut shift = 0;

    loop {
        let byte = reader.read_varint_byte()?;

        let payload = u64::from(byte & 0x7F);
        if shift == 63 && payload > 1 {
            return Err(Error::InvalidVarint);
        }
        result |= payload << shift;

        if (byte & 0x80) == 0 {
            return Ok(result);
        }

        shift += 7;
        if shift >= 64 {
            return Err(Error::InvalidVarint);
        }
    }
}

/// Decode an unsigned 64-bit LEB128 integer from a [`ReadCursor`].
///
/// Advances the cursor past the decoded value on success.
///
/// # Errors
/// Returns an error if the varint is truncated or overflows 64 bits.
#[inline]
pub(super) fn decode_u64(cursor: &mut ReadCursor) -> Result<u64> {
    // Fast path for single-byte varints (0-127).
    if cursor.pos < cursor.data.len() && (cursor.data[cursor.pos] & 0x80) == 0 {
        let byte = cursor.data[cursor.pos];
        cursor.pos += 1;
        return Ok(u64::from(byte));
    }
    decode_u64_from(cursor)
}

#[inline]
fn decode_u32_from(reader: &mut impl VarintRead) -> Result<u32> {
    let value = decode_u64_from(reader)?;
    u32::try_from(value).map_err(|_| Error::InvalidVarint)
}

/// Decode an unsigned 32-bit LEB128 integer.
///
/// # Errors
/// Returns an error if the varint is invalid or the value exceeds `u32::MAX`.
#[inline]
pub(super) fn decode_u32(cursor: &mut ReadCursor) -> Result<u32> {
    if cursor.pos < cursor.data.len() && (cursor.data[cursor.pos] & 0x80) == 0 {
        let byte = cursor.data[cursor.pos];
        cursor.pos += 1;
        return Ok(u32::from(byte));
    }
    decode_u32_from(cursor)
}

/// Decode an unsigned 32-bit LEB128 integer directly from an I/O reader.
///
/// # Errors
/// Returns an error if the varint is truncated, the read fails, or the value
/// exceeds `u32::MAX`.
#[inline]
pub(super) fn decode_u32_reader<R: Read>(reader: &mut R) -> Result<u32> {
    decode_u32_from(&mut IoVarintReader(reader))
}

/// Append an unsigned 64-bit LEB128 integer to a Vec.
#[inline]
pub(super) fn write_u64(buf: &mut Vec<u8>, value: u64) {
    let mut tmp = [0u8; MAX_VARINT_LEN];
    let len = encode_u64(&mut tmp, value);
    buf.extend_from_slice(&tmp[..len]);
}

/// Append an unsigned 32-bit LEB128 integer to a Vec.
#[inline]
pub(super) fn write_u32(buf: &mut Vec<u8>, value: u32) {
    write_u64(buf, u64::from(value));
}

/// Append a signed 32-bit ZigZag-encoded integer to a Vec.
#[inline]
pub(super) fn write_i32(buf: &mut Vec<u8>, value: i32) {
    let mut tmp = [0u8; MAX_VARINT_LEN];
    let len = encode_i32(&mut tmp, value);
    buf.extend_from_slice(&tmp[..len]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_u64_single_byte() {
        let mut buf = [0u8; 10];

        // 0 -> [0x00]
        assert_eq!(encode_u64(&mut buf, 0), 1);
        assert_eq!(buf[0], 0x00);

        // 127 -> [0x7F]
        assert_eq!(encode_u64(&mut buf, 127), 1);
        assert_eq!(buf[0], 0x7F);
    }

    #[test]
    fn test_u64_multi_byte() {
        let mut buf = [0u8; 10];

        // 128 -> [0x80, 0x01]
        assert_eq!(encode_u64(&mut buf, 128), 2);
        assert_eq!(&buf[..2], &[0x80, 0x01]);

        // 300 -> [0xAC, 0x02]
        assert_eq!(encode_u64(&mut buf, 300), 2);
        assert_eq!(&buf[..2], &[0xAC, 0x02]);

        // 16383 -> [0xFF, 0x7F]
        assert_eq!(encode_u64(&mut buf, 16383), 2);
        assert_eq!(&buf[..2], &[0xFF, 0x7F]);

        // 16384 -> [0x80, 0x80, 0x01]
        assert_eq!(encode_u64(&mut buf, 16384), 3);
        assert_eq!(&buf[..3], &[0x80, 0x80, 0x01]);
    }

    #[test]
    fn test_u64_roundtrip() {
        let values = [
            0,
            1,
            127,
            128,
            255,
            256,
            16383,
            16384,
            u64::from(u32::MAX),
            u64::MAX / 2,
            u64::MAX,
        ];

        for &val in &values {
            let mut buf = [0u8; 10];
            let len = encode_u64(&mut buf, val);

            let mut cursor = ReadCursor::new(&buf[..len]);
            let decoded = decode_u64(&mut cursor).unwrap();
            assert_eq!(decoded, val, "roundtrip failed for {val}");
            assert_eq!(cursor.pos(), len, "position mismatch for {val}");
        }
    }

    #[test]
    fn test_i32_zigzag() {
        let mut buf = [0u8; 10];

        // 0 -> 0
        assert_eq!(encode_i32(&mut buf, 0), 1);
        assert_eq!(buf[0], 0);

        // -1 -> 1
        assert_eq!(encode_i32(&mut buf, -1), 1);
        assert_eq!(buf[0], 1);

        // 1 -> 2
        assert_eq!(encode_i32(&mut buf, 1), 1);
        assert_eq!(buf[0], 2);

        // -2 -> 3
        assert_eq!(encode_i32(&mut buf, -2), 1);
        assert_eq!(buf[0], 3);
    }

    #[test]
    fn test_decode_truncated() {
        // Truncated varint (continuation bit set but no more bytes)
        let data = [0x80];
        let mut cursor = ReadCursor::new(&data);
        assert!(decode_u64(&mut cursor).is_err());
    }

    #[test]
    fn test_decode_rejects_tenth_byte_overflow() {
        let mut encoded = [0x80; 10];
        encoded[9] = 0x02;
        let mut cursor = ReadCursor::new(&encoded);

        assert!(matches!(decode_u64(&mut cursor), Err(Error::InvalidVarint)));
    }

    #[test]
    fn test_decode_empty() {
        let data: [u8; 0] = [];
        let mut cursor = ReadCursor::new(&data);
        assert!(decode_u64(&mut cursor).is_err());
    }
}
