//! Dict traversal for CPython `PyDictObject` and `PyDictKeysObject`.
//!
//! Memory region sketch:
//! `dict + ma_keys      -> PyDictKeysObject*`
//! `dict + ma_values    -> PyObject** or null`
//! `keys + dk_kind      -> entry encoding selector`
//! `keys + dk_log2_index_bytes -> log2(bytes in dk_indices table)`
//! `keys + dk_nentries  -> number of entry slots to scan`
//! `keys + dk_indices   -> hash index area`
//! `entries_base        -> dk_indices + (1 << dk_log2_index_bytes)`
//!
//! CPython has two dictionary storage modes. In combined mode, entries carry
//! both key and value in the entries array. In split mode, entries carry keys
//! only and `ma_values` points to the parallel values array. This is why the
//! parser first resolves `ma_keys` and `ma_values`, then decides where to fetch
//! values for each slot.
//!
//! The `dk_kind` field controls entry shape. General keys use a wider entry
//! layout that includes hash, key, and value. Unicode and split-key modes use a
//! compact entry layout where value is either in-entry (combined unicode case)
//! or in `ma_values` (split case). Null keys are unused slots, and null values
//! in either mode are treated as deleted entries and skipped.
//!
//! Offset availability also varies by runtime build. When dict object offsets
//! for `ma_keys` and `ma_values` are present in debug offsets, those are used.
//! When they are absent, parsing falls back to the compatible dict-object field
//! layout declared in this module so the same traversal still works.

use crate::buffer::{get_member_i8, get_member_isize, get_member_usize};
use crate::objects::graph::{ChildCursor, ContainerStyle, CursorItem};
use crate::objects::locals::layout::{
    dict_entry_layout, dict_keys_layout, dict_values_values_offset, DictKeysLayout,
};
use crate::offsets::PyDebugOffsets;
use chronon_process::{ProcessMemory, RemoteAddress};

pub(super) fn container_style() -> ContainerStyle {
    ContainerStyle {
        open: "{",
        close: "}",
        empty: "{}".into(),
        prefix: "".into(),
        suffix: "",
        kv_separator: ": ",
        trailing_comma_singleton: false,
    }
}

const U8_FIELD_WIDTH: usize = std::mem::size_of::<u8>();
const ISIZE_FIELD_WIDTH: usize = std::mem::size_of::<isize>();
const PTR_BYTES: usize = std::mem::size_of::<usize>();

#[repr(C)]
struct DictObjectFallback {
    ob_refcnt: usize,
    ob_type: usize,
    ma_used: isize,
    ma_version_tag: u64,
    ma_keys: usize,
    ma_values: usize,
}

struct DictKeysHeader {
    dk_kind: u8,
    nentries: usize,
    indices_bytes: usize,
}

pub(super) fn dict_keys_and_values_addrs<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
) -> chronon_process::Result<(RemoteAddress, RemoteAddress)> {
    let ma_keys_off = if offsets.dict_object.ma_keys != 0 {
        offsets.dict_object.ma_keys as usize
    } else {
        // Fallback when dict object offsets are unavailable in debug offsets.
        std::mem::offset_of!(DictObjectFallback, ma_keys)
    };
    let ma_values_off = if offsets.dict_object.ma_values != 0 {
        offsets.dict_object.ma_values as usize
    } else {
        // Fallback when dict object offsets are unavailable in debug offsets.
        std::mem::offset_of!(DictObjectFallback, ma_values)
    };
    let min_size = ma_values_off + PTR_BYTES;
    let dict_size = (offsets.dict_object.size as usize).max(min_size);
    let dict_buf = handle.read_memory(addr, dict_size)?;
    let keys_addr = RemoteAddress::new(get_member_usize(&dict_buf, ma_keys_off));
    let values_addr = RemoteAddress::new(get_member_usize(&dict_buf, ma_values_off));
    Ok((keys_addr, values_addr))
}

pub(super) fn read_dict_nentries_hint<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
) -> chronon_process::Result<usize> {
    let (keys_addr, _) = dict_keys_and_values_addrs(handle, offsets, addr)?;
    read_dict_keys_nentries_hint(handle, offsets, keys_addr)
}

pub(super) fn read_dict_keys_nentries_hint<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    keys_addr: RemoteAddress,
) -> chronon_process::Result<usize> {
    if keys_addr.is_null() {
        return Ok(0);
    }
    Ok(read_dict_keys_header(handle, offsets, keys_addr)?.nentries)
}

