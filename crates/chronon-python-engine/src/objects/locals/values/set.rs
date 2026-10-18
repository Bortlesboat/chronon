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
use crate::objects::capture::{CaptureBudget, ChildAddresses, ChildReader};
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

/// Cursor over live entries in physical hash-table order.
///
/// Empty slots and tombstones are skipped. A failed table read remains an error.
pub(super) struct SetCursor {
    /// Buffered physical slots, including unused entries and tombstones.
    table: RemoteArray,
    /// Next physical slot to examine, advanced before attempting its read.
    idx: usize,
    /// Byte offset of the key-object pointer within one table entry.
    key_off: usize,
    /// Byte offset of the cached hash, whose dummy sentinel marks deletion.
    hash_off: usize,
    /// Live count from the header that selected this table.
    used: usize,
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
        let used = nonnegative_size(get_member_isize(&buf, layout.used)?, "set used count")?;
        if used > slots {
            return Err(crate::Error::InvalidData(
                "set used count exceeds table storage".into(),
            ));
        }
        let entry = set_entry_layout();
        Ok(Self {
            table: RemoteArray::new(table, entry.size, slots),
            idx: 0,
            key_off: entry.key,
            hash_off: entry.hash,
            used,
        })
    }
}

impl<P: ProcessMemory> ChildReader<P> for SetCursor {
    fn exact_count(&self) -> Option<usize> {
        Some(self.used)
    }

    fn next(
        &mut self,
        handle: &P,
        budget: &CaptureBudget,
    ) -> crate::Result<Option<ChildAddresses>> {
        while self.idx < self.table.len() {
            if !budget.charge_work(1) {
                return Err(crate::Error::InvalidData(
                    "set scan budget exhausted".into(),
                ));
            }
            let index = self.idx;
            self.idx += 1;
            let Some(entry) = self.table.get(handle, index, budget)? else {
                return Ok(None);
            };
            let key_addr = RemoteAddress::new(get_member_usize(entry, self.key_off)?);
            let hash = get_member_isize(entry, self.hash_off)?;
            if key_addr.is_null() || hash == SET_DUMMY_HASH {
                continue;
            }
            return Ok(Some(ChildAddresses::single(key_addr)));
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects::capture::CaptureLimits;
    use crate::offsets::RemoteStructSize;
    use chronon_test_support::MockProcess;

    fn fixture(used: isize, mask: isize) -> (MockProcess, PyDebugOffsets) {
        let mut offsets = crate::offsets::test_offsets();
        offsets.pyobject.size = RemoteStructSize::try_new(16).unwrap();
        offsets.set_object = None;
        let layout = set_object_layout(&offsets);
        let memory = MockProcess::new(0);
        let mut data = vec![0; set_object_read_size(&offsets, layout)];
        data[layout.used..layout.used + 8].copy_from_slice(&used.to_ne_bytes());
        data[layout.mask..layout.mask + 8].copy_from_slice(&mask.to_ne_bytes());
        data[layout.table..layout.table + 8].copy_from_slice(&0x2000usize.to_ne_bytes());
        memory.set_memory(0x1000, &data);
        (memory, offsets)
    }

    #[test]
    fn unreadable_set_storage_is_not_successful_eof() {
        let (memory, offsets) = fixture(1, 3);
        let mut cursor = SetCursor::new(&memory, &offsets, RemoteAddress::new(0x1000)).unwrap();
        let budget = CaptureBudget::new(CaptureLimits {
            work: 4096,
            storage: 4096,
            occurrences: 8,
        });
        assert_eq!(
            <SetCursor as ChildReader<MockProcess>>::exact_count(&cursor),
            Some(1)
        );
        assert!(cursor.next(&memory, &budget).is_err());
    }

    #[test]
    fn set_count_must_fit_the_observed_table() {
        let (memory, offsets) = fixture(5, 3);
        assert!(SetCursor::new(&memory, &offsets, RemoteAddress::new(0x1000)).is_err());
        let (memory, offsets) = fixture(-1, 3);
        assert!(SetCursor::new(&memory, &offsets, RemoteAddress::new(0x1000)).is_err());
    }
}
