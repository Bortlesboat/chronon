//! Local-variable extraction and rendering for Python interpreter frames.

mod layout;
mod renderer;

use crate::objects::remote::{RemoteCodeObject, RemoteInterpreterFrame};
use crate::offsets::{PyDebugOffsets, PY_TAG_BITS};
use crate::preview::Bounded;
use crate::{CodeObjectAddr, FrameAddr, Result};
use chronon_process::{ProcessMemory, RemoteAddress};

use renderer::{render_mapping_bindings, RenderPolicy, Renderer};
pub use renderer::{LocalBinding, LocalRenderMode};
use std::collections::HashMap;

const MAX_LOCALS: usize = 1024;
const CO_FAST_LOCAL: u8 = 0x20;

#[derive(Debug, Default, Clone, PartialEq)]
#[non_exhaustive]
/// Local bindings read from one interpreter frame.
///
/// Bindings can come from fast locals or a namespace mapping. `truncated`
/// reports a configured cap. An unreadable value does not set it.
pub struct FrameBindings {
    is_globals_namespace: bool,
    truncated: bool,
    /// Bindings in locals-plus or mapping iteration order.
    pub bindings: Vec<LocalBinding>,
}

impl FrameBindings {
    #[must_use]
    pub const fn is_globals_namespace(&self) -> bool {
        self.is_globals_namespace
    }

    /// Whether some bindings were dropped (the mapping was larger than the
    /// per-frame cap). The CLI renders an "omitted" marker for these.
    #[must_use]
    pub const fn truncated(&self) -> bool {
        self.truncated
    }

    /// Fast-local bindings plus whether the per-frame budget cut the list short.
    fn locals_with_truncation(bindings: Vec<LocalBinding>, truncated: bool) -> Self {
        Self {
            is_globals_namespace: false,
            truncated,
            bindings,
        }
    }

    /// Bindings tagged with the namespace of the mapping they came from and
    /// whether the mapping had more entries than were rendered.
    fn from_namespace(is_globals: bool, truncated: bool, bindings: Vec<LocalBinding>) -> Self {
        Self {
            is_globals_namespace: is_globals,
            truncated,
            bindings,
        }
    }
}

#[derive(Default)]
/// Reusable locals reader for one unwind batch.
///
/// The code cache is keyed by remote address and mode. Do not keep it across a
/// code-generation change because CPython can reuse code-object addresses.
pub struct LocalsReader {
    code_cache: HashMap<(CodeObjectAddr, LocalRenderMode), LocalsLayout>,
}

struct LocalsLayout {
    argcount: usize,
    names: Vec<Bounded<String>>,
    has_fast_locals: bool,
}

impl LocalsReader {
    /// Read local variables and their source namespace from an already-read frame.
    pub fn read_frame<P: ProcessMemory>(
        &mut self,
        handle: &P,
        debug_offsets: &PyDebugOffsets,
        frame: &RemoteInterpreterFrame,
        frame_addr: FrameAddr,
        code_addr: CodeObjectAddr,
        render_mode: LocalRenderMode,
    ) -> Result<FrameBindings> {
        let policy = RenderPolicy::for_mode(render_mode);
        let layout = self.locals_layout(handle, debug_offsets, code_addr, &policy)?;

        if !layout.has_fast_locals {
            return read_frame_mapping_bindings(handle, debug_offsets, frame, &policy);
        }

        let slots = read_localsplus_slots(handle, debug_offsets, frame_addr, layout.names.len())?;
        let mut out = Vec::with_capacity(layout.names.len());

        let mut renderer = Renderer::new(handle, debug_offsets, policy);
        let mut truncated = false;
        for (idx, (name, addr)) in layout.names.iter().zip(&slots).enumerate() {
            if addr.is_null() {
                continue;
            }
            // Stop once the frame's total node budget is spent; remaining locals
            // are omitted and the frame is flagged so the CLI shows a marker.
            if renderer.frame_budget_exhausted() {
                truncated = true;
                break;
            }
            let (kind, value) = renderer.render(*addr);
            out.push(LocalBinding {
                name: name.clone(),
                value,
                kind,
                is_argument: idx < layout.argcount,
            });
        }

        Ok(FrameBindings::locals_with_truncation(out, truncated))
    }

    fn locals_layout<P: ProcessMemory>(
        &mut self,
        handle: &P,
        debug_offsets: &PyDebugOffsets,
        code_addr: CodeObjectAddr,
        render_policy: &RenderPolicy,
    ) -> Result<&LocalsLayout> {
        use std::collections::hash_map::Entry;
        match self
            .code_cache
            .entry((code_addr, render_policy.render_mode))
        {
            Entry::Occupied(entry) => Ok(entry.into_mut()),
            Entry::Vacant(entry) => Ok(entry.insert(read_locals_layout(
                handle,
                debug_offsets,
                code_addr,
                render_policy,
            )?)),
        }
    }
}

