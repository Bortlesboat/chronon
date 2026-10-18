//! Traversal for CPython's pointer sequences, `PyListObject` and `PyTupleObject`.
//!
//! Memory region sketch:
//! `addr + 0x00    [PyObject_HEAD ...]`
//! `addr + ob_size [logical length]`
//! `addr + ob_item [list: pointer to PyObject* array | tuple: inline slot 0]`
//! `items + i*p    [element pointer i]`
//!
//! Both types expose their elements as one contiguous `PyObject*` array and
//! differ only in where that array starts. A list's body holds metadata and a
//! pointer to a resizable external buffer, so iteration is a second memory walk
//! after the header read. A tuple stores its slots inline in the object body,
//! starting at the `ob_item` offset.

use super::{nonnegative_size, remote_array::RemoteArray};
use crate::buffer::{get_member_isize, get_member_usize};
use crate::objects::capture::{CaptureBudget, ChildAddresses, ChildReader};
use crate::offsets::{PyDebugOffsets, RemoteStructSize};
use crate::types::checked_remote_offset;
use chronon_process::{ProcessMemory, RemoteAddress, StructOffset};

const PTR_BYTES: usize = std::mem::size_of::<usize>();

/// Read an object header of `size` bytes and its nonnegative `ob_size` field.
fn read_header<P: ProcessMemory>(
    handle: &P,
    addr: RemoteAddress,
    size: RemoteStructSize,
    ob_size: StructOffset,
    field: &'static str,
) -> crate::Result<(Vec<u8>, usize)> {
    let buf = handle.read_memory(addr, size.as_usize())?;
    let len = nonnegative_size(get_member_isize(&buf, ob_size.as_usize())?, field)?;
    Ok((buf, len))
}

/// Read a nonnegative tuple length for capture.
pub(in crate::objects::locals) fn read_tuple_len<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
) -> crate::Result<usize> {
    let layout = offsets.tuple_object;
    read_header(handle, addr, layout.size, layout.ob_size, "tuple size").map(|(_, len)| len)
}

/// Read the first `len` inline item pointers of a tuple in one remote read.
///
/// The caller bounds `len`, normally by [`read_tuple_len`] and a fixed cap.
/// Null items are returned as-is.
pub(in crate::objects::locals) fn read_tuple_items<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
    len: usize,
    budget: &CaptureBudget,
) -> crate::Result<Vec<RemoteAddress>> {
    let byte_count = len
        .checked_mul(PTR_BYTES)
        .ok_or_else(|| crate::Error::InvalidData("tuple pointer array size overflow".into()))?;
    if !budget.reserve_storage(byte_count) {
        return Err(crate::Error::InvalidData(
            "tuple pointer array storage budget exhausted".into(),
        ));
    }
    let items_base = checked_remote_offset(addr, offsets.tuple_object.ob_item)?;
    let items = handle.read_memory(items_base, byte_count)?;
    (0..len)
        .map(|i| Ok(RemoteAddress::new(get_member_usize(&items, i * PTR_BYTES)?)))
        .collect()
}

/// Cursor over a list's or tuple's element pointers in logical order.
///
/// Remote read failures propagate because a sequence's declared array must
/// remain readable for its element order to be trustworthy.
pub(super) struct PtrSequenceCursor {
    /// Buffered pointers from the target's item array.
    items: RemoteArray,
    /// Next logical element index; advances only after a successful decode.
    idx: usize,
}

impl PtrSequenceCursor {
    /// Snapshot the list header and defer bounded reads of its out-of-line
    /// item array to iteration.
    pub(super) fn list<P: ProcessMemory>(
        handle: &P,
        offsets: &PyDebugOffsets,
        addr: RemoteAddress,
    ) -> crate::Result<Self> {
        let layout = offsets.list_object;
        let (buf, len) = read_header(handle, addr, layout.size, layout.ob_size, "list size")?;
        let items_ptr = RemoteAddress::new(get_member_usize(&buf, layout.ob_item.as_usize())?);
        Ok(Self::new(items_ptr, len))
    }

    /// Snapshot the tuple length and defer bounded reads of its inline slots
    /// to iteration.
    pub(super) fn tuple<P: ProcessMemory>(
        handle: &P,
        offsets: &PyDebugOffsets,
        addr: RemoteAddress,
    ) -> crate::Result<Self> {
        let len = read_tuple_len(handle, offsets, addr)?;
        let items_base = checked_remote_offset(addr, offsets.tuple_object.ob_item)?;
        Ok(Self::new(items_base, len))
    }

    fn new(items: RemoteAddress, len: usize) -> Self {
        Self {
            items: RemoteArray::new(items, PTR_BYTES, len),
            idx: 0,
        }
    }

    pub(super) fn len(&self) -> usize {
        self.items.len()
    }
}

impl<P: ProcessMemory> ChildReader<P> for PtrSequenceCursor {
    fn exact_count(&self) -> Option<usize> {
        Some(self.items.len())
    }

    fn next(
        &mut self,
        handle: &P,
        budget: &CaptureBudget,
    ) -> crate::Result<Option<ChildAddresses>> {
        if !budget.charge_work(1) {
            return Err(crate::Error::InvalidData(
                "sequence scan budget exhausted".into(),
            ));
        }
        let Some(item) = self.items.get(handle, self.idx, budget)? else {
            return Ok(None);
        };
        let addr = RemoteAddress::new(get_member_usize(item, 0)?);
        self.idx += 1;
        Ok(Some(ChildAddresses::single(addr)))
    }
}
