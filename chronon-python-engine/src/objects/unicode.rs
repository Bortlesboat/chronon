//! PyUnicode decoding helpers.
//!
//! This module decodes CPython unicode objects using runtime debug offsets and
//! version-aware field layouts.

use crate::buffer::{get_member_u32, get_member_usize};
use crate::objects::bounded::DecodeBudget;
use crate::offsets::PyDebugOffsets;
use chronon_process::{Error, ErrorContext, ProcessMemory, RemoteAddress, Result};

#[derive(Debug, Clone, Copy)]
struct UnicodeState {
    kind: u8,
    compact: bool,
    ascii: bool,
}

#[derive(Debug, Clone, Copy)]
struct UnicodeLayout {
    state_offset: usize,
    length_offset: usize,
    ascii_data_offset: usize,
    compact_data_offset: usize,
    noncompact_data_ptr_offset: usize,
    header_size: usize,
    free_threaded_state: bool,
}

impl UnicodeLayout {
    fn new(offsets: &PyDebugOffsets) -> Self {
        let state_offset = offsets.unicode_object.state as usize;
        let length_offset = offsets.unicode_object.length as usize;
        let ascii_data_offset = offsets.unicode_object.asciiobject_size as usize;
        let compact_data_offset = ascii_data_offset
            + compact_unicode_extra_words(offsets.minor_version()) * std::mem::size_of::<usize>();
        let noncompact_data_ptr_offset = compact_data_offset;

        let ptr_end = noncompact_data_ptr_offset + std::mem::size_of::<usize>();
        let state_end = state_offset + std::mem::size_of::<u32>();
        let header_size = (offsets.unicode_object.size as usize).max(ptr_end.max(state_end));

        Self {
            state_offset,
            length_offset,
            ascii_data_offset,
            compact_data_offset,
            noncompact_data_ptr_offset,
            header_size,
            free_threaded_state: uses_free_threaded_unicode_state(offsets),
        }
    }

    fn parse_state(self, header: &[u8], address: RemoteAddress) -> Result<UnicodeState> {
        if self.free_threaded_state {
            let ft_raw = get_member_u32(header, self.state_offset);
            let ft = parse_free_threaded_unicode_state(ft_raw);
            if is_supported_kind(ft.kind) {
                return Ok(ft);
            }
            return Err(Error::RuntimeError(format!(
                "Unsupported free-threaded PyUnicode kind ({}) at 0x{:x}",
                ft.kind,
                address.as_usize()
            )));
        }

        let legacy_raw = get_member_u32(header, self.state_offset);
        Ok(parse_legacy_unicode_state(legacy_raw))
    }

    fn resolve_data_address(
        self,
        header: &[u8],
        address: RemoteAddress,
        state: UnicodeState,
    ) -> Result<RemoteAddress> {
        if state.compact {
            if state.ascii {
                return Ok(address + self.ascii_data_offset);
            }
            return Ok(address + self.compact_data_offset);
        }

        let ptr = get_member_usize(header, self.noncompact_data_ptr_offset);
        if ptr == 0 {
            return Err(Error::RuntimeError(format!(
                "PyUnicode data pointer is null at 0x{:x}",
                address.as_usize()
            )));
        }
        Ok(RemoteAddress::new(ptr))
    }
}

fn compact_unicode_extra_words(minor: u32) -> usize {
    // Python 3.12+ removed `wstr` and `wstr_length` from compact unicode objects.
    if minor >= 12 {
        2
    } else {
        3
    }
}

fn uses_free_threaded_unicode_state(offsets: &PyDebugOffsets) -> bool {
    offsets.free_threaded != 0 && offsets.minor_version() >= 14
}

fn parse_legacy_unicode_state(raw: u32) -> UnicodeState {
    UnicodeState {
        kind: ((raw >> 2) & 0b111) as u8,
        compact: ((raw >> 5) & 1) != 0,
        ascii: ((raw >> 6) & 1) != 0,
    }
}

fn parse_free_threaded_unicode_state(raw: u32) -> UnicodeState {
    // Python 3.14+ free-threaded:
    //   byte 0: interned (u8)
    //   byte 1: bitfield (kind/compact/ascii/...)
    UnicodeState {
        kind: ((raw >> 8) & 0b111) as u8,
        compact: ((raw >> 11) & 1) != 0,
        ascii: ((raw >> 12) & 1) != 0,
    }
}

fn is_supported_kind(kind: u8) -> bool {
    matches!(kind, 1 | 2 | 4)
}

fn checked_bytes_len(len: usize, width: usize, address: RemoteAddress) -> Result<usize> {
    len.checked_mul(width).ok_or_else(|| {
        Error::RuntimeError(format!(
            "unicode byte length overflow ({len} x {width}) at 0x{:x}",
            address.as_usize()
        ))
    })
}