fn read_locals_layout<P: ProcessMemory>(
    handle: &P,
    debug_offsets: &PyDebugOffsets,
    code_addr: CodeObjectAddr,
    render_policy: &RenderPolicy,
) -> Result<LocalsLayout> {
    let code = RemoteCodeObject::read(handle, code_addr, debug_offsets)?;
    let names = read_localsplus_names(
        handle,
        debug_offsets,
        code.localsplusnames()?,
        render_policy,
    )?;
    // `co_localsplusnames` can be empty for module and class-body code. The
    // kind bytes tell us whether this code object has real fast-local slots or
    // whether locals must be read from the frame's locals mapping instead.
    let localspluskinds = code.localspluskinds()?;
    let has_fast_locals = !localspluskinds.is_null()
        && !names.is_empty()
        && crate::objects::reading::read_py_bytes_raw(
            handle,
            debug_offsets,
            localspluskinds,
            names.len().min(MAX_LOCALS),
        )?
        .iter()
        .any(|kind| kind & CO_FAST_LOCAL != 0);
    let argcount = usize::try_from(code.argcount()?)
        .map_err(|_| crate::Error::InvalidData("negative code argument count".to_string()))?;
    Ok(LocalsLayout {
        argcount,
        names,
        has_fast_locals,
    })
}

/// Read locals for a frame that has no fast-local slots (module and
/// class-body frames) by walking the mapping it stores them in.
///
/// Resolve the frame's locals mapping, render its entries, then tag the
/// result with the mapping's namespace. Frames without a usable mapping
/// yield empty locals.
fn read_frame_mapping_bindings<P: ProcessMemory>(
    handle: &P,
    debug_offsets: &PyDebugOffsets,
    frame: &RemoteInterpreterFrame,
    render_policy: &RenderPolicy,
) -> Result<FrameBindings> {
    let Some(mapping) = frame.locals_mapping(debug_offsets)? else {
        return Ok(FrameBindings::locals_with_truncation(Vec::new(), false));
    };

    let (bindings, truncated) =
        render_mapping_bindings(handle, debug_offsets, mapping.addr, render_policy)?;
    Ok(FrameBindings::from_namespace(
        mapping.is_globals,
        truncated,
        bindings,
    ))
}

fn read_localsplus_slots<P: ProcessMemory>(
    handle: &P,
    debug_offsets: &PyDebugOffsets,
    frame_addr: FrameAddr,
    slot_count: usize,
) -> Result<Vec<RemoteAddress>> {
    // Bound corrupt slot counts and remove `_PyStackRef` tag bits from every
    // address before object rendering.
    let count = slot_count.min(MAX_LOCALS);
    if count == 0 {
        return Ok(Vec::new());
    }
    let ptr_size = std::mem::size_of::<usize>();
    let base = crate::types::checked_remote_add(
        frame_addr.as_remote(),
        debug_offsets.interpreter_frame.localsplus.as_usize(),
    )?;
    let bytes_len = count.saturating_mul(ptr_size);
    let buf = handle.read_memory(base, bytes_len)?;
    let mut out = Vec::with_capacity(count);

    for i in 0..count {
        let ptr_raw = crate::buffer::get_member_usize(&buf, i * ptr_size)?;
        let ptr = RemoteAddress::new(ptr_raw);
        out.push(ptr.clear_low_bits(PY_TAG_BITS));
    }

    Ok(out)
}

fn read_localsplus_names<P: ProcessMemory>(
    handle: &P,
    debug_offsets: &PyDebugOffsets,
    names_tuple_addr: RemoteAddress,
    render_policy: &RenderPolicy,
) -> Result<Vec<Bounded<String>>> {
    if names_tuple_addr.is_null() {
        return Ok(Vec::new());
    }

    let tuple_size = debug_offsets.tuple_object.size.as_usize();
    let tuple_buf = handle.read_memory(names_tuple_addr, tuple_size)?;
    let size =
        crate::buffer::get_member_isize(&tuple_buf, debug_offsets.tuple_object.ob_size.as_usize())?;
    let count = usize::try_from(size)
        .map_err(|_| crate::Error::InvalidData("negative locals name tuple size".to_string()))?
        .min(MAX_LOCALS);
    let ptr_size = std::mem::size_of::<usize>();
    let items_addr = crate::types::checked_remote_add(
        names_tuple_addr,
        debug_offsets.tuple_object.ob_item.as_usize(),
    )?;

    let items_buf = handle.read_memory(items_addr, count.saturating_mul(ptr_size))?;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let item_ptr =
            RemoteAddress::new(crate::buffer::get_member_usize(&items_buf, i * ptr_size)?);
        // Keep the remaining locals when one remote name is null or unreadable.
        // The index-based name still identifies its value slot.
        let name = if item_ptr.is_null() {
            Bounded::complete(format!("local_{i}"))
        } else {
            crate::objects::unicode::read_py_unicode_preview(
                handle,
                debug_offsets,
                item_ptr,
                render_policy.max_name_chars,
            )
            .unwrap_or_else(|_| Bounded::complete(format!("local_{i}")))
        };
        out.push(name);
    }

    Ok(out)
}
