//! Unit Tests for `parse_linetable` Function.
//!
//! Tests the PEP 626 line table parser which maps bytecode offsets to source
//! locations. The line table is a compressed format with multiple entry types.
//!
//! Entry type codes (stored in bits 7-3 of first byte):
//! - 0-9:  Short forms - compact encoding for same-line locations
//! - 10:   One-line form (code - 10 = delta), so code 10 means delta 0
//! - 11:   One-line form (code - 10 = delta), so code 11 means delta +1
//! - 12:   One-line form (code - 10 = delta), so code 12 means delta +2
//! - 13:   No-column form - line info only, no column data
//! - 14:   Long form - full location with start/end line and column
//! - 15:   No-location - compiler-generated code with no source mapping
//!
//! First byte format: bits 7-3 = code, bits 2-0 = (length-1)
//! where length = number of 16-bit bytecode instructions covered
//!
//! Implementation note: `computed_line` is cumulative state that gets updated
//! by entries with line deltas (codes 10-14), but short forms (0-9) just
//! use the current `computed_line` without modifying it.

use chronon::python::objects::code::parse_linetable;
use chronon::types::LocationInfo;

/// Helper to create a first byte with given code and length.
/// First byte format: bits 7-3 = code, bits 2-0 = (length-1)
fn make_first_byte(code: u8, length: u8) -> u8 {
    ((code & 0x0F) << 3) | ((length - 1) & 0x07)
}

/// Helper to construct a `LocationInfo` for comparison.
const fn loc(lineno: i32, end_lineno: i32, column: i32, end_column: i32) -> LocationInfo {
    LocationInfo {
        lineno,
        end_lineno,
        column,
        end_column,
    }
}

/// No-location constant for readability.
const NO_LOCATION: LocationInfo = loc(-1, -1, -1, -1);

/// Helper to encode unsigned varint (6 bits per byte, bit 6 = continuation flag).
fn encode_varint(mut val: u32) -> Vec<u8> {
    let mut result = Vec::new();
    loop {
        let chunk = (val & 0x3F) as u8; // Extract lower 6 bits
        val >>= 6;
        if val == 0 {
            result.push(chunk); // Last byte: continuation flag = 0
            break;
        }
        result.push(chunk | 0x40); // More bytes: continuation flag = 1
    }
    result
}

/// Helper to encode signed varint using zigzag encoding.
/// Maps: 0→0, -1→1, 1→2, -2→3, 2→4, etc.
fn encode_signed_varint(value: i32) -> Vec<u8> {
    let zigzag_encoded = if value >= 0 {
        (value as u32) << 1
    } else {
        (((-value) as u32) << 1) | 1
    };
    encode_varint(zigzag_encoded)
}

#[cfg(test)]
mod parse_linetable_tests {
    use super::*;

    #[test]
    fn test_no_location_entry() {
        // GIVEN
        let linetable = vec![make_first_byte(15, 1)];
        let mut info = LocationInfo::default();

        // WHEN
        let result = parse_linetable(0, &linetable, 100, &mut info);

        // THEN
        assert!(result, "Should find location at address 0");
        assert_eq!(
            info, NO_LOCATION,
            "No-location entry should set all fields to -1"
        );
    }

    #[test]
    fn test_no_location_multiple_instructions() {
        // GIVEN
        let linetable = vec![make_first_byte(15, 8)];
        let mut info = LocationInfo::default();

        // WHEN
        let result = parse_linetable(4, &linetable, 100, &mut info);

        // THEN
        assert!(result, "Should find location at address 4");
        assert_eq!(
            info, NO_LOCATION,
            "No-location entry should set all fields to -1"
        );
    }

    #[test]
    fn test_long_form_basic() {
        // GIVEN
        let mut linetable = vec![make_first_byte(14, 1)];
        linetable.extend(encode_signed_varint(5)); // line delta
        linetable.extend(encode_varint(2)); // end line delta
        linetable.extend(encode_varint(11)); // column (10 + 1)
        linetable.extend(encode_varint(21)); // end column (20 + 1)
        let mut info = LocationInfo::default();

        // WHEN
        let result = parse_linetable(0, &linetable, 100, &mut info);

        // THEN
        assert!(result, "Should find location");
        assert_eq!(info, loc(105, 107, 10, 20));
    }

