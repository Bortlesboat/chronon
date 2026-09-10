use super::{dict::DictCursor, tuple::read_tuple_len};
use crate::buffer::{get_member_isize, get_member_u64, get_member_usize};
use crate::objects::graph::{ChildCursor, CursorItem};
use crate::objects::locals::layout::type_object_layout;
use crate::objects::unicode::read_py_unicode_raw;
use crate::offsets::PyDebugOffsets;
use chronon_process::{ProcessMemory, RemoteAddress};

// Maximum base classes to read from `tp_mro` before treating the type walk as
// bounded. Real MROs are small; this prevents corrupt targets from driving an
// unbounded remote read. Intentionally mode-independent: a corruption guard,
// not a user-facing render limit, so verbose does not lift it.

const MAX_MRO_ENTRIES: usize = 64;
// Maximum entries to scan in a type dict when looking for `__module__`. The
// scan is only a best-effort classifier for special renderers such as pathlib,
// so it is a fixed functional bound, not a mode-varying render limit.
const MAX_TYPE_DICT_SCAN: usize = 256;
// Read past the prefix so the matcher can accept `pathlib._local` without
// accepting `pathlib2`. The bound also limits reads from a corrupt string.
const MODULE_PREFIX_READ_AHEAD: usize = 16;
// Word sizes used when reading CPython object fields from the target process.
const PTR_BYTES: usize = std::mem::size_of::<usize>();
const ISIZE_BYTES: usize = std::mem::size_of::<isize>();
const U64_BYTES: usize = std::mem::size_of::<u64>();

#[derive(Clone, Copy)]
pub(super) struct TypeInfo {
    pub(super) addr: RemoteAddress,
    pub(super) flags: u64,
    basicsize: isize,
    pub(super) dictoffset: isize,
}

impl TypeInfo {
    pub(super) fn read<P: ProcessMemory>(
        handle: &P,
        offsets: &PyDebugOffsets,
        obj_addr: RemoteAddress,
    ) -> crate::Result<Option<Self>> {
        let Some(type_addr) = read_object_type_addr(handle, offsets, obj_addr)? else {
            return Ok(None);
        };
        Self::read_type(handle, offsets, type_addr).map(Some)
    }

    pub(super) fn read_type<P: ProcessMemory>(
        handle: &P,
        offsets: &PyDebugOffsets,
        type_addr: RemoteAddress,
    ) -> crate::Result<Self> {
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
            get_member_u64(&typ, layout.tp_flags)?
        } else {
            get_member_usize(&typ, layout.tp_flags)? as u64
        };

        Ok(Self {
            addr: type_addr,
            flags,
            basicsize: get_member_isize(&typ, layout.tp_basicsize)?,
            dictoffset: get_member_isize(&typ, layout.tp_dictoffset)?,
        })
    }

    pub(super) fn inline_values_addr(self, obj_addr: RemoteAddress) -> Option<RemoteAddress> {
        let basicsize = usize::try_from(self.basicsize).ok()?;
        if basicsize == 0 || basicsize % PTR_BYTES != 0 {
            return None;
        }
        obj_addr.checked_add(basicsize)
    }
}

pub(super) fn read_object_type_addr<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    obj_addr: RemoteAddress,
) -> crate::Result<Option<RemoteAddress>> {
    let type_addr = handle.read_ptr(crate::types::checked_remote_add(
        obj_addr,
        offsets.pyobject.ob_type.as_usize(),
    )?)?;
    Ok((!type_addr.is_null()).then_some(type_addr))
}

pub(super) fn read_type_name<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    type_addr: RemoteAddress,
    max_len: usize,
) -> crate::Result<String> {
    let layout = type_object_layout(offsets);
    let name_addr = read_type_ptr_field(handle, type_addr, layout.tp_name)?;
    read_c_string(handle, name_addr, max_len)
}

fn read_c_string<P: ProcessMemory>(
    handle: &P,
    addr: RemoteAddress,
    max_len: usize,
) -> crate::Result<String> {
    // Type names are bounded and decoded lossily. A missing terminator at the
    // bound is not reported separately.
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
) -> crate::Result<RemoteAddress> {
    Ok(handle.read_ptr(crate::types::checked_remote_add(type_addr, field_offset)?)?)
}

