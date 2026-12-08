//! Code Object Parsing - Python bytecode line table and frame info construction.
//!
//! PEP 626 line table format parsing for mapping bytecode offsets to source locations.

use crate::offsets::{
    PY_CODE_LOCATION_INFO_LONG, PY_CODE_LOCATION_INFO_NONE, PY_CODE_LOCATION_INFO_NO_COLUMNS,
    PY_CODE_LOCATION_INFO_ONE_LINE0, PY_CODE_LOCATION_INFO_ONE_LINE1,
    PY_CODE_LOCATION_INFO_ONE_LINE2,
};
use chronon_process::LocationInfo;

const VARINT_DATA_BITS: u32 = 6;
const VARINT_DATA_MASK: u32 = 0x3F;
const VARINT_CONTINUATION_BIT: u32 = 0x40;
const VARINT_RESERVED_BIT: u32 = 0x80;
const VARINT_MAX_SHIFT: u32 = 30;

const ENTRY_CODE_SHIFT: u8 = 3;
const ENTRY_CODE_MASK: u8 = 0x0F;
const ENTRY_LENGTH_MASK: u8 = 0x07;
const ONE_LINE_CODE_BASE: i32 = 10;
const SHORT_FORM_INVALID_BIT: u8 = 0x80;
const SHORT_FORM_COLUMN_SHIFT: u8 = 3;
const SHORT_FORM_SECOND_BYTE_SHIFT: u8 = 4;
const SHORT_FORM_SPAN_MASK: u8 = 0x0F;

/// Scan a variable-length integer from the line table.
///
/// Encoding format: Each byte stores 6 bits of data (bits 0-5), bit 6 is continuation
/// flag (1 = more bytes follow, 0 = last byte), bit 7 is reserved.
/// Example: value 200 (0b11001000) encodes as [0x48, 0x03] = [0b01001000, 0b00000011]
enum VarintScan {
    Complete(u32),
    Truncated(u32),
    Invalid,
}

fn scan_varint_inner(ptr: &mut &[u8]) -> VarintScan {
    // CPython stores six payload bits per byte. Bit 6 continues the value and
    // bit 7 is reserved. Keep completed low chunks at EOF because the location
    // table reader can use a truncated prefix.
    if ptr.is_empty() {
        return VarintScan::Truncated(0);
    }
    let mut read = u32::from(ptr[0]);
    *ptr = &ptr[1..];
    if read & VARINT_RESERVED_BIT != 0 {
        return VarintScan::Invalid;
    }
    let mut val = read & VARINT_DATA_MASK;
    let mut shift = 0u32;
    while (read & VARINT_CONTINUATION_BIT) != 0 {
        if ptr.is_empty() {
            return VarintScan::Truncated(val);
        }
        if shift >= VARINT_MAX_SHIFT {
            return VarintScan::Invalid;
        }
        read = u32::from(ptr[0]);
        *ptr = &ptr[1..];
        if read & VARINT_RESERVED_BIT != 0 {
            return VarintScan::Invalid;
        }
        shift += VARINT_DATA_BITS;
        let data = read & VARINT_DATA_MASK;
        if data > (u32::MAX >> shift) {
            return VarintScan::Invalid;
        }
        val |= data << shift;
    }
    VarintScan::Complete(val)
}

#[cfg(test)]
fn scan_varint(ptr: &mut &[u8]) -> Option<u32> {
    match scan_varint_inner(ptr) {
        VarintScan::Complete(value) => Some(value),
        VarintScan::Truncated(_) | VarintScan::Invalid => None,
    }
}

fn scan_linetable_varint(ptr: &mut &[u8]) -> Option<u32> {
    match scan_varint_inner(ptr) {
        VarintScan::Complete(value) | VarintScan::Truncated(value) => Some(value),
        VarintScan::Invalid => None,
    }
}

/// Read CPython's signed varint. The low bit is the sign and the remaining
/// bits are the magnitude, so this is not standard zigzag encoding.
#[cfg(test)]
fn scan_signed_varint(ptr: &mut &[u8]) -> Option<i32> {
    let uval = scan_varint(ptr)?;
    decode_signed_varint(uval)
}