    #[test]
    fn test_long_form_negative_line_delta() {
        // GIVEN
        let mut linetable = vec![make_first_byte(14, 1)];
        linetable.extend(encode_signed_varint(-3)); // line delta = -3
        linetable.extend(encode_varint(0)); // end line delta = 0
        linetable.extend(encode_varint(1)); // column = 0
        linetable.extend(encode_varint(1)); // end column = 0
        let mut info = LocationInfo::default();

        // WHEN
        let result = parse_linetable(0, &linetable, 100, &mut info);

        // THEN
        assert!(result);
        assert_eq!(info, loc(97, 97, 0, 0));
    }

    #[test]
    fn test_long_form_multi_byte_varint() {
        // GIVEN
        let mut linetable = vec![make_first_byte(14, 1)];
        linetable.extend(encode_signed_varint(0)); // line delta = 0
        linetable.extend(encode_varint(0)); // end line delta = 0
        linetable.extend(encode_varint(201)); // column = 200 (encoded as 201)
        linetable.extend(encode_varint(256)); // end column = 255
        let mut info = LocationInfo::default();

        // WHEN
        let result = parse_linetable(0, &linetable, 50, &mut info);

        // THEN
        assert!(result);
        assert_eq!(info, loc(50, 50, 200, 255));
    }

    #[test]
    fn test_no_columns_form() {
        // GIVEN
        let mut linetable = vec![make_first_byte(13, 1)];
        linetable.extend(encode_signed_varint(10));
        let mut info = LocationInfo::default();

        // WHEN
        let result = parse_linetable(0, &linetable, 100, &mut info);

        // THEN
        assert!(result);
        assert_eq!(info, loc(110, 110, -1, -1));
    }

    #[test]
    fn test_no_columns_negative_delta() {
        // GIVEN
        let mut linetable = vec![make_first_byte(13, 1)];
        linetable.extend(encode_signed_varint(-5));
        let mut info = LocationInfo::default();

        // WHEN
        let result = parse_linetable(0, &linetable, 100, &mut info);

        // THEN
        assert!(result);
        assert_eq!(info, loc(95, 95, -1, -1));
    }

    #[test]
    fn test_one_line_form_code_10_zero_delta() {
        // GIVEN
        let linetable = vec![
            make_first_byte(10, 1),
            5,  // column
            15, // end_column
        ];
        let mut info = LocationInfo::default();

        // WHEN
        let result = parse_linetable(0, &linetable, 100, &mut info);

        // THEN
        assert!(result);
        assert_eq!(info, loc(100, 100, 5, 15));
    }

    #[test]
    fn test_one_line_form_code_11_plus_one_delta() {
        // GIVEN
        let linetable = vec![
            make_first_byte(11, 1),
            10, // column
            20, // end_column
        ];
        let mut info = LocationInfo::default();

        // WHEN
        let result = parse_linetable(0, &linetable, 100, &mut info);

        // THEN
        assert!(result);
        assert_eq!(info, loc(101, 101, 10, 20));
    }

    #[test]
    fn test_one_line_form_code_12_plus_two_delta() {
        // GIVEN
        let linetable = vec![
            make_first_byte(12, 1),
            0,  // column
            25, // end_column
        ];
        let mut info = LocationInfo::default();

        // WHEN
        let result = parse_linetable(0, &linetable, 100, &mut info);

        // THEN
        assert!(result);
        assert_eq!(info, loc(102, 102, 0, 25));
    }

    #[test]
    fn test_one_line_form_missing_bytes() {
        // GIVEN
        let linetable = vec![make_first_byte(11, 1)];
        let mut info = LocationInfo::default();

        // WHEN
        let result = parse_linetable(0, &linetable, 100, &mut info);

        // THEN
        assert!(result);
        assert_eq!(info, loc(101, 101, -1, -1));
    }

