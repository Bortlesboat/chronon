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

use crate::buffer::get_member_isize;
use crate::objects::graph::{ChildCursor, ContainerStyle, CursorItem};
use crate::offsets::PyDebugOffsets;
use chronon_process::{ProcessMemory, RemoteAddress};

const PTR_BYTES: usize = std::mem::size_of::<usize>();

pub(super) fn container_style() -> ContainerStyle {
    ContainerStyle {
        open: "(",
        close: ")",
        empty: "()".into(),
        prefix: "".into(),
        suffix: "",
        kv_separator: "",
        trailing_comma_singleton: true,
    }
}

pub(super) fn read_tuple_len<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
) -> chronon_process::Result<usize> {
    let obj_size = offsets.tuple_object.size as usize;
    let buf = handle.read_memory(addr, obj_size)?;
    Ok(get_member_isize(&buf, offsets.tuple_object.ob_size as usize).max(0) as usize)
}

pub(super) struct TupleCursor {
    items_base: RemoteAddress,
    len: usize,
    idx: usize,
}

impl TupleCursor {
    pub(super) fn new<P: ProcessMemory>(
        handle: &P,
        offsets: &PyDebugOffsets,
        addr: RemoteAddress,
    ) -> chronon_process::Result<Self> {
        let obj_size = offsets.tuple_object.size as usize;
        let buf = handle.read_memory(addr, obj_size)?;
        let len = get_member_isize(&buf, offsets.tuple_object.ob_size as usize).max(0) as usize;
        Ok(Self {
            items_base: addr + offsets.tuple_object.ob_item as usize,
            len,
            idx: 0,
        })
    }
}

impl<P: ProcessMemory> ChildCursor<P> for TupleCursor {
    fn next(&mut self, handle: &P) -> chronon_process::Result<Option<CursorItem>> {
        if self.idx >= self.len {
            return Ok(None);
        }
        let addr = handle.read_ptr(self.items_base + self.idx * PTR_BYTES)?;
        self.idx += 1;
        Ok(Some(CursorItem::single(addr)))
    }
}
