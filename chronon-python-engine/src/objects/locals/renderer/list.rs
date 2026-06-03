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

use crate::buffer::{get_member_isize, get_member_usize};
use crate::objects::graph::{ChildCursor, ContainerStyle, CursorItem};
use crate::offsets::PyDebugOffsets;
use chronon_process::{ProcessMemory, RemoteAddress};

const PTR_BYTES: usize = std::mem::size_of::<usize>();

pub(super) fn container_style() -> ContainerStyle {
    ContainerStyle {
        open: "[",
        close: "]",
        empty: "[]".into(),
        prefix: "".into(),
        suffix: "",
        kv_separator: "",
        trailing_comma_singleton: false,
    }
}

pub(super) fn read_list_len<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
) -> chronon_process::Result<usize> {
    let size_off = offsets.list_object.ob_size as usize;
    let obj_size = offsets.list_object.size as usize;
    let buf = handle.read_memory(addr, obj_size)?;
    Ok(get_member_isize(&buf, size_off).max(0) as usize)
}

pub(super) struct ListCursor {
    items_ptr: RemoteAddress,
    len: usize,
    idx: usize,
}

impl ListCursor {
    pub(super) fn new<P: ProcessMemory>(
        handle: &P,
        offsets: &PyDebugOffsets,
        addr: RemoteAddress,
    ) -> chronon_process::Result<Self> {
        let obj_size = offsets.list_object.size as usize;
        let buf = handle.read_memory(addr, obj_size)?;
        let len = get_member_isize(&buf, offsets.list_object.ob_size as usize).max(0) as usize;
        let items_ptr =
            RemoteAddress::new(get_member_usize(&buf, offsets.list_object.ob_item as usize));
        Ok(Self {
            items_ptr,
            len,
            idx: 0,
        })
    }

    pub(super) fn len(&self) -> usize {
        self.len
    }
}

impl<P: ProcessMemory> ChildCursor<P> for ListCursor {
    fn next(&mut self, handle: &P) -> chronon_process::Result<Option<CursorItem>> {
        if self.items_ptr.is_null() || self.idx >= self.len {
            return Ok(None);
        }
        let addr = handle.read_ptr(self.items_ptr + self.idx * PTR_BYTES)?;
        self.idx += 1;
        Ok(Some(CursorItem::single(addr)))
    }
}
