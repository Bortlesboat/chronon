//! Object Reading Functions - Reading Python objects from remote process memory.

use crate::buffer::{get_member_u32, get_member_usize};
use crate::constants::MAX_PYLONG_DIGITS;
use crate::objects::remote::RemoteBytesObject;
#[cfg(test)]
use crate::objects::unicode::{read_py_unicode_preview, read_py_unicode_raw};
use crate::offsets::{
    PyDebugOffsets, PYLONG_BITS_IN_DIGIT, PYLONG_DIGIT_BYTES, PYLONG_NON_SIZE_BITS,
    PYLONG_SIGN_MASK, PYLONG_SIGN_NEGATIVE,
};
use crate::preview::{CapturedPart, MissingData};
use crate::{
    Error, ErrorContext, PyLongOverflowCause, RemoteObjectErrorCause, RemoteObjectKind, Result,
};
use chronon_process::{ProcessMemory, RemoteAddress};

/// Read a pointer from remote process memory.
///
/// # Errors
/// Returns an error if reading the pointer from the remote process fails.
pub fn read_ptr<P: ProcessMemory>(handle: &P, address: RemoteAddress) -> Result<RemoteAddress> {
    handle.read_ptr(address).with_context(|| {
        format!(
            "failed to read pointer at address 0x{:x}",
            address.as_usize()
        )
    })
}

/// Read a Python bytes object as raw octets, reading at most `cap` bytes.
/// The bytes analogue of `read_py_unicode_raw`.
///
/// # Errors
/// Returns an error if the bytes object has an invalid length or if reading from
/// remote memory fails.
pub fn read_py_bytes_raw<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    address: RemoteAddress,
    cap: usize,
) -> Result<Vec<u8>> {
    Ok(read_py_bytes_preview(handle, offsets, address, cap)?.value)
}

/// Read a Python bytes object as a preview: the leading `max_units` octets plus
/// a count of how many were dropped. The bytes analogue of
/// `read_py_unicode_preview`.
///
/// # Errors
/// Returns an error if the bytes object has an invalid length or if reading from
/// remote memory fails.
pub(super) fn read_py_bytes_preview<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    address: RemoteAddress,
    max_units: usize,
) -> Result<CapturedPart<Vec<u8>>> {
    let bytes_obj = RemoteBytesObject::read(handle, address, offsets)?;

    let len = bytes_obj.ob_size()?;
    if len < 0 {
        return Err(Error::InvalidRemoteObject {
            object: RemoteObjectKind::Bytes,
            address: address.as_usize(),
            cause: RemoteObjectErrorCause::NegativeLength { length: len },
        });
    }

    let total = len as usize;
    let read_len = total.min(max_units);
    let value = if read_len == 0 {
        Vec::new()
    } else {
        let offset = bytes_obj.ob_sval_offset();
        let data_address = crate::types::checked_remote_add(address, offset)?;
        handle
            .read_memory(data_address, read_len)
            .with_context(|| {
                format!(
                    "failed to read {} bytes of bytes data at address 0x{:x}",
                    read_len,
                    data_address.as_usize()
                )
            })?
    };

    Ok(CapturedPart::partial(
        value,
        MissingData::build(total, read_len),
    ))
}

