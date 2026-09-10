use super::{
    dict::DictCursor,
    type_object::{
        read_object_type_addr, read_type_dict, read_type_mro, read_type_name, type_has_descr_set,
        TypeInfo,
    },
};
use crate::buffer::{get_member_i32, get_member_isize, get_member_usize};
use crate::objects::graph::{ChildCursor, CursorItem};
use crate::objects::locals::layout::{
    member_def_is_absolute_object_slot, member_def_layout, member_descriptor_layout,
};
use crate::objects::unicode::read_py_unicode_raw;
use crate::offsets::{PyDebugOffsets, PY_TPFLAGS_HEAPTYPE};
use chronon_process::{ProcessMemory, RemoteAddress};
use std::collections::{HashMap, HashSet};
use std::ops::ControlFlow;

// Safety bounds for the *functional* descriptor scan (e.g. resolving pathlib
// slots and comparing a descriptor's type name). These are intentionally
// mode-independent: they bound classification work, not user-facing display, so
// verbose must not lift them. The display path takes its name/scan caps from the
// RenderPolicy instead.

const MAX_ATTR_NAME_CHARS: usize = 128;
const MAX_CLASS_DICT_SCAN: usize = 512;

#[derive(Clone)]
pub(super) struct SlotAttr {
    pub(super) name: String,
    pub(super) value_addr: RemoteAddress,
}

#[derive(Clone)]
pub(super) struct SlotAttrRead {
    pub(super) attrs: Vec<SlotAttr>,
    /// A read or configured scan bound prevented a complete descriptor walk.
    pub(super) incomplete: bool,
}

#[derive(Default)]
struct DescriptorTypeCache {
    type_addr: HashMap<RemoteAddress, Option<RemoteAddress>>,
    info: HashMap<RemoteAddress, DescriptorTypeInfo>,
}

#[derive(Default)]
struct DescriptorTypeInfo {
    is_data_descriptor: Option<bool>,
    is_member_descriptor: Option<bool>,
}

pub(super) fn read_slot_attrs_with_limit<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    obj_addr: RemoteAddress,
    max_descriptor_candidates: usize,
    max_slot_attrs: usize,
    name_chars: usize,
) -> crate::Result<SlotAttrRead> {
    let mut attrs = Vec::new();
    let max_slot_attrs = max_slot_attrs.min(max_descriptor_candidates);
    let incomplete = scan_slot_descriptors(
        handle,
        offsets,
        obj_addr,
        None,
        // The display path bounds the total candidate scan by the policy budget,
        // scans each class dict up to that same budget, and reads names at the
        // policy's name length.
        ScanBounds {
            max_descriptor_candidates: Some(max_descriptor_candidates),
            max_per_class: max_descriptor_candidates,
            name_chars,
        },
        |name, descr_addr, cache| {
            if let Some(attr) =
                read_slot_attr_from_descriptor(handle, offsets, obj_addr, name, descr_addr, cache)?
            {
                attrs.push(attr);
            }
            Ok(if attrs.len() >= max_slot_attrs {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            })
        },
    )?;
    let reached_attr_limit = attrs.len() >= max_slot_attrs;
    Ok(SlotAttrRead {
        attrs,
        incomplete: incomplete || reached_attr_limit,
    })
}

pub(super) fn read_slot_values_by_names<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    obj_addr: RemoteAddress,
    target_names: &[&str],
) -> crate::Result<Vec<Option<RemoteAddress>>> {
    let mut values = vec![None; target_names.len()];
    let mut found = 0usize;
    scan_slot_descriptors(
        handle,
        offsets,
        obj_addr,
        Some(target_names),
        ScanBounds {
            max_descriptor_candidates: None,
            max_per_class: MAX_CLASS_DICT_SCAN,
            name_chars: MAX_ATTR_NAME_CHARS,
        },
        |name, descr_addr, cache| {
            let Some(idx) = target_names
                .iter()
                .position(|target| *target == name.as_str())
            else {
                return Ok(ControlFlow::Continue(()));
            };
            if values[idx].is_some() {
                return Ok(ControlFlow::Continue(()));
            }

            if let Some(attr) =
                read_slot_attr_from_descriptor(handle, offsets, obj_addr, name, descr_addr, cache)?
            {
                values[idx] = Some(attr.value_addr);
                found += 1;
            }

            if found == target_names.len() {
                Ok(ControlFlow::Break(()))
            } else {
                Ok(ControlFlow::Continue(()))
            }
        },
    )?;
    Ok(values)
}

fn read_heap_type_info<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    obj_addr: RemoteAddress,
) -> crate::Result<Option<TypeInfo>> {
    let Some(type_info) = TypeInfo::read(handle, offsets, obj_addr)? else {
        return Ok(None);
    };
    if type_info.flags & PY_TPFLAGS_HEAPTYPE == 0 {
        return Ok(None);
    }
    Ok(Some(type_info))
}