    #[test]
    fn test_short_form_code_1() {
        // GIVEN
        let linetable = vec![
            make_first_byte(1, 1),
            0x35, // 0b00110101
        ];
        let mut info = LocationInfo::default();

        // WHEN
        let result = parse_linetable(0, &linetable, 100, &mut info);

        // THEN
        assert!(result);
        assert_eq!(info, loc(100, 100, 11, 16));
    }

    #[test]
    fn test_short_form_code_5() {
        // GIVEN
        let linetable = vec![
            make_first_byte(5, 1),
            0x27, // 0b00100111
        ];
        let mut info = LocationInfo::default();

        // WHEN
        let result = parse_linetable(0, &linetable, 50, &mut info);

        // THEN
        assert!(result);
        assert_eq!(info, loc(50, 50, 42, 49));
    }

    #[test]
    fn test_short_form_code_9_max() {
        // GIVEN
        let linetable = vec![make_first_byte(9, 1), 0x7F];
        let mut info = LocationInfo::default();

        // WHEN
        let result = parse_linetable(0, &linetable, 1, &mut info);

        // THEN
        assert!(result);
        assert_eq!(info, loc(1, 1, 79, 94));
    }

    #[test]
    fn test_short_form_invalid_second_byte_bit7_set() {
        // GIVEN
        let linetable = vec![
            make_first_byte(5, 1),
            0x80, // 0b10000000 - bit 7 is set, invalid!
        ];
        let mut info = LocationInfo::default();

        // WHEN
        let result = parse_linetable(0, &linetable, 100, &mut info);

        // THEN
        assert!(
            !result,
            "Should return false when second byte has bit 7 set"
        );
    }

    #[test]
    fn test_short_form_missing_second_byte() {
        // GIVEN
        let linetable = vec![make_first_byte(3, 1)];
        let mut info = LocationInfo::default();

        // WHEN
        let result = parse_linetable(0, &linetable, 100, &mut info);

        // THEN
        assert!(!result, "Should return false when second byte is missing");
    }

    #[test]
    fn test_query_address_before_range() {
        // GIVEN
        let linetable = vec![make_first_byte(15, 1)];
        let mut info = LocationInfo::default();

        // WHEN
        let result = parse_linetable(5, &linetable, 100, &mut info);

        // THEN
        assert!(
            !result,
            "Should not find location for address after entry range"
        );
    }

    #[test]
    fn test_query_address_at_start() {
        // GIVEN
        let mut linetable = vec![make_first_byte(13, 3)];
        linetable.extend(encode_signed_varint(5));
        let mut info = LocationInfo::default();

        // WHEN
        let result = parse_linetable(0, &linetable, 100, &mut info);

        // THEN
        assert!(result, "Should find location at start of range");
        assert_eq!(info, loc(105, 105, -1, -1));
    }

    #[test]
    fn test_query_address_at_end_minus_one() {
        // GIVEN
        let mut linetable = vec![make_first_byte(13, 5)];
        linetable.extend(encode_signed_varint(5));
        let mut info = LocationInfo::default();

        // WHEN
        let result = parse_linetable(4, &linetable, 100, &mut info);

        // THEN
        assert!(result, "Should find location at end-1 of range");
        assert_eq!(info, loc(105, 105, -1, -1));
    }

    #[test]
    fn test_query_address_at_end_not_included() {
        // GIVEN
        let mut linetable = vec![make_first_byte(13, 5)];
        linetable.extend(encode_signed_varint(5));
        let mut info = LocationInfo::default();

        // WHEN
        let result = parse_linetable(5, &linetable, 100, &mut info);

        // THEN
        assert!(!result, "Should NOT find location at end_addr (exclusive)");
    }