fn scan_linetable_signed_varint(ptr: &mut &[u8]) -> Option<i32> {
    let uval = scan_linetable_varint(ptr)?;
    decode_signed_varint(uval)
}

fn decode_signed_varint(uval: u32) -> Option<i32> {
    // Removing the sign bit leaves a magnitude no larger than `i32::MAX`.
    if (uval & 1) != 0 {
        i32::try_from(uval >> 1).ok()?.checked_neg()
    } else {
        i32::try_from(uval >> 1).ok()
    }
}

/// Read a single byte as i32, or -1 if empty.
/// Advances the pointer if a byte was read.
#[inline]
fn read_byte_as_i32(ptr: &mut &[u8]) -> i32 {
    if ptr.is_empty() {
        -1
    } else {
        let val = i32::from(ptr[0]);
        *ptr = &ptr[1..];
        val
    }
}

/// Line-table entries between two recorded decoder positions.
const CHECKPOINT_STRIDE: usize = 32;

/// Decoder state at a line-table entry boundary.
#[derive(Debug, Clone, Copy)]
struct LineCursor {
    /// Instruction offset of the next entry.
    addr: usize,
    /// Byte offset of the next entry in the table.
    offset: usize,
    /// Line number accumulated by the entries before it.
    line: i32,
}

/// Resumable [`parse_linetable`] positions for one code object.
///
/// Save a cursor after each full stride. Later lookups in that prefix
/// start at most one stride before the requested instruction.
#[derive(Debug, Default)]
pub(crate) struct LineTableCheckpoints(Vec<LineCursor>);

