//! PyUnicode decoding helpers.
//!
//! This module decodes CPython unicode objects using runtime debug offsets and
//! version-aware field layouts.

use crate::buffer::{get_member_u32, get_member_usize};
use crate::objects::capture::CaptureBudget;
use crate::offsets::PyDebugOffsets;
use crate::preview::{CapturedPart, MissingData, PythonString};
use crate::{Error, ErrorContext, RemoteObjectErrorCause, RemoteObjectKind, Result};
use chronon_process::{ProcessMemory, RemoteAddress};

#[derive(Debug)]
struct UnicodeState {
    kind: u8,
    compact: bool,
    ascii: bool,
}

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
    /// Derive fields that CPython does not export from the supported layout.
    fn new(offsets: &PyDebugOffsets) -> Self {
        let state_offset = offsets.unicode_object.state.as_usize();
        let length_offset = offsets.unicode_object.length.as_usize();
        let ascii_data_offset = offsets.unicode_object.asciiobject_size.as_usize();
        let compact_data_offset = ascii_data_offset
            + compact_unicode_extra_words(offsets.minor_version()) * std::mem::size_of::<usize>();
        let noncompact_data_ptr_offset = compact_data_offset;

        let ptr_end = noncompact_data_ptr_offset + std::mem::size_of::<usize>();
        let state_end = state_offset + std::mem::size_of::<u32>();
        let header_size = offsets
            .unicode_object
            .size
            .as_usize()
            .max(ptr_end.max(state_end));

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

    fn parse_state(&self, header: &[u8], address: RemoteAddress) -> Result<UnicodeState> {
        // The runtime selects one state-bit layout. Do not reinterpret an
        // unsupported kind with the other layout.
        if self.free_threaded_state {
            let ft_raw = get_member_u32(header, self.state_offset)?;
            let ft = parse_free_threaded_unicode_state(ft_raw);
            if is_supported_kind(ft.kind) {
                return Ok(ft);
            }
            return Err(Error::InvalidRemoteObject {
                object: RemoteObjectKind::Unicode,
                address: address.as_usize(),
                cause: RemoteObjectErrorCause::UnsupportedUnicodeKind {
                    kind: ft.kind,
                    free_threaded: true,
                },
            });
        }

        let legacy_raw = get_member_u32(header, self.state_offset)?;
        Ok(parse_legacy_unicode_state(legacy_raw))
    }

    fn resolve_data_address(
        &self,
        header: &[u8],
        address: RemoteAddress,
        state: &UnicodeState,
    ) -> Result<RemoteAddress> {
        if state.compact {
            if state.ascii {
                return crate::types::checked_remote_add(address, self.ascii_data_offset);
            }
            return crate::types::checked_remote_add(address, self.compact_data_offset);
        }

        let ptr = get_member_usize(header, self.noncompact_data_ptr_offset)?;
        if ptr == 0 {
            return Err(Error::InvalidRemoteObject {
                object: RemoteObjectKind::Unicode,
                address: address.as_usize(),
                cause: RemoteObjectErrorCause::NullUnicodeData,
            });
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
    offsets.free_threaded && offsets.minor_version() >= 14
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
    len.checked_mul(width).ok_or(Error::InvalidRemoteObject {
        object: RemoteObjectKind::Unicode,
        address: address.as_usize(),
        cause: RemoteObjectErrorCause::ByteLengthOverflow { length: len, width },
    })
}

fn decode_ucs1(bytes: Vec<u8>, ascii: bool) -> String {
    if ascii {
        String::from_utf8_lossy(&bytes).to_string()
    } else {
        // Latin-1: every byte 0x00..=0xFF maps to the same-numbered codepoint,
        // so `char::from(b)` is total and needs no fallible decode.

        bytes.into_iter().map(char::from).collect()
    }
}

fn decode_ucs2(raw: Vec<u8>, len: usize) -> String {
    let mut units = Vec::with_capacity(len);
    for chunk in raw.as_chunks::<2>().0 {
        units.push(u16::from_ne_bytes(*chunk));
    }
    String::from_utf16_lossy(&units)
}

fn decode_ucs4(raw: Vec<u8>, len: usize) -> String {
    // `len` is the codepoint count; UTF-8 needs up to 4 bytes per codepoint,
    // so size the buffer for the worst case to skip mid-decode reallocations.

    let mut out = String::with_capacity(len.saturating_mul(4));
    for chunk in raw.as_chunks::<4>().0 {
        let cp = u32::from_ne_bytes(*chunk);
        out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
    }
    out
}

struct UnicodeHeader {
    layout: UnicodeLayout,
    bytes: Vec<u8>,
    total_len: usize,
}

/// Parse the unicode header and return the layout, header bytes, and total
/// codepoint length. Errors on a negative length.
fn read_unicode_header<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    address: RemoteAddress,
) -> Result<UnicodeHeader> {
    let layout = UnicodeLayout::new(offsets);
    let header = handle.read_memory(address, layout.header_size)?;

    let total_len = crate::buffer::get_member_isize(&header, layout.length_offset)?;
    if total_len < 0 {
        return Err(Error::InvalidRemoteObject {
            object: RemoteObjectKind::Unicode,
            address: address.as_usize(),
            cause: RemoteObjectErrorCause::NegativeLength { length: total_len },
        });
    }
    Ok(UnicodeHeader {
        layout,
        bytes: header,
        total_len: total_len as usize,
    })
}

/// Decode the first `read_len` codepoints of the unicode object into a String.
fn decode_unicode_body<P: ProcessMemory>(
    handle: &P,
    header: &UnicodeHeader,
    address: RemoteAddress,
    read_len: usize,
) -> Result<String> {
    let state = header.layout.parse_state(&header.bytes, address)?;
    let data_addr = header
        .layout
        .resolve_data_address(&header.bytes, address, &state)?;

    let decoded = match state.kind {
        1 => {
            let bytes = handle.read_memory(data_addr, read_len).with_context(|| {
                format!(
                    "failed to read {} bytes of unicode data at address 0x{:x}",
                    read_len,
                    data_addr.as_usize()
                )
            })?;
            decode_ucs1(bytes, state.ascii)
        }
        2 => {
            let raw_len = checked_bytes_len(read_len, 2, address)?;
            let raw = handle.read_memory(data_addr, raw_len).with_context(|| {
                format!(
                    "failed to read {} bytes of UTF-16 data at address 0x{:x}",
                    raw_len,
                    data_addr.as_usize()
                )
            })?;
            decode_ucs2(raw, read_len)
        }
        4 => {
            let raw_len = checked_bytes_len(read_len, 4, address)?;
            let raw = handle.read_memory(data_addr, raw_len).with_context(|| {
                format!(
                    "failed to read {} bytes of UTF-32 data at address 0x{:x}",
                    raw_len,
                    data_addr.as_usize()
                )
            })?;
            decode_ucs4(raw, read_len)
        }
        _ => {
            return Err(Error::InvalidRemoteObject {
                object: RemoteObjectKind::Unicode,
                address: address.as_usize(),
                cause: RemoteObjectErrorCause::UnsupportedUnicodeKind {
                    kind: state.kind,
                    free_threaded: false,
                },
            });
        }
    };

    Ok(decoded)
}

/// Read a unicode object's content as plain text, reading at most `cap`
/// codepoints.
///
/// # Errors
/// Returns an error if the string has an invalid length or if reading from
/// remote memory fails.
pub fn read_py_unicode_raw<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    address: RemoteAddress,
    cap: usize,
) -> Result<String> {
    let header = read_unicode_header(handle, offsets, address)?;
    let read_len = header.total_len.min(cap);
    if read_len == 0 {
        return Ok(String::new());
    }
    decode_unicode_body(handle, &header, address, read_len)
}