    #[test]
    fn test_multiple_entries_first_match() {
        // GIVEN
        let mut linetable = vec![make_first_byte(13, 3)];
        linetable.extend(encode_signed_varint(5));
        linetable.push(make_first_byte(13, 2));
        linetable.extend(encode_signed_varint(5));
        let mut info = LocationInfo::default();

        // WHEN
        let result = parse_linetable(1, &linetable, 100, &mut info);

        // THEN
        assert!(result, "Should find location in first entry");
        assert_eq!(info, loc(105, 105, -1, -1));
    }

    #[test]
    fn test_multiple_entries_second_match() {
        // GIVEN
        let mut linetable = vec![make_first_byte(13, 3)];
        linetable.extend(encode_signed_varint(5));
        linetable.push(make_first_byte(13, 2));
        linetable.extend(encode_signed_varint(5));
        let mut info = LocationInfo::default();

        // WHEN
        let result = parse_linetable(3, &linetable, 100, &mut info);

        // THEN
        assert!(result, "Should find location in second entry");
        assert_eq!(info, loc(110, 110, -1, -1));
    }

    #[test]
    fn test_multiple_entries_cumulative_line_delta() {
        // GIVEN
        let mut linetable = Vec::new();
        linetable.push(make_first_byte(13, 2));
        linetable.extend(encode_signed_varint(10));
        linetable.push(make_first_byte(13, 2));
        linetable.extend(encode_signed_varint(5));
        linetable.push(make_first_byte(13, 2));
        linetable.extend(encode_signed_varint(-3));

        let expected_mappings: &[(usize, LocationInfo)] = &[
            (0, loc(110, 110, -1, -1)),
            (1, loc(110, 110, -1, -1)),
            (2, loc(115, 115, -1, -1)),
            (3, loc(115, 115, -1, -1)),
            (4, loc(112, 112, -1, -1)),
            (5, loc(112, 112, -1, -1)),
        ];

        for (addr, expected) in expected_mappings {
            // WHEN
            let mut info = LocationInfo::default();
            let result = parse_linetable(*addr, &linetable, 100, &mut info);

            // THEN
            assert!(result, "Address {addr} should be found");
            assert_eq!(info, *expected, "Address {addr} has wrong location");
        }
    }

    #[test]
    fn test_multiple_entries_mixed_types() {
        // GIVEN
        let mut linetable = vec![make_first_byte(2, 1), 0x10];
        linetable.push(make_first_byte(11, 1));
        linetable.push(5);
        linetable.push(10);
        linetable.push(make_first_byte(13, 2));
        linetable.extend(encode_signed_varint(2));
        let mut info = LocationInfo::default();

        // WHEN (test address 0 - short form)
        let result = parse_linetable(0, &linetable, 50, &mut info);

        // THEN
        assert!(result);
        assert_eq!(info, loc(50, 50, 17, 17));

        // WHEN (test address 1 - one-line form)
        let result = parse_linetable(1, &linetable, 50, &mut info);

        // THEN
        assert!(result);
        assert_eq!(info, loc(51, 51, 5, 10));

        // WHEN (test address 2 - no-columns)
        let result = parse_linetable(2, &linetable, 50, &mut info);

        // THEN
        assert!(result);
        assert_eq!(info, loc(53, 53, -1, -1));
    }

    #[test]
    fn test_empty_linetable() {
        // GIVEN
        let linetable: Vec<u8> = vec![];
        let mut info = LocationInfo::default();

        // WHEN
        let result = parse_linetable(0, &linetable, 100, &mut info);

        // THEN
        assert!(!result, "Empty linetable should return false");
    }

    #[test]
    fn test_zero_terminated_linetable() {
        // GIVEN
        let mut linetable = vec![make_first_byte(13, 1)];
        linetable.extend(encode_signed_varint(5));
        linetable.push(0); // Terminator
        let mut info = LocationInfo::default();

        // WHEN
        let result = parse_linetable(0, &linetable, 100, &mut info);

        // THEN
        assert!(result, "Should find first entry");
        assert_eq!(info, loc(105, 105, -1, -1));

        // WHEN (query after first entry)
        let result = parse_linetable(5, &linetable, 100, &mut info);

        // THEN
        assert!(!result, "Should not process entries after zero byte");
    }