pub(super) struct DictCursor {
    keys_addr: RemoteAddress,
    values_addr: RemoteAddress,
    entries_base: RemoteAddress,
    values_offset: usize,
    entry_size: usize,
    entry_key_off: usize,
    entry_value_off: usize,
    nentries: usize,
    idx: usize,
    incomplete: bool,
}

impl DictCursor {
    pub(super) fn new<P: ProcessMemory>(
        handle: &P,
        offsets: &PyDebugOffsets,
        addr: RemoteAddress,
    ) -> chronon_process::Result<Self> {
        let (keys_addr, values_addr) = dict_keys_and_values_addrs(handle, offsets, addr)?;
        Self::from_keys_and_values(handle, offsets, keys_addr, values_addr)
    }

    pub(super) fn from_keys_and_values<P: ProcessMemory>(
        handle: &P,
        offsets: &PyDebugOffsets,
        keys_addr: RemoteAddress,
        values_addr: RemoteAddress,
    ) -> chronon_process::Result<Self> {
        let keys_layout = dict_keys_layout(offsets);
        let header = read_dict_keys_header(handle, offsets, keys_addr)?;
        let entries_base = keys_addr + keys_layout.dk_indices + header.indices_bytes;
        let entry_layout = dict_entry_layout(header.dk_kind);
        let values_offset = dict_values_values_offset(offsets);

        Ok(Self {
            keys_addr,
            values_addr,
            entries_base,
            values_offset,
            entry_size: entry_layout.size,
            entry_key_off: entry_layout.key,
            entry_value_off: entry_layout.value,
            nentries: header.nentries,
            idx: 0,
            incomplete: false,
        })
    }

    pub(super) fn with_scan_limit(mut self, max_scanned_entries: usize) -> Self {
        self.incomplete = self.nentries > max_scanned_entries;
        self.nentries = self.nentries.min(max_scanned_entries);
        self
    }

    pub(super) const fn is_incomplete(&self) -> bool {
        self.incomplete
    }
}

fn read_dict_keys_header<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    keys_addr: RemoteAddress,
) -> chronon_process::Result<DictKeysHeader> {
    let keys_layout = dict_keys_layout(offsets);
    let keys_buf = handle.read_memory(keys_addr, dict_keys_header_read_len(keys_layout))?;

    let log2_index_bytes = get_member_i8(&keys_buf, keys_layout.dk_log2_index_bytes) as u8;
    let indices_bytes = if log2_index_bytes >= usize::BITS as u8 {
        0usize
    } else {
        1usize << log2_index_bytes
    };

    Ok(DictKeysHeader {
        dk_kind: get_member_i8(&keys_buf, keys_layout.dk_kind) as u8,
        nentries: get_member_isize(&keys_buf, keys_layout.dk_nentries).max(0) as usize,
        indices_bytes,
    })
}

fn dict_keys_header_read_len(layout: DictKeysLayout) -> usize {
    (layout.dk_log2_index_bytes + U8_FIELD_WIDTH)
        .max(layout.dk_kind + U8_FIELD_WIDTH)
        .max(layout.dk_nentries + ISIZE_FIELD_WIDTH)
}

impl<P: ProcessMemory> ChildCursor<P> for DictCursor {
    fn next(&mut self, handle: &P) -> chronon_process::Result<Option<CursorItem>> {
        if self.keys_addr.is_null() {
            return Ok(None);
        }

        while self.idx < self.nentries {
            let i = self.idx;
            self.idx += 1;
            let entry_addr = self.entries_base + i * self.entry_size;
            let entry_buf = match handle.read_memory(entry_addr, self.entry_size) {
                Ok(buf) => buf,
                Err(_) => return Ok(None),
            };

            let key_addr = RemoteAddress::new(get_member_usize(&entry_buf, self.entry_key_off));
            if key_addr.is_null() {
                continue;
            }

            let value_addr = if !self.values_addr.is_null() {
                let slot = self.values_addr + self.values_offset + i * PTR_BYTES;
                let value_addr = handle.read_ptr(slot)?;
                // Split dicts store values out-of-line; null value means a deleted entry.
                if value_addr.is_null() {
                    continue;
                }
                value_addr
            } else {
                // Combined dicts (general keys) may keep a non-null dummy key with null value
                // for deleted entries. Skip those tombstones.
                let value_addr =
                    RemoteAddress::new(get_member_usize(&entry_buf, self.entry_value_off));
                if value_addr.is_null() {
                    continue;
                }
                value_addr
            };

            return Ok(Some(CursorItem::pair(key_addr, value_addr)));
        }
        Ok(None)
    }

    fn is_incomplete(&self) -> bool {
        self.is_incomplete()
    }
}