/// Read a unicode object as a preview: the leading `max_units` codepoints plus
/// how many codepoints were dropped.
///
/// # Errors
/// Returns an error if the string has an invalid length or if reading from
/// remote memory fails.
pub(super) fn read_py_unicode_preview<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    address: RemoteAddress,
    max_units: usize,
    budget: &CaptureBudget,
) -> Result<CapturedPart<PythonString>> {
    let header = read_unicode_header(handle, offsets, address)?;
    let state = header.layout.parse_state(&header.bytes, address)?;
    if !is_supported_kind(state.kind) || (state.ascii && state.kind != 1) {
        return Err(Error::InvalidData(
            "invalid Python string storage kind".into(),
        ));
    }
    let read_len = header.total_len.min(max_units);
    let decoded_bytes = checked_bytes_len(read_len, std::mem::size_of::<u32>(), address)?
        .checked_add(PythonString::allocation_bytes(0))
        .ok_or_else(|| Error::InvalidData("decoded string allocation overflow".into()))?;
    if !budget.reserve_storage(decoded_bytes) {
        return Err(Error::InvalidData(
            "Python string exceeds capture storage".into(),
        ));
    }
    if read_len == 0 {
        return Ok(CapturedPart::partial(
            PythonString::default(),
            MissingData::build(header.total_len, 0),
        ));
    }
    let data = header
        .layout
        .resolve_data_address(&header.bytes, address, &state)?;
    let raw_len = checked_bytes_len(read_len, usize::from(state.kind), address)?;
    let raw = handle.read_memory(data, raw_len)?;
    let mut points = Vec::with_capacity(read_len);
    match state.kind {
        1 => {
            if state.ascii && !raw.is_ascii() {
                return Err(Error::InvalidData(
                    "non-ASCII byte in compact ASCII Python string".into(),
                ));
            }
            points.extend(raw.into_iter().map(u32::from));
        }
        2 => points.extend(
            raw.as_chunks::<2>()
                .0
                .iter()
                .map(|bytes| u32::from(u16::from_ne_bytes(*bytes))),
        ),
        4 => {
            for bytes in raw.as_chunks::<4>().0 {
                let point = u32::from_ne_bytes(*bytes);
                if point > 0x10ffff {
                    return Err(Error::InvalidData(
                        "Python string contains a code point above U+10FFFF".into(),
                    ));
                }
                points.push(point);
            }
        }
        _ => unreachable!("kind validated before read"),
    }
    let value = PythonString::from_validated_codepoints(points);
    Ok(CapturedPart::partial(
        value,
        MissingData::build(header.total_len, read_len),
    ))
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