pub(super) fn read_type_dict<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    type_addr: RemoteAddress,
) -> crate::Result<RemoteAddress> {
    let layout = type_object_layout(offsets);
    read_type_ptr_field(handle, type_addr, layout.tp_dict)
}

pub(super) fn type_module_has_prefix<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    type_addr: RemoteAddress,
    module_prefix: &str,
) -> crate::Result<bool> {
    // Scan a bounded prefix of the type dictionary. Skip unreadable entries
    // that do not match.
    let dict_addr = read_type_dict(handle, offsets, type_addr)?;
    if dict_addr.is_null() {
        return Ok(false);
    }

    let mut cursor = DictCursor::new(handle, offsets, dict_addr)?;
    let mut scanned = 0usize;
    while scanned < MAX_TYPE_DICT_SCAN {
        scanned += 1;
        let Some(item) = cursor.next(handle)? else {
            break;
        };
        let CursorItem::KeyValue {
            key: name_addr,
            value: value_addr,
        } = item
        else {
            continue;
        };
        let Ok(name) = read_py_unicode_raw(handle, offsets, name_addr, "__module__".len()) else {
            continue;
        };
        if name != "__module__" {
            continue;
        }
        return Ok(read_py_unicode_raw(
            handle,
            offsets,
            value_addr,
            module_prefix_read_chars(module_prefix),
        )
        .is_ok_and(|module| module_has_prefix(&module, module_prefix)));
    }

    Ok(false)
}

fn module_prefix_read_chars(module_prefix: &str) -> usize {
    module_prefix.len().saturating_add(MODULE_PREFIX_READ_AHEAD)
}

fn module_has_prefix(module: &str, module_prefix: &str) -> bool {
    module == module_prefix
        || module
            .strip_prefix(module_prefix)
            .is_some_and(|suffix| suffix.starts_with('.'))
}

pub(super) fn type_has_descr_set<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    type_addr: RemoteAddress,
) -> crate::Result<bool> {
    let layout = type_object_layout(offsets);
    read_type_ptr_field(handle, type_addr, layout.tp_descr_set).map(|addr| !addr.is_null())
}

pub(super) fn read_type_mro<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    type_addr: RemoteAddress,
) -> crate::Result<Vec<RemoteAddress>> {
    // Null, empty, and all-null MROs fall back to the type itself. The fixed cap
    // prevents a corrupt tuple length from causing an unbounded read.
    let layout = type_object_layout(offsets);
    let mro_addr = read_type_ptr_field(handle, type_addr, layout.tp_mro)?;
    if mro_addr.is_null() {
        return Ok(vec![type_addr]);
    }

    let len = read_tuple_len(handle, offsets, mro_addr)?.min(MAX_MRO_ENTRIES);
    if len == 0 {
        return Ok(vec![type_addr]);
    }

    let items_base =
        crate::types::checked_remote_add(mro_addr, offsets.tuple_object.ob_item.as_usize())?;
    let items = handle.read_memory(items_base, len * PTR_BYTES)?;
    let mut out = Vec::with_capacity(len);
    for i in 0..len {
        let item = RemoteAddress::new(get_member_usize(&items, i * PTR_BYTES)?);
        if !item.is_null() {
            out.push(item);
        }
    }
    if out.is_empty() {
        out.push(type_addr);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::{module_has_prefix, module_prefix_read_chars, MODULE_PREFIX_READ_AHEAD};

    #[test]
    fn module_prefix_matches_exact_or_dotted_child_only() {
        assert!(module_has_prefix("pathlib", "pathlib"));
        assert!(module_has_prefix("pathlib._local", "pathlib"));
        assert!(!module_has_prefix("pathlib2", "pathlib"));
    }

    #[test]
    fn module_prefix_read_budget_reads_real_module_names_whole() {
        // The extra units expose the character after the requested prefix, so
        // `pathlib2` cannot match `pathlib`.
        let module_prefix = "pathlib";
        assert_eq!(
            module_prefix_read_chars(module_prefix),
            module_prefix.len().saturating_add(MODULE_PREFIX_READ_AHEAD)
        );
    }
}
