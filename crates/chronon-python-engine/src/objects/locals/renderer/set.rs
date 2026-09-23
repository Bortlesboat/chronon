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

use super::{nonnegative_size, remote_array::RemoteArray};
use crate::buffer::{get_member_isize, get_member_usize};
use crate::objects::graph::{ChildCursor, CursorItem};
use crate::objects::locals::layout::{set_entry_layout, set_object_layout, SetObjectLayout};
use crate::offsets::PyDebugOffsets;
use chronon_process::{ProcessMemory, RemoteAddress};

const PTR_BYTES: usize = std::mem::size_of::<usize>();
const ISIZE_BYTES: usize = std::mem::size_of::<isize>();
// CPython set tombstone marker in hash table entries.
const SET_DUMMY_HASH: isize = -1;

fn set_object_read_size(offsets: &PyDebugOffsets, layout: SetObjectLayout) -> usize {
    offsets
        .set_object
        .map_or(0, |offsets| offsets.size.as_usize())
        .max(layout.used + ISIZE_BYTES)
        .max(layout.mask + ISIZE_BYTES)
        .max(layout.table + PTR_BYTES)
}

/// Read the active-entry count used only as an untrusted planner hint.
pub(super) fn read_set_used_hint<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
) -> crate::Result<usize> {
    let layout = set_object_layout(offsets);
    let read_size = set_object_read_size(offsets, layout);
    let buf = handle.read_memory(addr, read_size)?;
    nonnegative_size(get_member_isize(&buf, layout.used)?, "set used count")
}

/// Cursor over live entries in physical hash-table order.
///
/// Empty slots and tombstones are skipped. Failure to read the table ends the
/// best-effort cursor, preserving the existing policy of returning a partial
/// preview when an entry cannot be read.
pub(super) struct SetCursor {
    /// Buffered physical slots, including unused entries and tombstones.
    table: RemoteArray,
    /// Next physical slot to examine, advanced before attempting its read.
    idx: usize,
    /// Byte offset of the key-object pointer within one table entry.
    key_off: usize,
    /// Byte offset of the cached hash, whose dummy sentinel marks deletion.
    hash_off: usize,
}

impl SetCursor {
    /// Snapshot the set header and defer bounded table reads to iteration.
    pub(super) fn new<P: ProcessMemory>(
        handle: &P,
        offsets: &PyDebugOffsets,
        addr: RemoteAddress,
    ) -> crate::Result<Self> {
        let layout = set_object_layout(offsets);
        let read_size = set_object_read_size(offsets, layout);
        let buf = handle.read_memory(addr, read_size)?;

        let mask = get_member_isize(&buf, layout.mask)?;
        let table = RemoteAddress::new(get_member_usize(&buf, layout.table)?);
        let slots = nonnegative_size(mask, "set table mask")?
            .checked_add(1)
            .ok_or_else(|| crate::Error::InvalidData("set slot count overflow".to_string()))?;
        let entry = set_entry_layout();
        Ok(Self {
            table: RemoteArray::ending_on_error(table, entry.size, slots),
            idx: 0,
            key_off: entry.key,
            hash_off: entry.hash,
        })
    }
}

impl<P: ProcessMemory> ChildCursor<P> for SetCursor {
    fn next(&mut self, handle: &P) -> crate::Result<Option<CursorItem>> {
        while self.idx < self.table.len() {
            let index = self.idx;
            self.idx += 1;
            let Some(entry) = self.table.get(handle, index)? else {
                return Ok(None);
            };
            let key_addr = RemoteAddress::new(get_member_usize(entry, self.key_off)?);
            let hash = get_member_isize(entry, self.hash_off)?;
            if key_addr.is_null() || hash == SET_DUMMY_HASH {
                continue;
            }
            return Ok(Some(CursorItem::single(key_addr)));
        }
        Ok(None)
    }
}