impl LineTableCheckpoints {
    pub(crate) fn can_index(addrq: usize, linetable: &[u8]) -> bool {
        addrq >= CHECKPOINT_STRIDE && linetable.len() >= CHECKPOINT_STRIDE
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Return exactly what [`parse_linetable`] returns for the same arguments.
    ///
    /// Every call on one value must pass the same `linetable` and
    /// `firstlineno`.
    pub(crate) fn locate(
        &mut self,
        addrq: usize,
        linetable: &[u8],
        firstlineno: i32,
    ) -> Option<LocationInfo> {
        // A lookup before the next checkpoint cannot complete another full stride.
        let end = self.0.partition_point(|cursor| cursor.addr <= addrq);
        let start = self.0[..end].last().copied();
        scan_linetable(addrq, linetable, firstlineno, start, |cursor| {
            self.0.push(cursor)
        })
    }
}

/// Find the source location for an instruction in a CPython 3.11+ table.
///
/// `addrq` is an instruction offset, not a byte offset. Entries cover
/// half-open ranges. A missing range or arithmetic overflow returns `None`.
/// Truncated varints keep completed chunks, and missing one-line columns
/// become `-1`.
pub fn parse_linetable(addrq: usize, linetable: &[u8], firstlineno: i32) -> Option<LocationInfo> {
    scan_linetable(addrq, linetable, firstlineno, None, |_| {})
}

fn scan_linetable(
    addrq: usize,
    linetable: &[u8],
    firstlineno: i32,
    start: Option<LineCursor>,
    mut save_checkpoint: impl FnMut(LineCursor),
) -> Option<LocationInfo> {
    chronon_process::debug_log!(
        "Line table parse start",
        "parse_linetable: addrq={}, firstlineno={}, linetable_len={}",
        addrq,
        firstlineno,
        linetable.len()
    );

    let mut info = LocationInfo::default();
    let (mut ptr, mut addr, mut computed_line) = match start {
        Some(cursor) => (linetable.get(cursor.offset..)?, cursor.addr, cursor.line),
        None => (linetable, 0, firstlineno),
    };
    let mut entries: usize = 0;

    while !ptr.is_empty() && ptr[0] != 0 {
        let first_byte = ptr[0];
        ptr = &ptr[1..];
        // First byte format: bits 7-3 = entry type code, bits 2-0 = (length-1)
        let code = (first_byte >> ENTRY_CODE_SHIFT) & ENTRY_CODE_MASK;
        let length = ((first_byte & ENTRY_LENGTH_MASK) + 1) as usize;
        let Some(end_addr) = addr.checked_add(length) else {
            return None; // Corrupt linetable data
        };

        match code {
            PY_CODE_LOCATION_INFO_NONE => {
                info.lineno = -1;
                info.end_lineno = -1;
                info.column = -1;
                info.end_column = -1;
            }
            PY_CODE_LOCATION_INFO_LONG => {
                let delta = scan_linetable_signed_varint(&mut ptr)?;
                let cl = computed_line.checked_add(delta)?;
                computed_line = cl;
                info.lineno = computed_line;
                {
                    let end_delta = scan_linetable_varint(&mut ptr)
                        .and_then(|value| i32::try_from(value).ok())?;
                    let el = computed_line.checked_add(end_delta)?;
                    info.end_lineno = el;
                    let column = scan_linetable_varint(&mut ptr)
                        .and_then(|value| i32::try_from(value).ok())?;
                    let end_column = scan_linetable_varint(&mut ptr)
                        .and_then(|value| i32::try_from(value).ok())?;
                    info.column = column.saturating_sub(1);
                    info.end_column = end_column.saturating_sub(1);
                }
            }
            PY_CODE_LOCATION_INFO_NO_COLUMNS => {
                let delta = scan_linetable_signed_varint(&mut ptr)?;
                let cl = computed_line.checked_add(delta)?;
                computed_line = cl;
                info.lineno = computed_line;
                info.end_lineno = computed_line;
                info.column = -1;
                info.end_column = -1;
            }
            PY_CODE_LOCATION_INFO_ONE_LINE0
            | PY_CODE_LOCATION_INFO_ONE_LINE1
            | PY_CODE_LOCATION_INFO_ONE_LINE2 => {
                // Forms 10, 11, and 12 add 0, 1, and 2 to the current line.
                let delta = i32::from(code) - ONE_LINE_CODE_BASE; // The selected codes keep the subtraction in range.
                let cl = computed_line.checked_add(delta)?;
                computed_line = cl;
                info.lineno = computed_line;
                info.end_lineno = computed_line;
                info.column = read_byte_as_i32(&mut ptr);
                info.end_column = read_byte_as_i32(&mut ptr);
            }
            // Short forms (codes 0-9) encode common same-line locations.
            // In the second byte, bit 7 must be clear, bits 6-4 supply the low
            // column bits, and bits 3-0 store the span.
            _ => {
                if ptr.is_empty() {
                    return None;
                }
                let second_byte = ptr[0];
                ptr = &ptr[1..];
                if (second_byte & SHORT_FORM_INVALID_BIT) != 0 {
                    return None; // Invalid: bit 7 should be clear
                }
                info.lineno = computed_line;
                info.end_lineno = computed_line;
                // Column combines code (bits 3-0) shifted left 3, plus upper nibble of second byte
                info.column = i32::from(
                    (code << SHORT_FORM_COLUMN_SHIFT)
                        | (second_byte >> SHORT_FORM_SECOND_BYTE_SHIFT),
                );
                info.end_column = info
                    .column
                    .saturating_add(i32::from(second_byte & SHORT_FORM_SPAN_MASK));
            }
        }

        if addr <= addrq && end_addr > addrq {
            chronon_process::debug_log!("Line table entry found",
                       "parse_linetable: found location - lineno={}, end_lineno={}, column={}, end_column={}",
                       info.lineno, info.end_lineno, info.column, info.end_column);
            return Some(info);
        }
        addr = end_addr;
        entries += 1;
        if entries.is_multiple_of(CHECKPOINT_STRIDE) {
            save_checkpoint(LineCursor {
                addr,
                offset: linetable.len() - ptr.len(),
                line: computed_line,
            });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn checkpoints_resume_at_decoded_instruction_boundaries() {
        // Each two-byte entry covers three instructions and advances one line.
        let mut table = [0xea, 2].repeat(100);
        table.extend([0x80, 0xff]); // Invalid short-form column at instruction 300.
        let mut points = LineTableCheckpoints::default();
        for offset in [96, 299, 95, 192, 191, 0, 300, 301] {
            assert_eq!(
                points.locate(offset, &table, 10),
                parse_linetable(offset, &table, 10)
            );
        }
        assert_eq!(points.0.len(), 3);
    }

    #[test]
    fn test_scan_varint_single_byte() {
        // GIVEN
        // Values 0-63 fit in a single byte (6 data bits, no continuation)
        let mut ptr: &[u8] = &[0x00];

        // WHEN / THEN
        assert_eq!(scan_varint(&mut ptr), Some(0));
        assert!(ptr.is_empty());

        // GIVEN
        let mut ptr: &[u8] = &[0x01];

        // WHEN / THEN
        assert_eq!(scan_varint(&mut ptr), Some(1));

        // GIVEN
        let mut ptr: &[u8] = &[0x3F]; // 63 = 0b111111

        // WHEN / THEN
        assert_eq!(scan_varint(&mut ptr), Some(63));
    }

    #[test]
    fn test_scan_varint_two_bytes() {
        // GIVEN
        // Value 64: needs two bytes [0x40, 0x01] - first byte has continuation bit
        // 0x40 = 0b01000000 (continuation=1, data=0)
        // 0x01 = 0b00000001 (continuation=0, data=1)
        // Result: 1 << 6 | 0 = 64
        let mut ptr: &[u8] = &[0x40, 0x01];

        // WHEN / THEN
        assert_eq!(scan_varint(&mut ptr), Some(64));
        assert!(ptr.is_empty());

        // GIVEN
        // Value 200: [0x48, 0x03]
        // 0x48 = 0b01001000 (continuation=1, data=8)
        // 0x03 = 0b00000011 (continuation=0, data=3)
        // Result: 3 << 6 | 8 = 192 + 8 = 200
        let mut ptr: &[u8] = &[0x48, 0x03];

        // WHEN / THEN
        assert_eq!(scan_varint(&mut ptr), Some(200));
    }

    #[test]
    fn test_scan_varint_three_bytes() {
        // GIVEN
        // Value 4096: needs three bytes
        // 4096 = 0x1000 = 0b1_000000_000000
        // [0x40, 0x40, 0x01] = continuation, continuation, final
        let mut ptr: &[u8] = &[0x40, 0x40, 0x01];

        // WHEN / THEN
        assert_eq!(scan_varint(&mut ptr), Some(4096));
    }

    #[test]
    fn test_scan_varint_empty_slice() {
        // GIVEN
        let mut ptr: &[u8] = &[];

        // WHEN / THEN
        assert_eq!(scan_varint(&mut ptr), None);
    }

    #[test]
    fn test_scan_varint_truncated() {
        // GIVEN
        // Continuation bit set but no more bytes
        let mut ptr: &[u8] = &[0x40];

        // WHEN / THEN
        assert_eq!(scan_varint(&mut ptr), None);
    }

    #[test]
    fn test_scan_varint_consumes_only_needed_bytes() {
        // GIVEN
        // [value, extra_byte] - should consume only the value byte
        let mut ptr: &[u8] = &[0x05, 0xFF];

        // WHEN / THEN
        assert_eq!(scan_varint(&mut ptr), Some(5));
        assert_eq!(ptr.len(), 1);
        assert_eq!(ptr[0], 0xFF);
    }

    #[test]
    fn test_scan_signed_varint_zero() {
        // GIVEN
        // 0 encodes as 0
        let mut ptr: &[u8] = &[0x00];

        // WHEN / THEN
        assert_eq!(scan_signed_varint(&mut ptr), Some(0));
    }

    #[test]
    fn test_scan_signed_varint_positive() {
        // GIVEN
        // Positive numbers: n encodes as 2*n
        // 1 encodes as 2 -> 0x02
        let mut ptr: &[u8] = &[0x02];

        // WHEN / THEN
        assert_eq!(scan_signed_varint(&mut ptr), Some(1));

        // GIVEN
        // 2 encodes as 4 -> 0x04
        let mut ptr: &[u8] = &[0x04];

        // WHEN / THEN
        assert_eq!(scan_signed_varint(&mut ptr), Some(2));

        // GIVEN
        // 31 encodes as 62 -> 0x3E
        let mut ptr: &[u8] = &[0x3E];

        // WHEN / THEN
        assert_eq!(scan_signed_varint(&mut ptr), Some(31));
    }

    #[test]
    fn test_scan_signed_varint_negative() {
        // The implementation uses a simple sign-magnitude style:
        // odd values are negative, value = -(uval >> 1)
        // So: 1 -> 0, 3 -> -1, 5 -> -2, etc.
        // This differs from standard protobuf zigzag where 1 -> -1

        // GIVEN
        // 0x01 (uval=1): -(1 >> 1) = -0 = 0
        let mut ptr: &[u8] = &[0x01];

        // WHEN / THEN
        assert_eq!(scan_signed_varint(&mut ptr), Some(0));

        // GIVEN
        // 0x03 (uval=3): -(3 >> 1) = -1
        let mut ptr: &[u8] = &[0x03];

        // WHEN / THEN
        assert_eq!(scan_signed_varint(&mut ptr), Some(-1));

        // GIVEN
        // 0x05 (uval=5): -(5 >> 1) = -2
        let mut ptr: &[u8] = &[0x05];

        // WHEN / THEN
        assert_eq!(scan_signed_varint(&mut ptr), Some(-2));

        // GIVEN
        // 0x3F (uval=63): -(63 >> 1) = -31
        let mut ptr: &[u8] = &[0x3F];

        // WHEN / THEN
        assert_eq!(scan_signed_varint(&mut ptr), Some(-31));
    }

    #[test]
    fn test_scan_signed_varint_larger_values() {
        // GIVEN
        // 100 encodes as 200 = 0xC8, which requires two bytes
        // 200 = [0x48, 0x03] in varint encoding
        let mut ptr: &[u8] = &[0x48, 0x03];

        // WHEN / THEN
        assert_eq!(scan_signed_varint(&mut ptr), Some(100));

        // GIVEN
        // For odd values: -(uval >> 1)
        // 199 = [0x47, 0x03] in varint encoding
        // -(199 >> 1) = -99
        let mut ptr: &[u8] = &[0x47, 0x03];

        // WHEN / THEN
        assert_eq!(scan_signed_varint(&mut ptr), Some(-99));
    }

    #[test]
    fn test_read_byte_as_i32_normal() {
        // GIVEN
        let mut ptr: &[u8] = &[0x42, 0xFF];

        // WHEN / THEN
        assert_eq!(read_byte_as_i32(&mut ptr), 0x42);
        assert_eq!(ptr.len(), 1);
    }

    #[test]
    fn test_read_byte_as_i32_empty() {
        // GIVEN
        let mut ptr: &[u8] = &[];

        // WHEN / THEN
        assert_eq!(read_byte_as_i32(&mut ptr), -1);
    }

    #[test]
    fn test_parse_linetable_empty() {
        // WHEN
        let result = parse_linetable(0, &[], 1);

        // THEN
        assert!(result.is_none());
    }

    #[test]
    fn test_parse_linetable_null_terminator() {
        // WHEN
        // Table with only null byte
        let result = parse_linetable(0, &[0x00], 1);

        // THEN
        assert!(result.is_none());
    }

    #[test]
    fn test_parse_linetable_no_location_entry() {
        // GIVEN
        // PY_CODE_LOCATION_INFO_NONE (code 15) = 0b01111xxx
        // Entry: 0x78 = 0b01111000 (code=15, length=1)
        let linetable = [0x78, 0x00]; // NONE entry covering 1 instruction, then terminator

        // WHEN
        let result = parse_linetable(0, &linetable, 10);

        // THEN
        assert_eq!(result, Some(NO_LOCATION));
    }

    #[test]
    fn test_parse_linetable_one_line_form() {
        // GIVEN
        // PY_CODE_LOCATION_INFO_ONE_LINE1 (code 11) = 0b01011xxx
        // Entry: 0x58 = 0b01011000 (code=11, length=1)
        // Followed by column and end_column bytes
        let linetable = [0x58, 0x04, 0x08, 0x00]; // ONE_LINE1 with column=4, end_column=8

        // WHEN
        let result = parse_linetable(0, &linetable, 10);

        // THEN
        // ONE_LINE1 means line delta = 11 - ONE_LINE_CODE_BASE = 11 - 10 = 1
        // So lineno = firstlineno + delta = 10 + 1 = 11
        assert_eq!(result, Some(loc(11, 11, 4, 8)));
    }

    #[test]
    fn test_parse_linetable_one_line0() {
        // GIVEN
        // PY_CODE_LOCATION_INFO_ONE_LINE0 (code 10) = 0b01010xxx
        // Entry: 0x50 = 0b01010000 (code=10, length=1)
        let linetable = [0x50, 0x00, 0x05, 0x00]; // ONE_LINE0 with column=0, end_column=5

        // WHEN
        let result = parse_linetable(0, &linetable, 20);

        // THEN
        // code 10 means delta = 10 - 10 = 0, so lineno = 20
        assert_eq!(result, Some(loc(20, 20, 0, 5)));
    }

    #[test]
    fn test_parse_linetable_address_not_found() {
        // GIVEN
        // Entry covers addresses 0-0 (length=1)
        let linetable = [0x78, 0x00]; // NONE entry for 1 instruction

        // WHEN
        // Query address 5 which is outside the entry's range
        let result = parse_linetable(5, &linetable, 10);

        // THEN
        assert!(result.is_none());
    }

    #[test]
    fn test_parse_linetable_address_at_boundary() {
        // GIVEN
        // Entry covers addresses 0-2 (length=3)
        // 0x7A = 0b01111010 (code=15/NONE, length=3)
        let linetable = [0x7A, 0x00];

        // WHEN
        // Query address 2 (last valid address in range)
        let result = parse_linetable(2, &linetable, 10);

        // THEN
        assert_eq!(result, Some(NO_LOCATION));

        // WHEN
        // Query address 3 (outside range)
        let result = parse_linetable(3, &linetable, 10);

        // THEN
        assert!(result.is_none());
    }

    #[test]
    fn test_parse_linetable_short_form() {
        // GIVEN
        // Short form (codes 0-9): compact encoding
        // First byte: bits 7-3 = code (0-9), bits 2-0 = length-1
        // For code 0: 0b0000_0xxx where xxx = length-1
        // 0x01 = 0b00000001 = code 0, length 2 (so covers addresses 0-1)
        // Second byte: bit 7 must be 0, bits 6-4 = column upper, bits 3-0 = span
        // 0x25 = 0b00100101 = upper=2, span=5
        // column = (code << 3) | (second_byte >> 4) = (0 << 3) | 2 = 2
        // end_column = column + span = 2 + 5 = 7
        let linetable = [0x01, 0x25, 0x00]; // code 0, length 2, valid second byte

        // WHEN
        let result = parse_linetable(0, &linetable, 10);

        // THEN
        // lineno = 10, column = 2, end_column = 7
        assert_eq!(result, Some(loc(10, 10, 2, 7)));
    }

    #[test]
    fn test_parse_linetable_short_form_invalid_second_byte() {
        // GIVEN
        // Short form with invalid second byte (bit 7 set)
        let linetable = [0x00, 0x80, 0x00]; // 0x80 has bit 7 set - invalid

        // WHEN
        let result = parse_linetable(0, &linetable, 10);

        // THEN
        assert!(result.is_none());
    }
}
