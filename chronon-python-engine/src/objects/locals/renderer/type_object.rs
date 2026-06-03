use super::tuple::read_tuple_len;
use crate::buffer::{get_member_isize, get_member_u64, get_member_usize};
use crate::objects::locals::layout::type_object_layout;
use crate::offsets::PyDebugOffsets;
use chronon_process::{ProcessMemory, RemoteAddress};

// Maximum base classes to read from `tp_mro` before treating the type walk as
// bounded. Real MROs are small; this prevents corrupt targets from driving an
// unbounded remote read.
const MAX_MRO_ENTRIES: usize = 64;
const PTR_BYTES: usize = std::mem::size_of::<usize>();
const ISIZE_BYTES: usize = std::mem::size_of::<isize>();
const U64_BYTES: usize = std::mem::size_of::<u64>();

#[derive(Debug, Clone, Copy)]
pub(super) struct TypeInfo {
    pub addr: RemoteAddress,
    pub flags: u64,
    pub basicsize: isize,
    pub dictoffset: isize,
}

impl TypeInfo {
    pub(super) fn read<P: ProcessMemory>(
        handle: &P,
        offsets: &PyDebugOffsets,
        obj_addr: RemoteAddress,
    ) -> chronon_process::Result<Option<Self>> {
        let Some(type_addr) = read_object_type_addr(handle, offsets, obj_addr)? else {
            return Ok(None);
        };
        Self::read_type(handle, offsets, type_addr).map(Some)
    }

    pub(super) fn read_type<P: ProcessMemory>(
        handle: &P,
        offsets: &PyDebugOffsets,
        type_addr: RemoteAddress,
    ) -> chronon_process::Result<Self> {
        let layout = type_object_layout(offsets);
        let flags_size = if layout.tp_flags_from_debug_offsets {
            U64_BYTES
        } else {
            PTR_BYTES
        };
        let typ_size = (layout.tp_basicsize + ISIZE_BYTES)
            .max(layout.tp_flags + flags_size)
            .max(layout.tp_dictoffset + ISIZE_BYTES);
        let typ = handle.read_memory(type_addr, typ_size)?;
        let flags = if layout.tp_flags_from_debug_offsets {
            get_member_u64(&typ, layout.tp_flags)
        } else {
            get_member_usize(&typ, layout.tp_flags) as u64
        };

        Ok(Self {
            addr: type_addr,
            flags,
            basicsize: get_member_isize(&typ, layout.tp_basicsize),
            dictoffset: get_member_isize(&typ, layout.tp_dictoffset),
        })
    }

    pub(super) fn inline_values_addr(self, obj_addr: RemoteAddress) -> Option<RemoteAddress> {
        let basicsize = usize::try_from(self.basicsize).ok()?;
        if basicsize == 0 || basicsize % PTR_BYTES != 0 {
            return None;
        }
        Some(obj_addr + basicsize)
    }
}

pub(super) fn read_object_type_addr<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    obj_addr: RemoteAddress,
) -> chronon_process::Result<Option<RemoteAddress>> {
    let type_addr = handle.read_ptr(obj_addr + offsets.pyobject.ob_type as usize)?;
    Ok((!type_addr.is_null()).then_some(type_addr))
}

pub(super) fn read_type_name<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    type_addr: RemoteAddress,
    max_len: usize,
) -> chronon_process::Result<String> {
    let layout = type_object_layout(offsets);
    let name_addr = read_type_ptr_field(handle, type_addr, layout.tp_name)?;
    read_c_string(handle, name_addr, max_len)
}

pub(super) fn read_type_dict<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    type_addr: RemoteAddress,
) -> chronon_process::Result<RemoteAddress> {
    let layout = type_object_layout(offsets);
    read_type_ptr_field(handle, type_addr, layout.tp_dict)
}

pub(super) fn type_has_descr_set<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    type_addr: RemoteAddress,
) -> chronon_process::Result<bool> {
    let layout = type_object_layout(offsets);
    read_type_ptr_field(handle, type_addr, layout.tp_descr_set).map(|addr| !addr.is_null())
}

pub(super) fn read_type_mro<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    type_addr: RemoteAddress,
) -> chronon_process::Result<Vec<RemoteAddress>> {
    let layout = type_object_layout(offsets);
    let mro_addr = read_type_ptr_field(handle, type_addr, layout.tp_mro)?;
    if mro_addr.is_null() {
        return Ok(vec![type_addr]);
    }

    let len = read_tuple_len(handle, offsets, mro_addr)
        .unwrap_or(0)
        .min(MAX_MRO_ENTRIES);
    if len == 0 {
        return Ok(vec![type_addr]);
    }

    let items_base = mro_addr + offsets.tuple_object.ob_item as usize;
    let items = handle.read_memory(items_base, len * PTR_BYTES)?;
    let mut out = Vec::with_capacity(len);
    for i in 0..len {
        let item = RemoteAddress::new(get_member_usize(&items, i * PTR_BYTES));
        if !item.is_null() {
            out.push(item);
        }
    }
    if out.is_empty() {
        out.push(type_addr);
    }
    Ok(out)
}

fn read_c_string<P: ProcessMemory>(
    handle: &P,
    addr: RemoteAddress,
    max_len: usize,
) -> chronon_process::Result<String> {
    if addr.is_null() {
        return Ok(String::new());
    }
    let buf = handle.read_memory(addr, max_len)?;
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    Ok(String::from_utf8_lossy(&buf[..end]).to_string())
}

fn read_type_ptr_field<P: ProcessMemory>(
    handle: &P,
    type_addr: RemoteAddress,
    field_offset: usize,
) -> chronon_process::Result<RemoteAddress> {
    handle.read_ptr(type_addr + field_offset)
}
