//! List traversal for CPython `PyListObject`.
//!
//! Memory region sketch:
//! `addr + 0x00    [PyObject_HEAD ...]`
//! `addr + ob_size [logical length]`
//! `addr + ob_item [pointer to PyObject* array]`
//! `ob_item + i*p  [element pointer i]`
//!
//! Lists use out-of-line storage for elements, so the parser reads list header
//! fields first and then dereferences the element pointer array.
//! This differs from tuples because the list body does not contain element
//! slots. The object holds metadata and a pointer to a resizable external
//! buffer, so iteration is a second memory walk after the initial object read.

use super::{nonnegative_size, remote_array::RemoteArray};
use crate::buffer::{get_member_isize, get_member_usize};
use crate::objects::graph::{ChildCursor, CursorItem};
use crate::offsets::PyDebugOffsets;
use chronon_process::{ProcessMemory, RemoteAddress};

const PTR_BYTES: usize = std::mem::size_of::<usize>();

/// Read a nonnegative logical length for planner ordering and quota estimates.
pub(super) fn read_list_len<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
) -> crate::Result<usize> {
    let size_off = offsets.list_object.ob_size.as_usize();
    let obj_size = offsets.list_object.size.as_usize();
    let buf = handle.read_memory(addr, obj_size)?;
    nonnegative_size(get_member_isize(&buf, size_off)?, "list size")
}

/// Cursor over an out-of-line pointer array in logical list order.
///
/// Remote read failures propagate because a list's declared array must remain
/// readable for its element order to be trustworthy.
pub(super) struct ListCursor {
    /// Buffered pointers from the target list's out-of-line item array.
    items: RemoteArray,
    /// Next logical element index; advances only after a successful decode.
    idx: usize,
}

impl ListCursor {
    /// Snapshot the list header and defer bounded element reads to iteration.
    pub(super) fn new<P: ProcessMemory>(
        handle: &P,
        offsets: &PyDebugOffsets,
        addr: RemoteAddress,
    ) -> crate::Result<Self> {
        let obj_size = offsets.list_object.size.as_usize();
        let buf = handle.read_memory(addr, obj_size)?;
        let len = nonnegative_size(
            get_member_isize(&buf, offsets.list_object.ob_size.as_usize())?,
            "list size",
        )?;
        let items_ptr = RemoteAddress::new(get_member_usize(
            &buf,
            offsets.list_object.ob_item.as_usize(),
        )?);
        Ok(Self {
            items: RemoteArray::new(items_ptr, PTR_BYTES, len),
            idx: 0,
        })
    }

    pub(super) fn len(&self) -> usize {
        self.items.len()
    }
}

impl<P: ProcessMemory> ChildCursor<P> for ListCursor {
    fn next(&mut self, handle: &P) -> crate::Result<Option<CursorItem>> {
        let Some(item) = self.items.get(handle, self.idx)? else {
            return Ok(None);
        };
        let addr = RemoteAddress::new(get_member_usize(item, 0)?);
        self.idx += 1;
        Ok(Some(CursorItem::single(addr)))
    }
}