/// Read a Python integer (`PyLongObject`) from remote memory.
///
/// `PyLong` representation: Variable-length array of 30-bit "digits" (on most platforms).
/// The `lv_tag` field encodes both sign and digit count for compact storage.
///
/// # Errors
/// Returns an error if the integer has an invalid digit count or if reading from remote memory fails.
pub(super) fn read_py_long<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    address: RemoteAddress,
) -> Result<i64> {
    let shift = PYLONG_BITS_IN_DIGIT; // Typically 30 bits per digit

    // CPython offset values fit in usize on 64-bit platforms

    let long_obj_size = offsets.long_object.size.as_usize();
    let long_obj = handle
        .read_memory(address, long_obj_size)
        .with_context(|| {
            format!(
                "failed to read PyLongObject at address 0x{:x}",
                address.as_usize()
            )
        })?;

    // CPython offset values fit in usize on 64-bit platforms
    let lv_tag = get_member_usize(&long_obj, offsets.long_object.lv_tag.as_usize())?;

    let negative = (lv_tag & PYLONG_SIGN_MASK) == PYLONG_SIGN_NEGATIVE;
    // Bits above the tag contain the flexible-array digit count.
    let size = (lv_tag >> PYLONG_NON_SIZE_BITS) as isize;

    if size == 0 {
        return Ok(0);
    }

    // Sanity check: reject obviously invalid sizes to prevent OOM from corrupted data
    if size < 0 || size as usize > MAX_PYLONG_DIGITS {
        return Err(Error::InvalidRemoteObject {
            object: RemoteObjectKind::Long,
            address: address.as_usize(),
            cause: RemoteObjectErrorCause::InvalidLongDigitCount {
                digits: size,
                max: MAX_PYLONG_DIGITS,
            },
        });
    }
    let size = size as usize;

    // CPython offset values fit in usize on 64-bit platforms
    let ob_digit_offset = offsets.long_object.ob_digit.as_usize();

    // ob_digit is an inline flexible array; tp_basicsize only covers the first
    // digit, so multi-digit longs require a second read past the header.
    let digits_bytes = size * PYLONG_DIGIT_BYTES;
    let too_large = |cause| Error::InvalidRemoteObject {
        object: RemoteObjectKind::Long,
        address: address.as_usize(),
        cause: RemoteObjectErrorCause::LongMagnitudeOverflow {
            digits: size,
            cause,
        },
    };
    // Accumulate in a wider unsigned type. Per-step checks catch corrupt shifts
    // before the final signed-range check.
    let accumulate = |bytes: &[u8], base: usize| -> Result<u128> {
        (0..size).try_fold(0u128, |acc, i| {
            let digit = get_member_u32(bytes, base + i * PYLONG_DIGIT_BYTES)?;
            let shift_amount = shift
                .checked_mul(i as u32)
                .ok_or_else(|| too_large(PyLongOverflowCause::ShiftAmount { digit: i }))?;
            if digit >= (1u32 << PYLONG_BITS_IN_DIGIT)
                || shift_amount >= u128::BITS
                || u128::from(digit) > (u128::MAX >> shift_amount)
            {
                return Err(too_large(PyLongOverflowCause::DigitShift { digit: i }));
            }
            let factor = u128::from(digit) << shift_amount;
            acc.checked_add(factor)
                .ok_or_else(|| too_large(PyLongOverflowCause::Accumulation { digit: i }))
        })
    };
    let value: u128 = if ob_digit_offset + digits_bytes <= long_obj.len() {
        accumulate(&long_obj, ob_digit_offset)?
    } else {
        let digits_address = crate::types::checked_remote_add(address, ob_digit_offset)?;
        let extra = handle
            .read_memory(digits_address, digits_bytes)
            .with_context(|| {
                format!(
                    "failed to read {} PyLong digits at address 0x{:x}",
                    size,
                    digits_address.as_usize()
                )
            })?;
        accumulate(&extra, 0)?
    };

    // Positive ints cap at 2^63 - 1 = i64::MAX; negative ints get one extra
    // bit (i64::MIN = -2^63), so accept magnitudes up to 2^63 when negative.

    let bound: u128 = if negative {
        1u128 << 63
    } else {
        (1u128 << 63) - 1
    };
    if value > bound {
        return Err(too_large(PyLongOverflowCause::SignedRange));
    }
    let value = if negative {
        // value <= 2^63 here, so the cast to i128 cannot overflow; negate in i128
        // to keep -2^63 representable (i64::checked_neg would reject i64::MIN).

        -(value as i128) as i64
    } else {
        value as i64
    };

    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects::capture::{CaptureBudget, CaptureLimits};
    use chronon_process::StructOffset;
    use chronon_test_support::MockProcess;

    fn text_budget() -> CaptureBudget {
        CaptureBudget::new(CaptureLimits {
            work: usize::MAX,
            storage: usize::MAX,
            occurrences: usize::MAX,
        })
    }

    /// Helper to create debug offsets with `BytesObject` offsets.
    fn create_bytes_test_debug_offsets() -> PyDebugOffsets {
        let mut offsets = crate::offsets::test_offsets();
        offsets.bytes_object.size = crate::offsets::RemoteStructSize::from_wire(64)
            .expect("nonzero test bytes-object size");
        offsets.bytes_object.ob_size = StructOffset::new(16);
        offsets.bytes_object.ob_sval = StructOffset::new(32);
        offsets
    }

    /// Helper to setup a `PyBytesObject` in mock memory: `ob_size` at its offset
    /// and the octets inline at `ob_sval`.
    fn setup_bytes_object(mock: &MockProcess, offsets: &PyDebugOffsets, addr: usize, data: &[u8]) {
        let obj_size = offsets.bytes_object.size.as_usize();
        let ob_size_off = offsets.bytes_object.ob_size.as_usize();
        let data_off = offsets.bytes_object.ob_sval.as_usize();

        let buffer_size = obj_size.max(data_off + data.len());
        let mut buffer = vec![0u8; buffer_size];
        let len = data.len() as isize;
        buffer[ob_size_off..ob_size_off + 8].copy_from_slice(&len.to_ne_bytes());
        buffer[data_off..data_off + data.len()].copy_from_slice(data);
        mock.set_memory(addr, &buffer);
    }

    /// Helper to create debug offsets with `UnicodeObject` offsets.
    fn create_unicode_test_debug_offsets() -> PyDebugOffsets {
        let mut offsets = crate::offsets::test_offsets();
        offsets.unicode_object.size = crate::offsets::RemoteStructSize::from_wire(80)
            .expect("nonzero test unicode-object size");
        offsets.unicode_object.state = StructOffset::new(8);
        offsets.unicode_object.length = StructOffset::new(16);
        offsets.unicode_object.asciiobject_size = StructOffset::new(48);
        offsets
    }

    /// Helper to setup a `PyUnicodeObject` in mock memory.
    ///
    /// Sets up a compact ASCII unicode object (kind=1, compact=1, ascii=1)
    /// with data stored inline right after the header at `asciiobject_size`.
    fn setup_unicode_object(
        mock: &MockProcess,
        offsets: &PyDebugOffsets,
        addr: usize,
        length: isize,
        string_data: &[u8],
    ) {
        let obj_size = offsets.unicode_object.size.as_usize();
        let state_off = offsets.unicode_object.state.as_usize();
        let length_off = offsets.unicode_object.length.as_usize();
        let data_off = offsets.unicode_object.asciiobject_size.as_usize();

        let buffer_size = obj_size.max(data_off + string_data.len());
        let mut buffer = vec![0u8; buffer_size];
        // Legacy unicode state: kind=1 (bit 2), compact=1 (bit 5), ascii=1 (bit 6)
        let state: u32 = (1 << 2) | (1 << 5) | (1 << 6);
        buffer[state_off..state_off + 4].copy_from_slice(&state.to_ne_bytes());
        buffer[length_off..length_off + 8].copy_from_slice(&length.to_ne_bytes());
        buffer[data_off..data_off + string_data.len()].copy_from_slice(string_data);
        mock.set_memory(addr, &buffer);
    }

    #[test]
    fn unicode_preview_preserves_python_codepoints_in_every_storage_kind() {
        for (kind, points) in [
            (1u32, vec![0x41u32, 0xff]),
            (2, vec![0xd800, 0xdc00, 0x4e16]),
            (4, vec![0x1f600, 0xdfff, 0x10ffff]),
        ] {
            let mock = MockProcess::new(1);
            let offsets = create_unicode_test_debug_offsets();
            let data_offset = offsets.unicode_object.asciiobject_size.as_usize() + 16;
            let mut bytes = vec![0; 80.max(data_offset + points.len() * kind as usize)];
            bytes[8..12].copy_from_slice(&((kind << 2) | (1 << 5)).to_ne_bytes());
            bytes[16..24].copy_from_slice(&(points.len() as isize).to_ne_bytes());
            for (index, point) in points.iter().enumerate() {
                let raw = point.to_ne_bytes();
                let offset = data_offset + index * kind as usize;
                bytes[offset..offset + kind as usize].copy_from_slice(&raw[..kind as usize]);
            }
            mock.set_memory(0x1000, &bytes);
            let output = read_py_unicode_preview(
                &mock,
                &offsets,
                RemoteAddress::new(0x1000),
                usize::MAX,
                &text_budget(),
            )
            .unwrap();
            assert_eq!(output.value.codepoints(), points);
            assert_eq!(output.omitted, MissingData::None);
            let clipped = read_py_unicode_preview(
                &mock,
                &offsets,
                RemoteAddress::new(0x1000),
                1,
                &text_budget(),
            )
            .unwrap();
            assert_eq!(clipped.value.codepoints(), &points[..1]);
            assert_eq!(clipped.omitted, MissingData::Count(points.len() - 1));
        }
    }

    #[test]
    fn unicode_output_allocation_is_admitted_before_body_read() {
        use crate::objects::capture::CaptureMemory;
        let mock = MockProcess::new(1);
        let offsets = create_unicode_test_debug_offsets();
        setup_unicode_object(&mock, &offsets, 0x1000, 100, &[]);
        let budget = CaptureBudget::new(CaptureLimits {
            work: 10_000,
            storage: 80 + 399,
            occurrences: 1,
        });
        let memory = CaptureMemory::new(&mock, &budget);
        assert!(read_py_unicode_preview(
            &memory,
            &offsets,
            RemoteAddress::new(0x1000),
            100,
            &budget
        )
        .is_err());
        assert_eq!(budget.used().work, 80); // Only the header was requested.
        assert_eq!(budget.used().storage, 80);
    }

    #[test]
    fn oversized_integer_high_bits_cannot_disappear_during_shift() {
        let mock = MockProcess::new(1);
        let offsets = create_long_test_debug_offsets();
        for low in [0u32, 1] {
            let mut bytes = vec![0; offsets.long_object.size.as_usize().max(36)];
            bytes[8..16].copy_from_slice(&(5usize << PYLONG_NON_SIZE_BITS).to_ne_bytes());
            bytes[16..20].copy_from_slice(&low.to_ne_bytes());
            bytes[32..36].copy_from_slice(&256u32.to_ne_bytes()); // 256 << 120 = 2^128.
            mock.set_memory(0x1000, &bytes);
            assert!(read_py_long(&mock, &offsets, RemoteAddress::new(0x1000)).is_err());
        }
    }

    #[test]
    fn test_read_py_unicode_preview_simple_ascii() {
        let mock = MockProcess::new(1234);
        let offsets = create_unicode_test_debug_offsets();
        setup_unicode_object(&mock, &offsets, 0x10000, 5, b"hello");

        let out = read_py_unicode_preview(
            &mock,
            &offsets,
            RemoteAddress::new(0x10000),
            100,
            &text_budget(),
        )
        .unwrap();
        assert!(out.value.equals_str("hello"));
        assert_eq!(out.omitted, MissingData::None);
    }

    #[test]
    fn compact_ascii_rejects_non_ascii_bytes() {
        let mock = MockProcess::new(1234);
        let offsets = create_unicode_test_debug_offsets();
        let string_data = "Hello 世界".as_bytes();
        let string_len = string_data.len() as isize;
        setup_unicode_object(&mock, &offsets, 0x20000, string_len, string_data);

        // These UTF-8 bytes claim compact ASCII storage and must be rejected.
        assert!(read_py_unicode_preview(
            &mock,
            &offsets,
            RemoteAddress::new(0x20000),
            100,
            &text_budget()
        )
        .is_err());
    }

    #[test]
    fn test_read_py_unicode_preview_negative_length_fails() {
        let mock = MockProcess::new(1234);
        let offsets = create_unicode_test_debug_offsets();
        setup_unicode_object(&mock, &offsets, 0x30000, -1, b"data");

        let result = read_py_unicode_preview(
            &mock,
            &offsets,
            RemoteAddress::new(0x30000),
            100,
            &text_budget(),
        );
        assert!(result.is_err());
    }

    #[test]
    fn test_read_py_unicode_preview_invalid_utf8_lossy() {
        let mock = MockProcess::new(1234);
        let offsets = create_unicode_test_debug_offsets();
        let string_data = &[0xFF, 0xFE, 0xFD, 0x41, 0x42]; // Invalid UTF-8 + "AB"
        setup_unicode_object(&mock, &offsets, 0x60000, 5, string_data);

        assert!(read_py_unicode_preview(
            &mock,
            &offsets,
            RemoteAddress::new(0x60000),
            100,
            &text_budget()
        )
        .is_err());
    }

    #[test]
    fn test_read_py_unicode_preview_null_bytes_embedded() {
        let mock = MockProcess::new(1234);
        let offsets = create_unicode_test_debug_offsets();
        setup_unicode_object(&mock, &offsets, 0x80000, 11, b"hello\x00world");

        let out = read_py_unicode_preview(
            &mock,
            &offsets,
            RemoteAddress::new(0x80000),
            100,
            &text_budget(),
        )
        .unwrap();
        assert!(out.value.equals_str("hello\x00world"));
    }

    #[test]
    fn test_read_py_unicode_preview_large_string() {
        let mock = MockProcess::new(1234);
        let offsets = create_unicode_test_debug_offsets();
        let string_data = vec![b'A'; 4096];
        setup_unicode_object(&mock, &offsets, 0x90000, 4096, &string_data);

        let out = read_py_unicode_preview(
            &mock,
            &offsets,
            RemoteAddress::new(0x90000),
            10000,
            &text_budget(),
        )
        .unwrap();
        assert_eq!(out.value.len(), 4096);
        assert!(out.value.codepoints().iter().all(|c| *c == u32::from('A')));
        assert_eq!(out.omitted, MissingData::None);
    }

    #[test]
    fn test_read_py_bytes_raw_reads_min_of_len_and_cap() {
        let mock = MockProcess::new(1234);
        let offsets = create_bytes_test_debug_offsets();
        setup_bytes_object(&mock, &offsets, 0x140000, b"Hello world");

        // cap below length -> exactly `cap` leading octets, no marker, no escape.
        let out = read_py_bytes_raw(&mock, &offsets, RemoteAddress::new(0x140000), 5).unwrap();
        assert_eq!(out, b"Hello");

        // cap above length -> the whole value.
        let out = read_py_bytes_raw(&mock, &offsets, RemoteAddress::new(0x140000), 100).unwrap();
        assert_eq!(out, b"Hello world");
    }

    #[test]
    fn test_read_py_bytes_raw_small_cap_never_empty_for_nonempty_source() {
        // Regression: unlike the display reader (which reserves marker overhead
        // and can return empty at tiny caps), the raw reader must yield >=1 octet
        // for cap>0, the `co_localspluskinds` case (cap == small local count).
        let mock = MockProcess::new(1234);
        let offsets = create_bytes_test_debug_offsets();
        setup_bytes_object(&mock, &offsets, 0x150000, &[0x20u8, 0x20u8]);

        for cap in 1..=2 {
            let out =
                read_py_bytes_raw(&mock, &offsets, RemoteAddress::new(0x150000), cap).unwrap();
            assert_eq!(out.len(), cap, "cap {cap}: expected {cap} octets");
            assert!(out.iter().all(|&b| b == 0x20));
        }
    }

    #[test]
    fn test_read_py_unicode_raw_reads_min_of_len_and_cap() {
        let mock = MockProcess::new(1234);
        let offsets = create_unicode_test_debug_offsets();
        setup_unicode_object(&mock, &offsets, 0x160000, 11, b"hello world");

        let out = read_py_unicode_raw(&mock, &offsets, RemoteAddress::new(0x160000), 5).unwrap();
        assert_eq!(out, "hello");

        let out = read_py_unicode_raw(&mock, &offsets, RemoteAddress::new(0x160000), 100).unwrap();
        assert_eq!(out, "hello world");
    }

    #[test]
    fn test_read_py_unicode_raw_small_cap_never_empty_for_nonempty_source() {
        let mock = MockProcess::new(1234);
        let offsets = create_unicode_test_debug_offsets();
        setup_unicode_object(&mock, &offsets, 0x170000, 3, b"abc");

        for cap in 1..=3 {
            let out =
                read_py_unicode_raw(&mock, &offsets, RemoteAddress::new(0x170000), cap).unwrap();
            assert_eq!(out.chars().count(), cap, "cap {cap}");
        }
    }

    #[test]
    fn test_read_py_unicode_raw_empty_source_is_empty() {
        let mock = MockProcess::new(1234);
        let offsets = create_unicode_test_debug_offsets();
        setup_unicode_object(&mock, &offsets, 0x180000, 0, b"");

        let out = read_py_unicode_raw(&mock, &offsets, RemoteAddress::new(0x180000), 100).unwrap();
        assert_eq!(out, "");
    }

    #[test]
    fn test_read_py_unicode_preview_reports_dropped_codepoints() {
        let mock = MockProcess::new(1234);
        let offsets = create_unicode_test_debug_offsets();
        setup_unicode_object(&mock, &offsets, 0x190000, 11, b"hello world");

        // Fits: complete, no omission.
        let full = read_py_unicode_preview(
            &mock,
            &offsets,
            RemoteAddress::new(0x190000),
            100,
            &text_budget(),
        )
        .unwrap();
        assert!(full.value.equals_str("hello world"));
        assert_eq!(full.omitted, MissingData::None);

        // Clipped: keep max_units source codepoints, count the rest. No marker
        // in the value, that is the CLI's job.
        let cut = read_py_unicode_preview(
            &mock,
            &offsets,
            RemoteAddress::new(0x190000),
            5,
            &text_budget(),
        )
        .unwrap();
        assert!(cut.value.equals_str("hello"));
        assert_eq!(cut.omitted, MissingData::Count(6));
    }

    #[test]
    fn test_read_py_bytes_preview_reports_dropped_octets() {
        let mock = MockProcess::new(1234);
        let offsets = create_bytes_test_debug_offsets();
        setup_bytes_object(&mock, &offsets, 0x1a0000, &[0xffu8; 10]);

        let full =
            read_py_bytes_preview(&mock, &offsets, RemoteAddress::new(0x1a0000), 100).unwrap();
        assert_eq!(full.value, vec![0xff; 10]);
        assert_eq!(full.omitted, MissingData::None);

        // max_units counts SOURCE octets, not display width (each 0xff escapes to
        // a 4-char `\xff`). The reader keeps 4 raw octets and reports 6 dropped.
        let cut = read_py_bytes_preview(&mock, &offsets, RemoteAddress::new(0x1a0000), 4).unwrap();
        assert_eq!(cut.value, vec![0xff; 4]);
        assert_eq!(cut.omitted, MissingData::Count(6));
    }

    /// Helper to create debug offsets with `LongObject` offsets for testing.
    fn create_long_test_debug_offsets() -> PyDebugOffsets {
        let mut offsets = crate::offsets::test_offsets();
        offsets.long_object.size =
            crate::offsets::RemoteStructSize::from_wire(32).expect("nonzero test long-object size");
        offsets.long_object.lv_tag = StructOffset::new(8);
        offsets.long_object.ob_digit = StructOffset::new(16);
        offsets
    }

    /// Encode an `i64` as a `PyLongObject` in mock memory.
    ///
    /// `lv_tag` stores the digit count above its low three bits. CPython tag
    /// values 0, 1, and 2 mean positive, zero, and negative. This helper writes
    /// tag 0 with no digits for zero, which the reader accepts for this fixture.
    fn setup_long_object(mock: &MockProcess, offsets: &PyDebugOffsets, addr: usize, value: i64) {
        let lv_tag_off = offsets.long_object.lv_tag.as_usize();
        let ob_digit_off = offsets.long_object.ob_digit.as_usize();
        let obj_size = offsets.long_object.size.as_usize();

        let negative = value < 0;
        let abs_value = value.unsigned_abs();

        // Calculate digits (base 2^30 representation)
        let mut digits = Vec::new();
        let mut remaining = abs_value;
        if remaining == 0 {
            // Zero has no digits
        } else {
            while remaining > 0 {
                digits.push((remaining % (1u64 << PYLONG_BITS_IN_DIGIT)) as u32);
                remaining >>= PYLONG_BITS_IN_DIGIT;
            }
        }

        let size = digits.len();

        let sign_bits: usize = if negative { PYLONG_SIGN_NEGATIVE } else { 0 };
        let lv_tag: usize = sign_bits | (size << PYLONG_NON_SIZE_BITS);

        let buf_size = obj_size.max(ob_digit_off + PYLONG_DIGIT_BYTES * digits.len());
        let mut buffer = vec![0u8; buf_size];

        buffer[lv_tag_off..lv_tag_off + 8].copy_from_slice(&lv_tag.to_ne_bytes());

        for (i, &digit) in digits.iter().enumerate() {
            let offset = ob_digit_off + i * PYLONG_DIGIT_BYTES;
            if offset + PYLONG_DIGIT_BYTES <= buffer.len() {
                buffer[offset..offset + PYLONG_DIGIT_BYTES].copy_from_slice(&digit.to_ne_bytes());
            }
        }

        mock.set_memory(addr, &buffer);
    }

    #[test]
    fn test_read_py_long_zero() {
        // GIVEN
        let mock = MockProcess::new(1234);
        let offsets = create_long_test_debug_offsets();

        setup_long_object(&mock, &offsets, 0x10000, 0);

        // WHEN
        let result = read_py_long(&mock, &offsets, RemoteAddress::new(0x10000))
            .expect("read zero Python integer");

        // THEN
        assert_eq!(result, 0);
    }

    #[test]
    fn test_read_py_long_small_negative() {
        // GIVEN
        let mock = MockProcess::new(1234);
        let offsets = create_long_test_debug_offsets();

        // WHEN / THEN
        // Test small negative integers
        for value in [-1i64, -42, -100, -255, -1000, -1_000_000] {
            setup_long_object(&mock, &offsets, 0x30000, value);
            let result = read_py_long(&mock, &offsets, RemoteAddress::new(0x30000))
                .unwrap_or_else(|error| panic!("failed for value {value}: {error}"));
            assert_eq!(result, value, "mismatch for value {value}");
        }
    }

    #[test]
    fn test_read_py_long_boundary_single_digit() {
        // GIVEN
        let mock = MockProcess::new(1234);
        let offsets = create_long_test_debug_offsets();

        // Maximum value that fits in one 30-bit digit: 2^30 - 1
        let max_single_digit: i64 = (1 << 30) - 1; // 1073741823

        setup_long_object(&mock, &offsets, 0x40000, max_single_digit);

        // WHEN
        let result = read_py_long(&mock, &offsets, RemoteAddress::new(0x40000))
            .expect("read largest single-digit Python integer");

        // THEN
        assert_eq!(result, max_single_digit);
    }

    #[test]
    fn test_read_py_long_two_digits() {
        // GIVEN
        let mock = MockProcess::new(1234);
        let offsets = create_long_test_debug_offsets();

        // Value requiring two 30-bit digits: 2^30 = 1073741824
        // Represented as: [0, 1] meaning 0 * 2^0 + 1 * 2^30
        let two_digit_value: i64 = 1 << 30; // 1073741824

        setup_long_object(&mock, &offsets, 0x50000, two_digit_value);

        // WHEN
        let result = read_py_long(&mock, &offsets, RemoteAddress::new(0x50000))
            .expect("read two-digit Python integer");

        // THEN
        assert_eq!(result, two_digit_value);
    }

    #[test]
    fn test_read_py_long_negative_large() {
        // GIVEN
        let mock = MockProcess::new(1234);
        let offsets = create_long_test_debug_offsets();

        // Test large negative values
        let value: i64 = -5_000_000_000;

        setup_long_object(&mock, &offsets, 0x70000, value);

        // WHEN
        let result = read_py_long(&mock, &offsets, RemoteAddress::new(0x70000))
            .expect("read negative multi-digit Python integer");

        // THEN
        assert_eq!(result, value);
    }
}
