use crate::buffer::{get_member_u64, get_member_usize};
use crate::objects::locals::layout::type_object_layout;
use crate::offsets::PyDebugOffsets;
use chronon_process::{ProcessMemory, RemoteAddress};

const PTR_BYTES: usize = std::mem::size_of::<usize>();
const U64_BYTES: usize = std::mem::size_of::<u64>();

#[derive(Debug, Clone, Copy)]
pub(super) struct TypeInfo {
    pub flags: u64,
}

impl TypeInfo {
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
        let typ = handle.read_memory(type_addr, layout.tp_flags + flags_size)?;
        let flags = if layout.tp_flags_from_debug_offsets {
            get_member_u64(&typ, layout.tp_flags)
        } else {
            get_member_usize(&typ, layout.tp_flags) as u64
        };

        Ok(Self { flags })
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
