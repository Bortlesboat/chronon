//! Set and frozenset traversal for CPython `PySetObject`.
//!
//! Memory region sketch:
//! `addr + 0x00   [PyObject_HEAD ...]`
//! `addr + used   [active entry count]`
//! `addr + mask   [table mask, slots = mask + 1]`
//! `addr + table  [pointer to SetEntry array]`
//! `table + i*es  [SetEntry { key, hash }]`
//!
//! Open-addressed set tables include tombstones where `hash == -1`. The parser
//! skips null keys and tombstones. When set debug offsets are unavailable, the
//! set-object field offsets fall back to the compatibility layout in `layout.rs`.
//! Slot count comes from `mask + 1`, not from `used`, because open addressing
//! leaves empty and deleted slots interleaved with live entries. That is why
//! traversal scans the full table region and filters entry state per slot.

use crate::buffer::{get_member_isize, get_member_usize};
use crate::objects::graph::{ChildCursor, ContainerStyle, CursorItem};
use crate::objects::locals::layout::{set_entry_layout, set_object_layout};
use crate::offsets::PyDebugOffsets;
use chronon_process::{ProcessMemory, RemoteAddress};

pub(super) fn container_style(type_name: &str) -> ContainerStyle {
    if type_name == "frozenset" {
        ContainerStyle {
            open: "{",
            close: "}",
            empty: "frozenset()".into(),
            prefix: "frozenset(".into(),
            suffix: ")",
            kv_separator: "",
            trailing_comma_singleton: false,
        }
    } else {
        ContainerStyle {
            open: "{",
            close: "}",
            empty: "set()".into(),
            prefix: "".into(),
            suffix: "",
            kv_separator: "",
            trailing_comma_singleton: false,
        }
    }
}

const PTR_BYTES: usize = std::mem::size_of::<usize>();
// Safety floor for set-object header reads when offset-derived minima are tiny.
const MIN_SET_OBJECT_READ_BYTES: usize = 64;
// CPython set tombstone marker in hash table entries.
const SET_DUMMY_HASH: isize = -1;

fn set_object_read_size(offsets: &PyDebugOffsets, table_off: usize) -> usize {
    let min_size = table_off + PTR_BYTES;
    (offsets.set_object.size as usize)
        .max(min_size)
        .max(MIN_SET_OBJECT_READ_BYTES)
}

pub(super) fn read_set_used_hint<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
) -> chronon_process::Result<usize> {
    let layout = set_object_layout(offsets);
    let read_size = set_object_read_size(offsets, layout.table);
    let buf = handle.read_memory(addr, read_size)?;
    Ok(get_member_isize(&buf, layout.used).max(0) as usize)
}

pub(super) struct SetCursor {
    table: RemoteAddress,
    slots: usize,
    idx: usize,
    entry_size: usize,
    key_off: usize,
    hash_off: usize,
}

impl SetCursor {
    pub(super) fn new<P: ProcessMemory>(
        handle: &P,
        offsets: &PyDebugOffsets,
        addr: RemoteAddress,
    ) -> chronon_process::Result<Self> {
        let layout = set_object_layout(offsets);
        let read_size = set_object_read_size(offsets, layout.table);
        let buf = handle.read_memory(addr, read_size)?;

        let mask = get_member_isize(&buf, layout.mask);
        let table = RemoteAddress::new(get_member_usize(&buf, layout.table));
        let slots = if mask < 0 {
            0
        } else {
            (mask as usize).saturating_add(1)
        };
        let entry = set_entry_layout();
        Ok(Self {
            table,
            slots,
            idx: 0,
            entry_size: entry.size,
            key_off: entry.key,
            hash_off: entry.hash,
        })
    }
}

impl<P: ProcessMemory> ChildCursor<P> for SetCursor {
    fn next(&mut self, handle: &P) -> chronon_process::Result<Option<CursorItem>> {
        if self.table.is_null() {
            return Ok(None);
        }

        while self.idx < self.slots {
            let i = self.idx;
            self.idx += 1;
            let entry_addr = self.table + i * self.entry_size;
            let entry_buf = match handle.read_memory(entry_addr, self.entry_size) {
                Ok(buf) => buf,
                Err(_) => return Ok(None),
            };
            let key_addr = RemoteAddress::new(get_member_usize(&entry_buf, self.key_off));
            let hash = get_member_isize(&entry_buf, self.hash_off);
            if key_addr.is_null() || hash == SET_DUMMY_HASH {
                continue;
            }
            return Ok(Some(CursorItem::single(key_addr)));
        }
        Ok(None)
    }
}