    #[test]
    fn test_single_entry_covering_many_instructions() {
        // GIVEN
        let mut linetable = vec![make_first_byte(13, 8)];
        linetable.extend(encode_signed_varint(20));
        let expected = loc(120, 120, -1, -1);

        for addr in [0, 3, 7] {
            // WHEN
            let mut info = LocationInfo::default();
            let result = parse_linetable(addr, &linetable, 100, &mut info);

            // THEN
            assert!(result, "Should find location at address {addr}");
            assert_eq!(info, expected, "All addresses should map to same location");
        }

        // WHEN (test address 8 - should be outside range)
        let mut info = LocationInfo::default();
        let result = parse_linetable(8, &linetable, 100, &mut info);

        // THEN
        assert!(!result, "Address 8 should be outside range");
    }

    #[test]
    fn test_varint_zero() {
        // GIVEN
        let mut linetable = vec![make_first_byte(14, 1)];
        linetable.extend(encode_signed_varint(0));
        linetable.extend(encode_varint(0));
        linetable.extend(encode_varint(1));
        linetable.extend(encode_varint(1));
        let mut info = LocationInfo::default();

        // WHEN
        let result = parse_linetable(0, &linetable, 100, &mut info);

        // THEN
        assert!(result);
        assert_eq!(info, loc(100, 100, 0, 0));
    }

    #[test]
    fn test_varint_max_single_byte() {
        // GIVEN
        let mut linetable = vec![make_first_byte(14, 1)];
        linetable.extend(encode_signed_varint(63));
        linetable.extend(encode_varint(0));
        linetable.extend(encode_varint(1));
        linetable.extend(encode_varint(1));
        let mut info = LocationInfo::default();

        // WHEN
        let result = parse_linetable(0, &linetable, 100, &mut info);

        // THEN
        assert!(result);
        assert_eq!(info, loc(163, 163, 0, 0));
    }

    #[test]
    fn test_varint_requires_two_bytes() {
        // GIVEN
        let mut linetable = vec![make_first_byte(14, 1)];
        linetable.extend(encode_signed_varint(64));
        linetable.extend(encode_varint(0));
        linetable.extend(encode_varint(1));
        linetable.extend(encode_varint(1));
        let mut info = LocationInfo::default();

        // WHEN
        let result = parse_linetable(0, &linetable, 100, &mut info);

        // THEN
        assert!(result);
        assert_eq!(info, loc(164, 164, 0, 0));
    }

    #[test]
    fn test_signed_varint_negative_one() {
        // GIVEN
        let mut linetable = vec![make_first_byte(14, 1)];
        linetable.extend(encode_signed_varint(-1));
        linetable.extend(encode_varint(0));
        linetable.extend(encode_varint(1));
        linetable.extend(encode_varint(1));
        let mut info = LocationInfo::default();

        // WHEN
        let result = parse_linetable(0, &linetable, 100, &mut info);

        // THEN
        assert!(result);
        assert_eq!(info, loc(99, 99, 0, 0));
    }

    #[test]
    fn test_length_encoding_1_to_8() {
        // GIVEN
        let expected = loc(105, 105, -1, -1);

        for length in 1..=8 {
            // GIVEN (per iteration)
            let mut linetable = vec![make_first_byte(13, length)];
            linetable.extend(encode_signed_varint(5));
            let mut info = LocationInfo::default();

            // WHEN (query last valid address)
            let last_addr = (length - 1) as usize;
            let result = parse_linetable(last_addr, &linetable, 100, &mut info);

            // THEN
            assert!(
                result,
                "Should find address {last_addr} for length {length}"
            );
            assert_eq!(info, expected);

            // WHEN (query first invalid address)
            let result = parse_linetable(length as usize, &linetable, 100, &mut info);

            // THEN
            assert!(
                !result,
                "Should NOT find address {length} for length {length}"
            );
        }
    }