fn decode_ucs1(bytes: Vec<u8>, ascii: bool) -> String {
    if ascii {
        String::from_utf8_lossy(&bytes).to_string()
    } else {
        // Latin-1: every byte 0x00..=0xFF maps to the same-numbered codepoint,
        // so `char::from(b)` is total — no fallible decode needed.
        bytes.into_iter().map(char::from).collect()
    }
}

fn decode_ucs2(raw: Vec<u8>, len: usize) -> String {
    let mut units = Vec::with_capacity(len);
    for chunk in raw.chunks_exact(2) {
        units.push(u16::from_ne_bytes([chunk[0], chunk[1]]));
    }
    String::from_utf16_lossy(&units)
}

fn decode_ucs4(raw: Vec<u8>, len: usize) -> String {
    // `len` is the codepoint count; UTF-8 needs up to 4 bytes per codepoint,
    // so size the buffer for the worst case to skip mid-decode reallocations.
    let mut out = String::with_capacity(len.saturating_mul(4));
    for chunk in raw.chunks_exact(4) {
        let cp = u32::from_ne_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
    }
    out
}

pub fn read_py_unicode<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    address: RemoteAddress,
    max_len: isize,
) -> Result<String> {
    let layout = UnicodeLayout::new(offsets);
    let header = handle.read_memory(address, layout.header_size)?;

    let total_len = crate::buffer::get_member_isize(&header, layout.length_offset);
    if total_len < 0 {
        return Err(Error::RuntimeError(format!(
            "Invalid string length ({total_len}) at 0x{:x}",
            address.as_usize()
        )));
    }
    if total_len == 0 {
        return Ok(String::new());
    }

    let budget = DecodeBudget::from_total_len(total_len as usize, max_len);
    if budget.is_empty_output() {
        return Ok(String::new());
    }
    if budget.needs_ellipsis_only() {
        return Ok(budget.finish_string(String::new()));
    }

    let state = layout.parse_state(&header, address)?;
    let data_addr = layout.resolve_data_address(&header, address, state)?;

    let decoded = match state.kind {
        1 => {
            let bytes = handle
                .read_memory(data_addr, budget.read_len)
                .with_context(|| {
                    format!(
                        "failed to read {} bytes of unicode data at address 0x{:x}",
                        budget.read_len,
                        data_addr.as_usize()
                    )
                })?;
            decode_ucs1(bytes, state.ascii)
        }
        2 => {
            let raw_len = checked_bytes_len(budget.read_len, 2, address)?;
            let raw = handle.read_memory(data_addr, raw_len).with_context(|| {
                format!(
                    "failed to read {} bytes of UTF-16 data at address 0x{:x}",
                    raw_len,
                    data_addr.as_usize()
                )
            })?;
            decode_ucs2(raw, budget.read_len)
        }
        4 => {
            let raw_len = checked_bytes_len(budget.read_len, 4, address)?;
            let raw = handle.read_memory(data_addr, raw_len).with_context(|| {
                format!(
                    "failed to read {} bytes of UTF-32 data at address 0x{:x}",
                    raw_len,
                    data_addr.as_usize()
                )
            })?;
            decode_ucs4(raw, budget.read_len)
        }
        _ => {
            return Err(Error::RuntimeError(format!(
                "Unsupported PyUnicode kind ({}) at 0x{:x}",
                state.kind,
                address.as_usize()
            )));
        }
    };

    Ok(budget.finish_string(decoded))
}

#[cfg(test)]
mod tests {
    use super::{UnicodeLayout, UnicodeState};
    use chronon_process::RemoteAddress;

    #[test]
    fn test_parse_state_free_threaded_does_not_fallback_to_legacy_bits() {
        let layout = UnicodeLayout {
            state_offset: 0,
            length_offset: 0,
            ascii_data_offset: 0,
            compact_data_offset: 0,
            noncompact_data_ptr_offset: 0,
            header_size: 4,
            free_threaded_state: true,
        };
        // legacy kind=1 (bits 2..4), but free-threaded kind=0 (bits 8..10).
        let raw = 1u32 << 2;
        let header = raw.to_ne_bytes();
        let result = layout.parse_state(&header, RemoteAddress::new(0x1234));
        assert!(
            result.is_err(),
            "unexpected parse_state success: {result:?}"
        );
    }

    #[test]
    fn test_parse_state_legacy_mode() {
        let layout = UnicodeLayout {
            state_offset: 0,
            length_offset: 0,
            ascii_data_offset: 0,
            compact_data_offset: 0,
            noncompact_data_ptr_offset: 0,
            header_size: 4,
            free_threaded_state: false,
        };
        // legacy: kind=1, compact=1, ascii=1.
        let raw = (1u32 << 2) | (1u32 << 5) | (1u32 << 6);
        let header = raw.to_ne_bytes();
        let state = layout
            .parse_state(&header, RemoteAddress::new(0x1234))
            .expect("legacy parse should succeed");
        let UnicodeState {
            kind,
            compact,
            ascii,
        } = state;
        assert_eq!(kind, 1);
        assert!(compact);
        assert!(ascii);
    }
}
