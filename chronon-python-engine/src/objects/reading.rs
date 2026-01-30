//! Object Reading Functions - Reading Python objects from remote process memory.

use crate::buffer::get_member_usize;
use crate::constants::MAX_PYLONG_DIGITS;
use crate::objects::remote::{RemoteBytesObject, RemoteUnicodeObject};
use crate::offsets::{PyDebugOffsets, PYLONG_BITS_IN_DIGIT};
use chronon_process::{Error, ErrorContext, ProcessMemory, RemoteAddress, Result};

/// Read a pointer from remote process memory.
///
/// # Errors
/// Returns an error if reading the pointer from the remote process fails.
#[tracing::instrument(name = "Read remote pointer", level = "trace", skip(handle), fields(addr = %format!("0x{:x}", address.as_usize())))]
pub fn read_ptr<P: ProcessMemory>(handle: &P, address: RemoteAddress) -> Result<RemoteAddress> {
    handle.read_ptr(address).with_context(|| {
        format!(
            "failed to read pointer at address 0x{:x}",
            address.as_usize()
        )
    })
}

/// Read a Python string object from remote process memory.
///
/// # Errors
/// Returns an error if the string has an invalid length or if reading from remote memory fails.
#[tracing::instrument(name = "Read Python string object", level = "trace", skip(handle, offsets), fields(addr = %format!("0x{:x}", address.as_usize())))]
pub fn read_py_str<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    address: RemoteAddress,
    max_len: isize,
) -> Result<String> {
    let unicode_obj = RemoteUnicodeObject::read(handle, address, offsets)?;

    let len = unicode_obj.length();

    if len < 0 || len > max_len {
        return Err(Error::RuntimeError(format!(
            "Invalid string length ({}) at 0x{:x}",
            len,
            address.as_usize()
        )));
    }
    let len = len as usize;

    let mut buf = vec![0u8; len + 1];
    let offset = unicode_obj.asciiobject_size();

    let str_data = handle.read_memory(address + offset, len).with_context(|| {
        format!(
            "failed to read {} bytes of string data at address 0x{:x}",
            len,
            (address + offset).as_usize()
        )
    })?;

    buf[..len].copy_from_slice(&str_data);

    let result = String::from_utf8_lossy(&buf[..len]).to_string();

    Ok(result)
}

/// Read a Python bytes object from remote process memory.
///
/// # Errors
/// Returns an error if the bytes object has an invalid length or if reading from remote memory fails.
#[tracing::instrument(name = "Read Python bytes object", level = "trace", skip(handle, offsets), fields(addr = %format!("0x{:x}", address.as_usize())))]
pub fn read_py_bytes<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    address: RemoteAddress,
    max_len: isize,
) -> Result<Vec<u8>> {
    let bytes_obj = RemoteBytesObject::read(handle, address, offsets)?;

    let len = bytes_obj.ob_size();

    if len < 0 || len > max_len {
        return Err(Error::RuntimeError(format!(
            "Invalid bytes length ({}) at 0x{:x}",
            len,
            address.as_usize()
        )));
    }
    let len = len as usize;

    let mut buf = vec![0u8; len + 1];
    let offset = bytes_obj.ob_sval_offset();

    let bytes_data = handle.read_memory(address + offset, len).with_context(|| {
        format!(
            "failed to read {} bytes of bytes data at address 0x{:x}",
            len,
            (address + offset).as_usize()
        )
    })?;

    buf[..len].copy_from_slice(&bytes_data);
    buf.truncate(len);

    Ok(buf)
}