    #[test]
    fn test_truncated_varint_in_long_form() {
        // GIVEN
        let mut linetable = vec![make_first_byte(14, 1)];
        linetable.push(0x40); // Continuation flag set but no next byte
        let mut info = LocationInfo::default();

        // WHEN
        let result = parse_linetable(0, &linetable, 100, &mut info);

        // THEN
        assert!(result, "Should still return true even with truncated data");
        assert_eq!(info, loc(100, 100, -1, -1));
    }

    #[test]
    fn test_no_columns_truncated() {
        // GIVEN
        let linetable = vec![make_first_byte(13, 1)];
        let mut info = LocationInfo::default();

        // WHEN
        let result = parse_linetable(0, &linetable, 100, &mut info);

        // THEN
        assert!(result);
        assert_eq!(info, loc(100, 100, -1, -1));
    }

    #[test]
    fn test_realistic_function_with_multiple_lines() {
        // GIVEN
        let mut linetable = Vec::new();
        linetable.push(make_first_byte(13, 2));
        linetable.extend(encode_signed_varint(0));
        linetable.push(make_first_byte(13, 3));
        linetable.extend(encode_signed_varint(1));
        linetable.push(make_first_byte(13, 1));
        linetable.extend(encode_signed_varint(1));

        let expected_mappings: &[(usize, LocationInfo)] = &[
            (0, loc(100, 100, -1, -1)),
            (1, loc(100, 100, -1, -1)),
            (2, loc(101, 101, -1, -1)),
            (3, loc(101, 101, -1, -1)),
            (4, loc(101, 101, -1, -1)),
            (5, loc(102, 102, -1, -1)),
        ];

        for (addr, expected) in expected_mappings {
            // WHEN
            let mut info = LocationInfo::default();
            let result = parse_linetable(*addr, &linetable, 100, &mut info);

            // THEN
            assert!(result, "Address {addr} should be found");
            assert_eq!(info, *expected, "Address {addr} has wrong location");
        }
    }

    #[test]
    fn test_realistic_with_compiler_generated_code() {
        // GIVEN
        let mut linetable = Vec::new();
        linetable.push(make_first_byte(13, 2));
        linetable.extend(encode_signed_varint(0));
        linetable.push(make_first_byte(15, 2));
        linetable.push(make_first_byte(13, 1));
        linetable.extend(encode_signed_varint(1));

        let expected_mappings: &[(usize, LocationInfo)] = &[
            (0, loc(50, 50, -1, -1)),
            (1, loc(50, 50, -1, -1)),
            (2, NO_LOCATION),
            (3, NO_LOCATION),
            (4, loc(51, 51, -1, -1)),
        ];

        for (addr, expected) in expected_mappings {
            // WHEN
            let mut info = LocationInfo::default();
            let result = parse_linetable(*addr, &linetable, 50, &mut info);

            // THEN
            assert!(result, "Address {addr} should be found");
            assert_eq!(info, *expected, "Address {addr} has wrong location");
        }
    }

    #[test]
    fn test_all_short_form_codes() {
        // GIVEN
        let codes = 1..=9u8;

        for code in codes {
            // GIVEN (per iteration)
            let linetable = vec![make_first_byte(code, 1), 0x00];
            let mut info = LocationInfo::default();

            // WHEN
            let result = parse_linetable(0, &linetable, 100, &mut info);

            // THEN
            assert!(result, "Short form code {code} should succeed");
            let expected_col = i32::from(code << 3);
            assert_eq!(info, loc(100, 100, expected_col, expected_col));
        }
    }

    #[test]
    fn test_long_form_with_large_line_span() {
        // GIVEN
        let mut linetable = vec![make_first_byte(14, 1)];
        linetable.extend(encode_signed_varint(0));
        linetable.extend(encode_varint(100));
        linetable.extend(encode_varint(1));
        linetable.extend(encode_varint(1));
        let mut info = LocationInfo::default();

        // WHEN
        let result = parse_linetable(0, &linetable, 1, &mut info);

        // THEN
        assert!(result);
        assert_eq!(info, loc(1, 101, 0, 0));
    }

