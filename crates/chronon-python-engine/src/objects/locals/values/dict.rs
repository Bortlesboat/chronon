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
use super::{nonnegative_size, remote_array::RemoteArray};
use crate::buffer::{get_member_i8, get_member_isize, get_member_usize};
use crate::objects::capture::{CaptureBudget, ChildAddresses, ChildReader};
use crate::objects::locals::layout::{
    dict_entry_layout, dict_keys_layout, dict_values_values_offset, DictEntryLayout, DictKeysLayout,
};
use crate::offsets::PyDebugOffsets;
use crate::preview::{MissingData, StopReason};
use chronon_process::{ProcessMemory, RemoteAddress};

const U8_FIELD_WIDTH: usize = std::mem::size_of::<u8>();
const ISIZE_FIELD_WIDTH: usize = std::mem::size_of::<isize>();
const PTR_BYTES: usize = std::mem::size_of::<usize>();

/// Entry layout and scan bounds decoded from the target's keys header.
struct DictKeysHeader {
    /// CPython selector for general, Unicode, or split-key entries.
    dk_kind: u8,
    /// Physical entry slots, including deleted entries.
    nentries: usize,
    /// Byte length of the hash index area preceding the entry records.
    indices_bytes: usize,
}

fn dict_keys_and_values_addrs<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
) -> crate::Result<(RemoteAddress, RemoteAddress, usize)> {
    let ma_keys_off = offsets.dict_object.ma_keys.as_usize();
    let ma_values_off = offsets.dict_object.ma_values.as_usize();
    let min_size = ma_values_off + PTR_BYTES;
    let dict_size = offsets.dict_object.size.as_usize().max(min_size);
    let dict_buf = handle.read_memory(addr, dict_size)?;
    let keys_addr = RemoteAddress::new(get_member_usize(&dict_buf, ma_keys_off)?);
    let values_addr = RemoteAddress::new(get_member_usize(&dict_buf, ma_values_off)?);
    let used = nonnegative_size(
        get_member_isize(&dict_buf, offsets.pyobject.size.as_usize())?,
        "dict used count",
    )?;
    Ok((keys_addr, values_addr, used))
}

/// Cursor over live dictionary entries in physical entry-array order.
///
/// A configured scan limit marks the cursor incomplete. Unreadable storage
/// returns an error in both combined and split dictionaries.
pub(super) struct DictCursor {
    /// Target keys-object address; null makes iteration empty.
    keys_addr: RemoteAddress,
    /// Paired entry and optional split-value readers.
    storage: DictStorage,
    /// Physical slots allowed by the header and configured scan cap.
    nentries: usize,
    /// Next physical slot to examine, including unused and deleted slots.
    idx: usize,
    /// Whether a configured scan cap omitted physical slots.
    incomplete: bool,
    /// Live count observed with the same header that selected storage.
    used: Option<usize>,
}

/// Reads keys and values from combined or split dictionary storage.
///
/// The two arrays share a window length so a slot always pairs data from the
/// same range, even when one of the wide reads falls back to a single item.
struct DictStorage {
    /// Entry records containing keys and, for combined dictionaries, values.
    entries: RemoteArray,
    /// Parallel value pointers for split storage; `None` selects in-entry values.
    values: Option<RemoteArray>,
    /// Byte offset of the key pointer within an entry record.
    key_offset: usize,
    /// Byte offset of a combined value pointer; unused for split storage.
    value_offset: usize,
}

/// The decoded state of one dictionary entry.
enum DictSlot {
    /// An unused entry or an entry whose value has been deleted.
    Empty,
    /// A live key-value pair.
    Live {
        /// Non-null key-object address in the target process.
        key: RemoteAddress,
        /// Non-null value-object address, from the entry or parallel array.
        value: RemoteAddress,
    },
}

impl DictStorage {
    /// Creates storage readers for the dictionary's entry representation.
    ///
    /// `values_addr` is null for a combined dictionary and points at the
    /// parallel values array for a split dictionary.
    fn new(
        entries_base: RemoteAddress,
        values_addr: RemoteAddress,
        values_offset: usize,
        entry_layout: DictEntryLayout,
        len: usize,
    ) -> Self {
        let values = (!values_addr.is_null())
            .then(|| RemoteArray::new_at_offset(values_addr, values_offset, PTR_BYTES, len));
        Self {
            entries: RemoteArray::new(entries_base, entry_layout.size, len),
            values,
            key_offset: entry_layout.key,
            value_offset: entry_layout.value,
        }
    }

    /// Restricts both backing arrays to the same scan length.
    fn limit_len(&mut self, len: usize) {
        self.entries.limit_len(len);
        if let Some(values) = &mut self.values {
            values.limit_len(len);
        }
    }