fn read_slot_attr_from_descriptor<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    obj_addr: RemoteAddress,
    name: String,
    descr_addr: RemoteAddress,
    descriptor_cache: &mut DescriptorTypeCache,
) -> crate::Result<Option<SlotAttr>> {
    if !is_member_descriptor(handle, offsets, descr_addr, descriptor_cache)? {
        return Ok(None);
    }

    if name.is_empty() || name.as_str() == "__dict__" || name.as_str() == "__weakref__" {
        return Ok(None);
    }

    let descr_layout = member_descriptor_layout(offsets);
    let descr = handle.read_memory(descr_addr, descr_layout.size)?;
    let member_addr = RemoteAddress::new(get_member_usize(&descr, descr_layout.d_member)?);
    if member_addr.is_null() {
        return Ok(None);
    }

    let member_layout = member_def_layout();
    let member = handle.read_memory(member_addr, member_layout.size)?;
    let member_type = get_member_i32(&member, member_layout.typ)?;
    let member_flags = get_member_i32(&member, member_layout.flags)?;
    let member_offset = get_member_isize(&member, member_layout.offset)?;

    // This renderer supports absolute T_OBJECT_EX entries. Relative entries
    // and other member types need different address or decoding rules.
    if !member_def_is_absolute_object_slot(member_type, member_flags, member_offset) {
        return Ok(None);
    }

    let value_addr = handle.read_ptr(crate::types::checked_remote_add(
        obj_addr,
        member_offset.unsigned_abs(),
    )?)?;
    if value_addr.is_null() || !value_addr.is_aligned_for::<usize>() {
        return Ok(None);
    }

    Ok(Some(SlotAttr { name, value_addr }))
}

/// How far a descriptor scan may read. `max_descriptor_candidates` bounds the
/// total across the whole MRO (the display path caps this; the functional path
/// leaves it open); `max_per_class` and `name_chars` are per-class-dict bounds.
struct ScanBounds {
    max_descriptor_candidates: Option<usize>,
    max_per_class: usize,
    name_chars: usize,
}

fn scan_slot_descriptors<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    obj_addr: RemoteAddress,
    name_filter: Option<&[&str]>,
    bounds: ScanBounds,
    mut visit: impl FnMut(
        String,
        RemoteAddress,
        &mut DescriptorTypeCache,
    ) -> crate::Result<ControlFlow<()>>,
) -> crate::Result<bool> {
    // MRO order and raw-name deduplication preserve Python's descriptor
    // shadowing rules. This scan never invokes a descriptor or other Python code.
    let Some(type_info) = read_heap_type_info(handle, offsets, obj_addr)? else {
        return Ok(false);
    };

    let mut descriptor_cache = DescriptorTypeCache::default();
    let mut seen_data_descriptor_names = HashSet::new();
    let mut scanned_candidates = 0usize;
    for class_addr in read_type_mro(handle, offsets, type_info.addr)? {
        let dict_addr = read_type_dict(handle, offsets, class_addr)?;
        if dict_addr.is_null() {
            continue;
        }

        let Ok(mut cursor) = DictCursor::new(handle, offsets, dict_addr) else {
            continue;
        };
        let mut scanned = 0usize;
        while scanned < bounds.max_per_class {
            scanned += 1;
            if bounds
                .max_descriptor_candidates
                .is_some_and(|max_candidates| scanned_candidates >= max_candidates)
            {
                return Ok(true);
            }
            scanned_candidates += 1;
            let Some(item) = cursor.next(handle)? else {
                break;
            };
            let CursorItem::KeyValue {
                key: name_addr,
                value: descr_addr,
            } = item
            else {
                continue;
            };
            if !is_data_descriptor(handle, offsets, descr_addr, &mut descriptor_cache)? {
                continue;
            }
            let Ok(name) = read_py_unicode_raw(handle, offsets, name_addr, bounds.name_chars)
            else {
                continue;
            };
            if name_filter.is_some_and(|targets| !targets.contains(&name.as_str())) {
                continue;
            }
            if !seen_data_descriptor_names.insert(name.clone()) {
                continue;
            }
            if visit(name, descr_addr, &mut descriptor_cache)?.is_break() {
                return Ok(false);
            }
        }
        if scanned >= bounds.max_per_class {
            return Ok(true);
        }
    }
    Ok(false)
}

fn is_member_descriptor<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    descr_addr: RemoteAddress,
    descriptor_cache: &mut DescriptorTypeCache,
) -> crate::Result<bool> {
    let Some(type_addr) = descriptor_type_addr(handle, offsets, descr_addr, descriptor_cache)?
    else {
        return Ok(false);
    };
    if let Some(is_member) = descriptor_cache
        .info
        .get(&type_addr)
        .and_then(|info| info.is_member_descriptor)
    {
        return Ok(is_member);
    }

    let is_member = read_type_name(handle, offsets, type_addr, MAX_ATTR_NAME_CHARS)
        .is_ok_and(|name| name == "member_descriptor");
    descriptor_cache
        .info
        .entry(type_addr)
        .or_default()
        .is_member_descriptor = Some(is_member);
    Ok(is_member)
}

fn is_data_descriptor<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    descr_addr: RemoteAddress,
    descriptor_cache: &mut DescriptorTypeCache,
) -> crate::Result<bool> {
    let Some(type_addr) = descriptor_type_addr(handle, offsets, descr_addr, descriptor_cache)?
    else {
        return Ok(false);
    };
    if let Some(is_data_descriptor) = descriptor_cache
        .info
        .get(&type_addr)
        .and_then(|info| info.is_data_descriptor)
    {
        return Ok(is_data_descriptor);
    }

    let is_data_descriptor = type_has_descr_set(handle, offsets, type_addr)?;
    descriptor_cache
        .info
        .entry(type_addr)
        .or_default()
        .is_data_descriptor = Some(is_data_descriptor);
    Ok(is_data_descriptor)
}

fn descriptor_type_addr<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    descr_addr: RemoteAddress,
    descriptor_cache: &mut DescriptorTypeCache,
) -> crate::Result<Option<RemoteAddress>> {
    if let Some(type_addr) = descriptor_cache.type_addr.get(&descr_addr).copied() {
        return Ok(type_addr);
    }

    let type_addr = read_object_type_addr(handle, offsets, descr_addr)?;
    descriptor_cache.type_addr.insert(descr_addr, type_addr);
    Ok(type_addr)
}