    #[test]
    fn test_sequential_short_forms_same_line() {
        // GIVEN
        let linetable = vec![make_first_byte(1, 2), 0x05, make_first_byte(2, 2), 0x05];

        let expected_mappings: &[(usize, LocationInfo)] = &[
            (0, loc(50, 50, 8, 13)),
            (1, loc(50, 50, 8, 13)),
            (2, loc(50, 50, 16, 21)),
            (3, loc(50, 50, 16, 21)),
        ];

        for (addr, expected) in expected_mappings {
            // WHEN
            let mut info = LocationInfo::default();
            let result = parse_linetable(*addr, &linetable, 50, &mut info);

            // THEN
            assert!(result, "Address {addr} should be found");
            assert_eq!(info, *expected, "Address {addr} has wrong location");
        }
    }

    #[test]
    fn test_no_location_does_not_affect_computed_line() {
        // GIVEN
        let mut linetable = Vec::new();
        linetable.push(make_first_byte(13, 1));
        linetable.extend(encode_signed_varint(5));
        linetable.push(make_first_byte(15, 1));
        linetable.push(make_first_byte(13, 1));
        linetable.extend(encode_signed_varint(2));

        let expected_mappings: &[(usize, LocationInfo)] = &[
            (0, loc(105, 105, -1, -1)),
            (1, NO_LOCATION),
            (2, loc(107, 107, -1, -1)),
        ];

        for (addr, expected) in expected_mappings {
            // WHEN
            let mut info = LocationInfo::default();
            let result = parse_linetable(*addr, &linetable, 100, &mut info);

            // THEN
            assert!(result, "Address {addr} should be found");
            assert_eq!(info, *expected, "Address {addr} has wrong location");
        }
    }

    #[test]
    fn test_varint_continuation_flags() {
        // GIVEN
        let mut linetable = vec![make_first_byte(14, 1)];
        linetable.extend(encode_signed_varint(0));
        linetable.extend(encode_varint(0));
        linetable.extend(encode_varint(4097));
        linetable.extend(encode_varint(1));
        let mut info = LocationInfo::default();

        // WHEN
        let result = parse_linetable(0, &linetable, 1, &mut info);

        // THEN
        assert!(result);
        assert_eq!(info, loc(1, 1, 4096, 0));
    }

    #[test]
    fn test_negative_firstlineno() {
        // GIVEN
        let mut linetable = vec![make_first_byte(13, 1)];
        linetable.extend(encode_signed_varint(10));
        let mut info = LocationInfo::default();

        // WHEN
        let result = parse_linetable(0, &linetable, -5, &mut info);

        // THEN
        assert!(result);
        assert_eq!(info, loc(5, 5, -1, -1));
    }

    #[test]
    fn test_mixed_positive_and_negative_deltas() {
        // GIVEN
        let mut linetable = Vec::new();
        linetable.push(make_first_byte(13, 1));
        linetable.extend(encode_signed_varint(0));
        linetable.push(make_first_byte(13, 1));
        linetable.extend(encode_signed_varint(10));
        linetable.push(make_first_byte(13, 1));
        linetable.extend(encode_signed_varint(-5));
        linetable.push(make_first_byte(13, 1));
        linetable.extend(encode_signed_varint(15));

        let expected_mappings: &[(usize, LocationInfo)] = &[
            (0, loc(100, 100, -1, -1)),
            (1, loc(110, 110, -1, -1)),
            (2, loc(105, 105, -1, -1)),
            (3, loc(120, 120, -1, -1)),
        ];

        for (addr, expected) in expected_mappings {
            // WHEN
            let mut info = LocationInfo::default();
            let result = parse_linetable(*addr, &linetable, 100, &mut info);

            // THEN
            assert!(result, "Address {addr} should be found");
            assert_eq!(info, *expected, "Address {addr} has wrong location");
        }
    }