    /// Reads and decodes one slot, refilling both arrays as one window.
    ///
    /// Returns `None` when the entry storage cannot provide the requested slot.
    fn read<P: ProcessMemory>(
        &mut self,
        handle: &P,
        index: usize,
        budget: &CaptureBudget,
    ) -> crate::Result<Option<DictSlot>> {
        let values_need_reload = self
            .values
            .as_ref()
            .is_some_and(|values| !values.contains(index));
        if !self.entries.contains(index) || values_need_reload {
            if !self.entries.ensure(handle, index, budget)? {
                return Ok(None);
            }
            if let Some(values) = &mut self.values {
                let entry_count = self.entries.loaded_len();
                if !values.reload(handle, index, entry_count, budget)? {
                    return Ok(None);
                }
                self.entries.truncate_loaded(values.loaded_len());
            }
        }

        let entry = self
            .entries
            .item(index)
            .ok_or_else(|| crate::Error::InvalidData("missing buffered dict entry".to_string()))?;
        let key = RemoteAddress::new(get_member_usize(entry, self.key_offset)?);
        if key.is_null() {
            return Ok(Some(DictSlot::Empty));
        }

        let value = if let Some(values) = &self.values {
            let item = values.item(index).ok_or_else(|| {
                crate::Error::InvalidData("missing buffered split-dict value".to_string())
            })?;
            RemoteAddress::new(get_member_usize(item, 0)?)
        } else {
            RemoteAddress::new(get_member_usize(entry, self.value_offset)?)
        };
        if value.is_null() {
            return Ok(Some(DictSlot::Empty));
        }
        Ok(Some(DictSlot::Live { key, value }))
    }
}

impl DictCursor {
    pub(super) fn new<P: ProcessMemory>(
        handle: &P,
        offsets: &PyDebugOffsets,
        addr: RemoteAddress,
    ) -> crate::Result<Self> {
        let (keys_addr, values_addr, used) = dict_keys_and_values_addrs(handle, offsets, addr)?;
        let mut cursor = Self::from_keys_and_values(handle, offsets, keys_addr, values_addr)?;
        if used > cursor.nentries {
            return Err(crate::Error::InvalidData(
                "dict used count exceeds entry storage".into(),
            ));
        }
        cursor.used = Some(used);
        Ok(cursor)
    }

    /// Open combined or split storage from an existing keys and values pair.
    ///
    /// A null `values_addr` selects combined storage. A null `keys_addr`
    /// is rejected if its header cannot be read.
    pub(super) fn from_keys_and_values<P: ProcessMemory>(
        handle: &P,
        offsets: &PyDebugOffsets,
        keys_addr: RemoteAddress,
        values_addr: RemoteAddress,
    ) -> crate::Result<Self> {
        let keys_layout = dict_keys_layout(offsets);
        let header = read_dict_keys_header(handle, offsets, keys_addr)?;
        let entries_base = crate::types::checked_remote_add(
            crate::types::checked_remote_add(keys_addr, keys_layout.dk_indices)?,
            header.indices_bytes,
        )?;
        let entry_layout = dict_entry_layout(header.dk_kind);
        let values_offset = dict_values_values_offset(offsets);

        Ok(Self {
            keys_addr,
            storage: DictStorage::new(
                entries_base,
                values_addr,
                values_offset,
                entry_layout,
                header.nentries,
            ),
            nentries: header.nentries,
            idx: 0,
            incomplete: false,
            used: None,
        })
    }

    /// Cap physical entry slots scanned and remember when the cap omitted slots.
    pub(super) fn with_scan_limit(mut self, max_scanned_entries: usize) -> Self {
        self.incomplete = self.nentries > max_scanned_entries;
        self.nentries = self.nentries.min(max_scanned_entries);
        self.storage.limit_len(self.nentries);
        self
    }

    pub(super) const fn coverage(&self) -> MissingData {
        if self.incomplete {
            MissingData::Unverified(StopReason::ScanLimit)
        } else {
            MissingData::None
        }
    }

    pub(super) const fn scanned(&self) -> usize {
        self.idx
    }
}

fn read_dict_keys_header<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    keys_addr: RemoteAddress,
) -> crate::Result<DictKeysHeader> {
    let keys_layout = dict_keys_layout(offsets);
    let keys_buf = handle.read_memory(keys_addr, dict_keys_header_read_len(keys_layout))?;

    let log2_index_bytes = u8::try_from(get_member_i8(&keys_buf, keys_layout.dk_log2_index_bytes)?)
        .map_err(|_| crate::Error::InvalidData("negative dict index size exponent".to_string()))?;
    let indices_bytes = 1usize
        .checked_shl(u32::from(log2_index_bytes))
        .ok_or_else(|| {
            crate::Error::InvalidData("dict index size exponent exceeds address width".into())
        })?;
    let dk_kind = u8::try_from(get_member_i8(&keys_buf, keys_layout.dk_kind)?)
        .map_err(|_| crate::Error::InvalidData("negative dict key kind".into()))?;
    if dk_kind > 2 {
        return Err(crate::Error::InvalidData("unknown dict key kind".into()));
    }

    Ok(DictKeysHeader {
        dk_kind,
        nentries: nonnegative_size(
            get_member_isize(&keys_buf, keys_layout.dk_nentries)?,
            "dict entry count",
        )?,
        indices_bytes,
    })
}

