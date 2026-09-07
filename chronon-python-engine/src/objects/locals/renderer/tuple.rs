//! Tuple traversal for CPython `PyTupleObject`.
//!
//! Memory region sketch:
//! `addr + 0x00    [PyObject_HEAD ...]`
//! `addr + ob_size [fixed length]`
//! `addr + ob_item [inline PyObject* slot 0]`
//! `addr + ob_item + i*p [inline slot i]`
//!
//! Tuples store element slots inline in the tuple object body, unlike lists
//! which store a pointer to an external array.
//! This inline layout makes tuple iteration a single contiguous region walk
//! once `ob_size` and the `ob_item` start offset are known.

use super::{nonnegative_size, remote_array::RemoteArray};
use crate::buffer::{get_member_isize, get_member_usize};
use crate::objects::graph::{ChildCursor, CursorItem};
use crate::offsets::PyDebugOffsets;
use chronon_process::{ProcessMemory, RemoteAddress};

const PTR_BYTES: usize = std::mem::size_of::<usize>();

/// Read a nonnegative logical length for planner ordering and quota estimates.
pub(super) fn read_tuple_len<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
) -> crate::Result<usize> {
    let obj_size = offsets.tuple_object.size.as_usize();
    let buf = handle.read_memory(addr, obj_size)?;
    nonnegative_size(
        get_member_isize(&buf, offsets.tuple_object.ob_size.as_usize())?,
        "tuple size",
    )
}

/// Cursor over inline element pointers in logical tuple order.
///
/// Remote read failures propagate because tuple entries form one declared,
/// immutable sequence.
pub(super) struct TupleCursor {
    /// Buffered pointers from the target tuple's inline item array.
    items: RemoteArray,
    /// Next logical element index; advances only after a successful decode.
    idx: usize,
}

impl TupleCursor {
    /// Snapshot the tuple length and defer bounded inline reads to iteration.
    pub(super) fn new<P: ProcessMemory>(
        handle: &P,
        offsets: &PyDebugOffsets,
        addr: RemoteAddress,
    ) -> crate::Result<Self> {
        let obj_size = offsets.tuple_object.size.as_usize();
        let buf = handle.read_memory(addr, obj_size)?;
        let len = nonnegative_size(
            get_member_isize(&buf, offsets.tuple_object.ob_size.as_usize())?,
            "tuple size",
        )?;
        let items_base =
            crate::types::checked_remote_add(addr, offsets.tuple_object.ob_item.as_usize())?;
        Ok(Self {
            items: RemoteArray::new(items_base, PTR_BYTES, len),
            idx: 0,
        })
    }
}

impl<P: ProcessMemory> ChildCursor<P> for TupleCursor {
    fn next(&mut self, handle: &P) -> crate::Result<Option<CursorItem>> {
        let Some(item) = self.items.get(handle, self.idx)? else {
            return Ok(None);
        };
        let addr = RemoteAddress::new(get_member_usize(item, 0)?);
        self.idx += 1;
        Ok(Some(CursorItem::single(addr)))
    }
}