    #[test]
    fn test_query_very_large_address() {
        // GIVEN
        let mut linetable = vec![make_first_byte(13, 1)];
        linetable.extend(encode_signed_varint(0));
        let mut info = LocationInfo::default();

        // WHEN
        let result = parse_linetable(1_000_000, &linetable, 100, &mut info);

        // THEN
        assert!(!result, "Should not find location for address beyond table");
    }

    #[test]
    fn test_short_form_with_zero_span() {
        // GIVEN
        let linetable = vec![
            make_first_byte(3, 1),
            0x00, // Upper nibble = 0, lower nibble (span) = 0
        ];
        let mut info = LocationInfo::default();

        // WHEN
        let result = parse_linetable(0, &linetable, 50, &mut info);

        // THEN
        assert!(result);
        assert_eq!(info, loc(50, 50, 24, 24));
    }
}

mod fixtures;

#[cfg(test)]
mod real_data_tests {
    use super::*;
    use crate::fixtures::{load_linetable_fixtures, LinetableFixture, Position};

    /// Parse at a byte offset, converting to instruction index.
    fn parse_at_offset(fixture: &LinetableFixture, offset: usize) -> (bool, LocationInfo) {
        let mut info = LocationInfo::default();
        let instr = offset / 2;
        let ok = parse_linetable(instr, &fixture.linetable, fixture.firstlineno, &mut info);
        (ok, info)
    }

    #[test]
    fn test_all_positions_parse_successfully() {
        // GIVEN
        let fixtures = load_linetable_fixtures();

        for fixture in &fixtures {
            for pos in &fixture.positions {
                // WHEN
                let (ok, _) = parse_at_offset(fixture, pos.offset);

                // THEN
                assert!(
                    ok,
                    "{} offset {} should parse",
                    fixture.function_name, pos.offset
                );
            }
        }
    }

    #[test]
    fn test_positions_match_expected() {
        // GIVEN
        let fixtures = load_linetable_fixtures();

        for fixture in &fixtures {
            for pos in &fixture.positions {
                // WHEN
                let (ok, info) = parse_at_offset(fixture, pos.offset);

                // THEN
                assert!(
                    ok,
                    "{} offset {} should parse",
                    fixture.function_name, pos.offset
                );
                assert_position_eq(&fixture.function_name, pos, &info);
            }
        }
    }

    fn assert_position_eq(func: &str, expected: &Position, actual: &LocationInfo) {
        assert_eq!(
            actual.lineno, expected.lineno,
            "{} offset {}: lineno expected {}, got {}",
            func, expected.offset, expected.lineno, actual.lineno
        );
        assert_eq!(
            actual.end_lineno, expected.end_lineno,
            "{} offset {}: end_lineno expected {}, got {}",
            func, expected.offset, expected.end_lineno, actual.end_lineno
        );
        assert_eq!(
            actual.column, expected.column,
            "{} offset {}: column expected {}, got {}",
            func, expected.offset, expected.column, actual.column
        );
        assert_eq!(
            actual.end_column, expected.end_column,
            "{} offset {}: end_column expected {}, got {}",
            func, expected.offset, expected.end_column, actual.end_column
        );
    }

    #[test]
    fn test_linetable_entry_type_coverage() {
        // GIVEN
        let fixtures = load_linetable_fixtures();
        let mut seen = [false; 5]; // short, one_line, no_columns, long, no_location

        // WHEN
        for fixture in &fixtures {
            for &byte in &fixture.linetable {
                if byte == 0 {
                    continue;
                }
                match (byte >> 3) & 0x0F {
                    0..=9 => seen[0] = true,
                    10..=12 => seen[1] = true,
                    13 => seen[2] = true,
                    14 => seen[3] = true,
                    15 => seen[4] = true,
                    _ => {}
                }
            }
        }

        // THEN
        eprintln!(
            "Entry types: short={}, one_line={}, no_col={}, long={}, no_loc={}",
            seen[0], seen[1], seen[2], seen[3], seen[4]
        );
    }
}
