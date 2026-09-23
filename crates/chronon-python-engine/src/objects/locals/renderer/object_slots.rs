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
use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};
use std::ops::ControlFlow;
use std::sync::Arc;

// Bounds for functional descriptor scans such as resolving pathlib slots.
// They limit classification work rather than display, so verbose mode must not
// raise them. Display scans receive separate limits from `RenderPolicy`.

const MAX_ATTR_NAME_CHARS: usize = 128;
const MAX_CLASS_DICT_SCAN: usize = 512;

/// One supported `T_OBJECT_EX` member descriptor resolved against an instance.
pub(super) struct SlotAttr {
    /// Decoded descriptor name, bounded by the scan's name limit.
    pub(super) name: String,
    /// Non-null, aligned target address read from the instance's member slot.
    pub(super) value_addr: RemoteAddress,
}

#[derive(Clone)]
/// Immutable slot results cached for one object during one frame render.
pub(super) struct SlotAttrRead {
    /// Shared slot results in MRO order after descriptor-name deduplication.
    pub(super) attrs: Arc<[SlotAttr]>,
    /// A read or configured scan bound prevented a complete descriptor walk.
    pub(super) incomplete: bool,
}

#[derive(Clone, Copy)]
/// Bounds one display-oriented scan for slot-backed attributes.
pub(super) struct SlotReadLimits {
    /// Maximum supported slot attributes retained for display.
    pub(super) attrs: usize,
    /// Maximum class-dictionary candidates examined across the MRO.
    pub(super) candidates: usize,
    /// Maximum Unicode codepoints read from each descriptor name.
    pub(super) name_chars: usize,
}

#[derive(Default)]
/// Caches descriptor type pointers and classifications across stack frames.
///
/// Cache keys are remote descriptor and type addresses. The owner must discard
/// this cache when the sampled Python stack is no longer stable because CPython
/// may reuse addresses after objects are deallocated.
pub(super) struct DescriptorTypeCache {
    /// Descriptor address to type address; `None` caches a missing type pointer.
    type_addr: HashMap<RemoteAddress, Option<RemoteAddress>>,
    /// Classification facts keyed by target type-object address.
    info: HashMap<RemoteAddress, DescriptorTypeInfo>,
}

#[derive(Default)]
/// Lazily computed facts for one descriptor type address.
struct DescriptorTypeInfo {
    /// Whether `tp_descr_set` is present; `None` means not yet checked.
    is_data_descriptor: Option<bool>,
    /// Whether the type name identifies a member descriptor; `None` is unchecked.
    is_member_descriptor: Option<bool>,
}

/// Reads visible slot-backed attributes within the supplied scan limits.
///
/// Descriptor classifications come from a stack-scoped cache. Returned slot
/// data is immutable so planning and formatting can share it without copying
/// names. Only absolute `T_OBJECT_EX` members with aligned non-null values are
/// returned. Non-heap types have no scanned slots.
pub(super) fn read_slot_attrs<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    obj_addr: RemoteAddress,
    type_info: TypeInfo,
    descriptor_cache: &mut DescriptorTypeCache,
    limits: SlotReadLimits,
) -> crate::Result<SlotAttrRead> {
    if type_info.flags & PY_TPFLAGS_HEAPTYPE == 0 {
        return Ok(SlotAttrRead {
            attrs: Arc::default(),
            incomplete: false,
        });
    }
    let mut attrs = Vec::new();
    let max_slot_attrs = limits.attrs.min(limits.candidates);
    let incomplete = scan_slot_descriptors(
        handle,
        offsets,
        type_info,
        descriptor_cache,
        None,
        // The display path bounds the total candidate scan by the policy budget,
        // scans each class dict up to that same budget, and reads names at the
        // policy's name length.
        ScanBounds {
            max_descriptor_candidates: Some(limits.candidates),
            max_per_class: limits.candidates,
            name_chars: limits.name_chars,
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
        attrs: attrs.into(),
        incomplete: incomplete || reached_attr_limit,
    })
}

/// Resolve selected slot names in caller order for internal scalar printers.
///
/// Missing names, unsupported descriptors, null values, and non-heap objects
/// remain `None`. The fixed functional bounds apply independently of render
/// mode, and this call does not retain its descriptor cache.
pub(super) fn read_slot_values_by_names<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    obj_addr: RemoteAddress,
    target_names: &[&str],
) -> crate::Result<Vec<Option<RemoteAddress>>> {
    let mut values = vec![None; target_names.len()];
    let mut found = 0usize;
    let mut descriptor_cache = DescriptorTypeCache::default();
    let Some(type_info) = read_heap_type_info(handle, offsets, obj_addr)? else {
        return Ok(values);
    };
    scan_slot_descriptors(
        handle,
        offsets,
        type_info,
        &mut descriptor_cache,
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
/// Limits for one MRO scan, independent of the number of values it returns.
struct ScanBounds {
    /// Total candidate budget; `None` applies only the per-class bound.
    max_descriptor_candidates: Option<usize>,
    /// Maximum cursor advances in any one class dictionary.
    max_per_class: usize,
    /// Unicode codepoint limit for each descriptor name read.
    name_chars: usize,
}

/// Visit distinct data-descriptor names in MRO order without invoking Python.
///
/// Returns `true` when a scan bound stops traversal. A visitor-requested stop
/// returns `false`. Unopenable class dictionaries and unreadable names are
/// skipped; other read errors and visitor errors propagate.
fn scan_slot_descriptors<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    type_info: TypeInfo,
    descriptor_cache: &mut DescriptorTypeCache,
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
    let mut seen_data_descriptor_names = HashSet::default();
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
            if !is_data_descriptor(handle, offsets, descr_addr, descriptor_cache)? {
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
            if visit(name, descr_addr, descriptor_cache)?.is_break() {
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

    let Ok(type_name) = read_type_name(handle, offsets, type_addr, MAX_ATTR_NAME_CHARS) else {
        return Ok(false);
    };
    let is_member = type_name == "member_descriptor";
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