/// Read a Python integer (`PyLongObject`) from remote memory.
///
/// `PyLong` representation: Variable-length array of 30-bit "digits" (on most platforms).
/// The `lv_tag` field encodes both sign and digit count for compact storage.
///
/// # Errors
/// Returns an error if the integer has an invalid digit count or if reading from remote memory fails.
#[tracing::instrument(name = "Read Python int object", level = "trace", skip(handle, offsets), fields(addr = %format!("0x{:x}", address.as_usize())))]
pub fn read_py_long<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    address: RemoteAddress,
) -> Result<i64> {
    let shift = PYLONG_BITS_IN_DIGIT; // Typically 30 bits per digit

    // CPython offset values fit in usize on 64-bit platforms
    let long_obj_size = offsets.long_object.size as usize;
    let long_obj = handle
        .read_memory(address, long_obj_size)
        .with_context(|| {
            format!(
                "failed to read PyLongObject at address 0x{:x}",
                address.as_usize()
            )
        })?;

    // CPython offset values fit in usize on 64-bit platforms
    let lv_tag = get_member_usize(&long_obj, offsets.long_object.lv_tag as usize);

    // lv_tag format: bits 0-1 = sign (0=positive, 2=negative), bits 3+ = digit count
    let negative = (lv_tag & 3) == 2;
    // lv_tag >> 3 yields a small digit count; won't exceed isize::MAX
    let size = (lv_tag >> 3) as isize;

    if size == 0 {
        return Ok(0);
    }

    // Sanity check: reject obviously invalid sizes to prevent OOM from corrupted data
    if size < 0 || size as usize > MAX_PYLONG_DIGITS {
        return Err(Error::RuntimeError(format!(
            "Invalid PyLong digit count ({}) at 0x{:x} (max: {})",
            size,
            address.as_usize(),
            MAX_PYLONG_DIGITS
        )));
    }
    let size = size as usize;

    // CPython caches small integers [-5, 256] inline. Threshold = 5 + 257 = 262
    let small_int_threshold: usize = 262;

    // CPython offset values fit in usize on 64-bit platforms
    let ob_digit_offset = offsets.long_object.ob_digit as usize;

    let digits: Vec<u32> = if size <= small_int_threshold {
        // Small integers: digits are stored inline within the PyLongObject structure
        (0..size)
            .map(|i| {
                let offset = ob_digit_offset + i * 4;
                if offset + 4 <= long_obj.len() {
                    u32::from_ne_bytes(long_obj[offset..offset + 4].try_into().unwrap_or([0; 4]))
                } else {
                    0
                }
            })
            .collect()
    } else {
        // Large integers: ob_digit points to separately allocated digit array
        let digit_data = handle
            .read_memory(address + ob_digit_offset, size * 4)
            .with_context(|| {
                format!(
                    "failed to read {} PyLong digits at address 0x{:x}",
                    size,
                    (address + ob_digit_offset).as_usize()
                )
            })?;

        (0..size)
            .map(|i| {
                let offset = i * 4;
                if offset + 4 <= digit_data.len() {
                    u32::from_ne_bytes(digit_data[offset..offset + 4].try_into().unwrap_or([0; 4]))
                } else {
                    0
                }
            })
            .collect()
    };

    let mut value: i64 = 0;

    // Reconstruct integer from base-2^30 digits: value = Σ(digit[i] * 2^(30*i))
    // Example: [100, 200] represents 100 + 200*2^30 = 214748364900
    // Note: May overflow for very large integers, but this is acceptable since we
    // primarily use this for reading small values like task IDs.
    for (i, &digit) in digits.iter().enumerate() {
        // Digit index won't exceed u32::MAX
        let factor = i64::from(digit) << (shift * i as u32);
        value = value.wrapping_add(factor);
    }

    if negative {
        value = -value;
    }

    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::offsets::{LongObjectOffsets, UnicodeObjectOffsets};
    use chronon_process::MockProcess;

    /// Helper to create debug offsets with `UnicodeObject` offsets.
    fn create_unicode_test_debug_offsets() -> PyDebugOffsets {
        PyDebugOffsets {
            cookie: *crate::offsets::PY_DEBUG_COOKIE,
            unicode_object: UnicodeObjectOffsets {
                size: 80, // SIZEOF_UNICODE_OBJ
                state: 8,
                length: 16,           // offset to length field
                asciiobject_size: 48, // size of header before string data
            },
            ..Default::default()
        }
    }

    /// Helper to setup a `PyUnicodeObject` in mock memory.
    fn setup_unicode_object(mock: &MockProcess, addr: usize, length: isize, string_data: &[u8]) {
        // Need at least 80 bytes for SIZEOF_UNICODE_OBJ + string data
        let buffer_size = 80.max(48 + string_data.len());
        let mut buffer = vec![0u8; buffer_size];
        buffer[16..24].copy_from_slice(&length.to_ne_bytes());
        buffer[48..48 + string_data.len()].copy_from_slice(string_data);
        mock.set_region(addr, &buffer);
    }

    #[test]
    fn test_read_py_str_simple_ascii() {
        // GIVEN
        let mock = MockProcess::new(1234);
        let offsets = create_unicode_test_debug_offsets();

        setup_unicode_object(&mock, 0x10000, 5, b"hello");

        // WHEN
        let result = read_py_str(&mock, &offsets, RemoteAddress::new(0x10000), 100);

        // THEN
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), "hello");
    }

    #[test]
    fn test_read_py_str_with_unicode() {
        // GIVEN
        let mock = MockProcess::new(1234);
        let offsets = create_unicode_test_debug_offsets();

        let string_data = "Hello 世界".as_bytes();
        // Test string length won't exceed isize::MAX
        let string_len = string_data.len() as isize;
        setup_unicode_object(&mock, 0x20000, string_len, string_data);

        // WHEN
        let result = read_py_str(&mock, &offsets, RemoteAddress::new(0x20000), 100);

        // THEN
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), "Hello 世界");
    }

    #[test]
    fn test_read_py_str_negative_length_fails() {
        // GIVEN
        let mock = MockProcess::new(1234);
        let offsets = create_unicode_test_debug_offsets();

        setup_unicode_object(&mock, 0x30000, -1, b"data");

        // WHEN
        let result = read_py_str(&mock, &offsets, RemoteAddress::new(0x30000), 100);

        // THEN
        assert!(result.is_err());
    }

    #[test]
    fn test_read_py_str_exceeds_max_len_fails() {
        // GIVEN
        let mock = MockProcess::new(1234);
        let offsets = create_unicode_test_debug_offsets();

        let string_data = vec![b'A'; 100];
        setup_unicode_object(&mock, 0x40000, 100, &string_data);

        // WHEN
        let result = read_py_str(&mock, &offsets, RemoteAddress::new(0x40000), 50);

        // THEN
        assert!(result.is_err());
    }

    #[test]
    fn test_read_py_str_empty_string() {
        // GIVEN
        let mock = MockProcess::new(1234);
        let offsets = create_unicode_test_debug_offsets();

        setup_unicode_object(&mock, 0x50000, 0, b"");

        // WHEN
        let result = read_py_str(&mock, &offsets, RemoteAddress::new(0x50000), 100);

        // THEN
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), "");
    }

    #[test]
    fn test_read_py_str_invalid_utf8_lossy() {
        // GIVEN
        let mock = MockProcess::new(1234);
        let offsets = create_unicode_test_debug_offsets();

        let string_data = &[0xFF, 0xFE, 0xFD, 0x41, 0x42]; // Invalid UTF-8 + "AB"
        setup_unicode_object(&mock, 0x60000, 5, string_data);

        // WHEN
        let result = read_py_str(&mock, &offsets, RemoteAddress::new(0x60000), 100);

        // THEN
        assert!(result.is_ok());
        let s = result.unwrap();
        assert!(s.contains("AB") || s.contains('\u{FFFD}'));
    }

    #[test]
    fn test_read_py_str_exactly_at_max_len() {
        // GIVEN
        let mock = MockProcess::new(1234);
        let offsets = create_unicode_test_debug_offsets();

        setup_unicode_object(&mock, 0x70000, 5, b"exact");

        // WHEN
        let result = read_py_str(&mock, &offsets, RemoteAddress::new(0x70000), 5);

        // THEN
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), "exact");
    }

    #[test]
    fn test_read_py_str_null_bytes_embedded() {
        // GIVEN
        let mock = MockProcess::new(1234);
        let offsets = create_unicode_test_debug_offsets();

        setup_unicode_object(&mock, 0x80000, 11, b"hello\x00world");

        // WHEN
        let result = read_py_str(&mock, &offsets, RemoteAddress::new(0x80000), 100);

        // THEN
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), "hello\x00world");
    }

    #[test]
    fn test_read_py_str_large_string() {
        // GIVEN
        let mock = MockProcess::new(1234);
        let offsets = create_unicode_test_debug_offsets();

        let string_data = vec![b'A'; 4096];
        setup_unicode_object(&mock, 0x90000, 4096, &string_data);

        // WHEN
        let result = read_py_str(&mock, &offsets, RemoteAddress::new(0x90000), 10000);

        // THEN
        assert!(result.is_ok());
        let s = result.unwrap();
        assert_eq!(s.len(), 4096);
        assert!(s.chars().all(|c| c == 'A'));
    }

    /// Helper to create debug offsets with `LongObject` offsets for testing.
    fn create_long_test_debug_offsets() -> PyDebugOffsets {
        PyDebugOffsets {
            cookie: *crate::offsets::PY_DEBUG_COOKIE,
            long_object: LongObjectOffsets {
                size: 32,     // Typical PyLongObject size
                lv_tag: 8,    // Offset to lv_tag field
                ob_digit: 16, // Offset to ob_digit array
            },
            ..Default::default()
        }
    }

    /// Helper to setup a `PyLongObject` in mock memory.
    ///
    /// `PyLong` format (`CPython` 3.12+):
    /// - `lv_tag`: bits 0-1 = sign (0=positive, 2=negative), bits 3+ = digit count
    /// - `ob_digit`: array of 30-bit digits (stored as u32)
    fn setup_long_object(mock: &MockProcess, addr: usize, value: i64) {
        const SHIFT: u32 = 30; // PYLONG_BITS_IN_DIGIT
        const BASE: u64 = 1 << SHIFT; // 2^30 = 1073741824

        let negative = value < 0;
        let abs_value = value.unsigned_abs();

        // Calculate digits (base 2^30 representation)
        let mut digits = Vec::new();
        let mut remaining = abs_value;
        if remaining == 0 {
            // Zero has no digits
        } else {
            while remaining > 0 {
                digits.push((remaining % BASE) as u32);
                remaining /= BASE;
            }
        }

        let size = digits.len();

        // Build lv_tag: bits 0-1 = sign, bits 3+ = size
        let sign_bits: usize = if negative { 2 } else { 0 };
        let lv_tag: usize = sign_bits | (size << 3);

        // Create buffer for PyLongObject
        let obj_size = 32.max(16 + 4 * digits.len());
        let mut buffer = vec![0u8; obj_size];

        // Write lv_tag at offset 8
        buffer[8..16].copy_from_slice(&lv_tag.to_ne_bytes());

        // Write digits at offset 16
        for (i, &digit) in digits.iter().enumerate() {
            let offset = 16 + i * 4;
            if offset + 4 <= buffer.len() {
                buffer[offset..offset + 4].copy_from_slice(&digit.to_ne_bytes());
            }
        }

        mock.set_region(addr, &buffer);
    }

    #[test]
    fn test_read_py_long_zero() {
        // GIVEN
        let mock = MockProcess::new(1234);
        let offsets = create_long_test_debug_offsets();

        setup_long_object(&mock, 0x10000, 0);

        // WHEN
        let result = read_py_long(&mock, &offsets, RemoteAddress::new(0x10000));

        // THEN
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), 0);
    }

    #[test]
    fn test_read_py_long_small_negative() {
        // GIVEN
        let mock = MockProcess::new(1234);
        let offsets = create_long_test_debug_offsets();

        // WHEN / THEN
        // Test small negative integers
        for value in [-1i64, -42, -100, -255, -1000, -1_000_000] {
            setup_long_object(&mock, 0x30000, value);
            let result = read_py_long(&mock, &offsets, RemoteAddress::new(0x30000));
            assert!(result.is_ok(), "failed for value {value}");
            assert_eq!(result.unwrap(), value, "mismatch for value {value}");
        }
    }

    #[test]
    fn test_read_py_long_boundary_single_digit() {
        // GIVEN
        let mock = MockProcess::new(1234);
        let offsets = create_long_test_debug_offsets();

        // Maximum value that fits in one 30-bit digit: 2^30 - 1
        let max_single_digit: i64 = (1 << 30) - 1; // 1073741823

        setup_long_object(&mock, 0x40000, max_single_digit);

        // WHEN
        let result = read_py_long(&mock, &offsets, RemoteAddress::new(0x40000));

        // THEN
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), max_single_digit);
    }

    #[test]
    fn test_read_py_long_two_digits() {
        // GIVEN
        let mock = MockProcess::new(1234);
        let offsets = create_long_test_debug_offsets();

        // Value requiring two 30-bit digits: 2^30 = 1073741824
        // Represented as: [0, 1] meaning 0 * 2^0 + 1 * 2^30
        let two_digit_value: i64 = 1 << 30; // 1073741824

        setup_long_object(&mock, 0x50000, two_digit_value);

        // WHEN
        let result = read_py_long(&mock, &offsets, RemoteAddress::new(0x50000));

        // THEN
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), two_digit_value);
    }

    #[test]
    fn test_read_py_long_negative_large() {
        // GIVEN
        let mock = MockProcess::new(1234);
        let offsets = create_long_test_debug_offsets();

        // Test large negative values
        let value: i64 = -5_000_000_000;

        setup_long_object(&mock, 0x70000, value);

        // WHEN
        let result = read_py_long(&mock, &offsets, RemoteAddress::new(0x70000));

        // THEN
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), value);
    }
}
