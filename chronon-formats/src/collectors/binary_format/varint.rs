//! Variable-length integer encoding (LEB128 and `ZigZag`).
//!
//! This module provides high-performance varint encoding/decoding used throughout
//! the binary profile format. All functions are inlined for hot path performance.

use super::error::{Error, Result};

/// Maximum bytes needed for a 64-bit varint (ceil(64/7) = 10).
pub const MAX_VARINT_LEN: usize = 10;

/// Encode an unsigned 64-bit integer as LEB128.
///
/// Returns the number of bytes written.
#[inline]
pub fn encode_u64(buf: &mut [u8], mut value: u64) -> usize {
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

/// Encode an unsigned 32-bit integer as LEB128.
#[inline]
pub fn encode_u32(buf: &mut [u8], value: u32) -> usize {
    encode_u64(buf, u64::from(value))
}

/// Encode a signed 32-bit integer using `ZigZag` encoding then LEB128.
///
/// `ZigZag` maps signed integers to unsigned: 0 -> 0, -1 -> 1, 1 -> 2, -2 -> 3, etc.
/// This ensures small-magnitude values (positive or negative) encode in few bytes.
#[inline]
pub fn encode_i32(buf: &mut [u8], value: i32) -> usize {
    // ZigZag intentionally reinterprets signed bits as unsigned.
    let zigzag = ((value as u32) << 1) ^ ((value >> 31) as u32);
    encode_u32(buf, zigzag)
}

/// Decode an unsigned 64-bit LEB128 integer from a byte slice.
///
/// Updates `pos` to point past the decoded value on success.
///
/// # Errors
/// Returns an error if the varint is truncated or overflows 64 bits.
#[inline]
pub fn decode_u64(data: &[u8], pos: &mut usize) -> Result<u64> {
    let start = *pos;

    // Fast path for single-byte varints (0-127)
    if start < data.len() && (data[start] & 0x80) == 0 {
        *pos = start + 1;
        return Ok(u64::from(data[start]));
    }

    let mut result: u64 = 0;
    let mut shift = 0;

    loop {
        if *pos >= data.len() {
            return Err(Error::InvalidVarint);
        }

        let byte = data[*pos];
        *pos += 1;

        result |= u64::from(byte & 0x7F) << shift;

        if (byte & 0x80) == 0 {
            return Ok(result);
        }

        shift += 7;
        if shift >= 64 {
            return Err(Error::InvalidVarint);
        }
    }
}

/// Decode an unsigned 32-bit LEB128 integer.
///
/// # Errors
/// Returns an error if the varint is invalid or the value exceeds `u32::MAX`.
#[inline]
pub fn decode_u32(data: &[u8], pos: &mut usize) -> Result<u32> {
    let value = decode_u64(data, pos)?;
    if value > u64::from(u32::MAX) {
        return Err(Error::InvalidVarint);
    }
    // Validated above: value <= u32::MAX
    Ok(value as u32)
}

/// Decode a signed 32-bit `ZigZag`-encoded integer.
///
/// # Errors
/// Returns an error if the underlying varint is invalid.
#[inline]
pub fn decode_i32(data: &[u8], pos: &mut usize) -> Result<i32> {
    let zigzag = decode_u32(data, pos)?;
    // ZigZag decode: (n >> 1) ^ -(n & 1)
    // ZigZag decoding inherently reinterprets unsigned bits as signed
    let decoded = ((zigzag >> 1) as i32) ^ -((zigzag & 1) as i32);
    Ok(decoded)
}

/// Append an unsigned 64-bit LEB128 integer to a Vec.
#[inline]
pub fn write_u64(buf: &mut Vec<u8>, value: u64) {
    let mut tmp = [0u8; MAX_VARINT_LEN];
    let len = encode_u64(&mut tmp, value);
    buf.extend_from_slice(&tmp[..len]);
}

/// Append an unsigned 32-bit LEB128 integer to a Vec.
#[inline]
pub fn write_u32(buf: &mut Vec<u8>, value: u32) {
    write_u64(buf, u64::from(value));
}

/// Append a signed 32-bit ZigZag-encoded integer to a Vec.
#[inline]
pub fn write_i32(buf: &mut Vec<u8>, value: i32) {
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

            let mut pos = 0;
            let decoded = decode_u64(&buf[..len], &mut pos).unwrap();
            assert_eq!(decoded, val, "roundtrip failed for {val}");
            assert_eq!(pos, len, "position mismatch for {val}");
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
    fn test_i32_roundtrip() {
        let values = [0, 1, -1, 127, -128, i32::MAX, i32::MIN];

        for &val in &values {
            let mut buf = [0u8; 10];
            let len = encode_i32(&mut buf, val);

            let mut pos = 0;
            let decoded = decode_i32(&buf[..len], &mut pos).unwrap();
            assert_eq!(decoded, val, "roundtrip failed for {val}");
        }
    }

    #[test]
    fn test_decode_truncated() {
        // Truncated varint (continuation bit set but no more bytes)
        let data = [0x80];
        let mut pos = 0;
        assert!(decode_u64(&data, &mut pos).is_err());
    }

    #[test]
    fn test_decode_empty() {
        let data: [u8; 0] = [];
        let mut pos = 0;
        assert!(decode_u64(&data, &mut pos).is_err());
    }
}
