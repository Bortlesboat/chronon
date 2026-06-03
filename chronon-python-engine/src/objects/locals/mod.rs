//! Local-variable extraction and rendering for Python interpreter frames.

mod layout;
mod renderer;
mod utils;

use crate::objects::remote::RemoteCodeObject;
use crate::offsets::{PyDebugOffsets, PY_TAG_BITS};
use crate::{CodeObjectAddr, FrameAddr};
use chronon_process::{ProcessMemory, RemoteAddress, Result};

#[doc(hidden)]
pub use renderer::DEFAULT_MAX_OBJECT_ATTRS;
pub use renderer::{LocalBinding, LocalRenderMode};
use renderer::{RenderLimits, Renderer};

const MAX_LOCALS: usize = 1024;
const MAX_LOCAL_NAME_LEN: usize = 96;

/// Read local variables for a frame using `localsplus` and `localsplusnames`.
///
/// Returns locals in slot order, skipping null slots.
pub fn read_frame_locals<P: ProcessMemory>(
    handle: &P,
    debug_offsets: &PyDebugOffsets,
    frame_addr: FrameAddr,
    code_addr: CodeObjectAddr,
) -> Result<Vec<LocalBinding>> {
    read_frame_locals_with_mode(
        handle,
        debug_offsets,
        frame_addr,
        code_addr,
        LocalRenderMode::default(),
    )
}

/// Read local variables for a frame with explicit local-value rendering mode.
pub fn read_frame_locals_with_mode<P: ProcessMemory>(
    handle: &P,
    debug_offsets: &PyDebugOffsets,
    frame_addr: FrameAddr,
    code_addr: CodeObjectAddr,
    render_mode: LocalRenderMode,
) -> Result<Vec<LocalBinding>> {
    let code = RemoteCodeObject::read(handle, code_addr, debug_offsets)?;
    let argcount = code.argcount().max(0) as usize;
    let names = read_localsplus_names(handle, debug_offsets, code.localsplusnames(), MAX_LOCALS)?;

    if names.is_empty() {
        return Ok(Vec::new());
    }

    let slots = read_localsplus_slots(handle, debug_offsets, frame_addr, names.len())?;
    let mut out = Vec::with_capacity(names.len());

    let limits = RenderLimits::default();

    let mut renderer = Renderer::new(handle, debug_offsets, limits, render_mode);
    for (idx, (name, addr)) in names.into_iter().zip(slots).enumerate() {
        if addr.is_null() {
            continue;
        }
        renderer.reset_quota_state();
        let (kind, value) = renderer.render(addr);
        out.push(LocalBinding {
            name,
            value,
            kind,
            is_argument: idx < argcount,
        });
    }

    Ok(out)
}

fn read_localsplus_slots<P: ProcessMemory>(
    handle: &P,
    debug_offsets: &PyDebugOffsets,
    frame_addr: FrameAddr,
    slot_count: usize,
) -> Result<Vec<RemoteAddress>> {
    if debug_offsets.interpreter_frame.localsplus == 0 {
        return Ok(Vec::new());
    }

    let count = slot_count.min(MAX_LOCALS);
    if count == 0 {
        return Ok(Vec::new());
    }
    let ptr_size = std::mem::size_of::<usize>();
    let base = frame_addr.as_remote() + debug_offsets.interpreter_frame.localsplus as usize;
    let bytes_len = count.saturating_mul(ptr_size);
    let buf = handle.read_memory(base, bytes_len)?;
    let mut out = Vec::with_capacity(count);

    for i in 0..count {
        let ptr_raw = crate::buffer::get_member_usize(&buf, i * ptr_size);
        let ptr = RemoteAddress::new(ptr_raw);
        out.push(ptr.clear_low_bits(PY_TAG_BITS));
    }

    Ok(out)
}

fn read_localsplus_names<P: ProcessMemory>(
    handle: &P,
    debug_offsets: &PyDebugOffsets,
    names_tuple_addr: RemoteAddress,
    max_names: usize,
) -> Result<Vec<String>> {
    if names_tuple_addr.is_null() || debug_offsets.tuple_object.ob_size == 0 {
        return Ok(Vec::new());
    }

    let tuple_size = debug_offsets.tuple_object.size as usize;
    let tuple_buf = handle.read_memory(names_tuple_addr, tuple_size)?;
    let size =
        crate::buffer::get_member_usize(&tuple_buf, debug_offsets.tuple_object.ob_size as usize);
    let count = size.min(max_names);
    let ptr_size = std::mem::size_of::<usize>();
    let items_addr = names_tuple_addr + debug_offsets.tuple_object.ob_item as usize;

    let items_buf = handle.read_memory(items_addr, count.saturating_mul(ptr_size))?;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let item_ptr =
            RemoteAddress::new(crate::buffer::get_member_usize(&items_buf, i * ptr_size));
        let name = if item_ptr.is_null() {
            format!("local_{i}")
        } else {
            crate::objects::reading::read_py_str(
                handle,
                debug_offsets,
                item_ptr,
                MAX_LOCAL_NAME_LEN as isize,
            )
            .unwrap_or_else(|_| format!("local_{i}"))
        };
        out.push(name);
    }

    Ok(out)
}