fn dict_keys_header_read_len(layout: DictKeysLayout) -> usize {
    (layout.dk_log2_index_bytes + U8_FIELD_WIDTH)
        .max(layout.dk_kind + U8_FIELD_WIDTH)
        .max(layout.dk_nentries + ISIZE_FIELD_WIDTH)
}

impl<P: ProcessMemory> ChildReader<P> for DictCursor {
    fn exact_count(&self) -> Option<usize> {
        self.used
    }

    fn next(
        &mut self,
        handle: &P,
        budget: &CaptureBudget,
    ) -> crate::Result<Option<ChildAddresses>> {
        if self.keys_addr.is_null() {
            return Ok(None);
        }

        while self.idx < self.nentries {
            if !budget.charge_work(1) {
                return Err(crate::Error::InvalidData(
                    "dictionary scan budget exhausted".into(),
                ));
            }
            let index = self.idx;
            self.idx += 1;
            match self.storage.read(handle, index, budget)? {
                Some(DictSlot::Empty) => continue,
                Some(DictSlot::Live { key, value }) => {
                    return Ok(Some(ChildAddresses::pair(key, value)));
                }
                None => return Ok(None),
            }
        }
        Ok(None)
    }

    fn completion(&self) -> MissingData {
        self.coverage()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects::capture::CaptureLimits;
    use crate::offsets::RemoteStructSize;
    use chronon_process::StructOffset;
    use chronon_test_support::MockProcess;

    fn fixture(kind: u8, index_exponent: u8) -> (MockProcess, PyDebugOffsets) {
        let memory = MockProcess::new(0);
        let mut offsets = crate::offsets::test_offsets();
        offsets.pyobject.size = RemoteStructSize::try_new(16).unwrap();
        offsets.dict_object.ma_keys = StructOffset::new(32);
        offsets.dict_object.ma_values = StructOffset::new(40);
        let mut dict = vec![0; 48];
        dict[16..24].copy_from_slice(&2isize.to_ne_bytes());
        dict[32..40].copy_from_slice(&0x2000usize.to_ne_bytes());
        memory.set_memory(0x1000, &dict);
        let layout = dict_keys_layout(&offsets);
        let mut keys = vec![0; dict_keys_header_read_len(layout)];
        keys[layout.dk_kind] = kind;
        keys[layout.dk_log2_index_bytes] = index_exponent;
        keys[layout.dk_nentries..layout.dk_nentries + ISIZE_FIELD_WIDTH]
            .copy_from_slice(&7isize.to_ne_bytes());
        memory.set_memory(0x2000, &keys);
        (memory, offsets)
    }

    #[test]
    fn deleted_slots_do_not_inflate_the_live_count() {
        let (memory, offsets) = fixture(1, 3);
        let cursor = DictCursor::new(&memory, &offsets, RemoteAddress::new(0x1000)).unwrap();
        assert_eq!(
            <DictCursor as ChildReader<MockProcess>>::exact_count(&cursor),
            Some(2)
        );
        assert_eq!(cursor.nentries, 7);
    }

    #[test]
    fn invalid_keys_headers_do_not_choose_another_layout() {
        for (kind, exponent) in [(3, 0), (1, usize::BITS as u8)] {
            let (memory, offsets) = fixture(kind, exponent);
            assert!(DictCursor::new(&memory, &offsets, RemoteAddress::new(0x1000)).is_err());
        }
    }

    #[test]
    fn unreadable_combined_storage_is_an_error() {
        let (memory, offsets) = fixture(1, 3);
        let mut cursor = DictCursor::new(&memory, &offsets, RemoteAddress::new(0x1000)).unwrap();
        let budget = CaptureBudget::new(CaptureLimits {
            work: 4096,
            storage: 4096,
            occurrences: 32,
        });
        assert!(cursor.next(&memory, &budget).is_err());
    }
    #[test]
    fn cursor_count_comes_from_its_storage_header_observation() {
        let (memory, offsets) = fixture(1, 3);
        let cursor = DictCursor::new(&memory, &offsets, RemoteAddress::new(0x1000)).unwrap();
        memory
            .write(RemoteAddress::new(0x1010), &8isize.to_ne_bytes())
            .unwrap();
        assert_eq!(
            <DictCursor as ChildReader<MockProcess>>::exact_count(&cursor),
            Some(2)
        );
        assert!(DictCursor::new(&memory, &offsets, RemoteAddress::new(0x1000)).is_err());
        let split = DictCursor::from_keys_and_values(
            &memory,
            &offsets,
            RemoteAddress::new(0x2000),
            RemoteAddress::new(0),
        )
        .unwrap();
        assert_eq!(
            <DictCursor as ChildReader<MockProcess>>::exact_count(&split),
            None
        );
    }
}
