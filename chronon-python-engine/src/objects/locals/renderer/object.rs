use super::{
    dict::{read_dict_keys_nentries_hint, read_dict_nentries_hint, DictCursor},
    object_slots::{read_slot_attrs, SlotAttr},
    type_object::{read_type_name, TypeInfo},
};
use crate::objects::graph::{ChildCursor, ContainerStyle, CursorItem};
use crate::objects::locals::layout::{
    dict_values_size_valid_offsets, heap_type_cached_keys_offset,
};
use crate::objects::locals::utils::escape_and_quote_string;
use crate::objects::reading::read_py_str;
use crate::offsets::{
    PyDebugOffsets, PY_TPFLAGS_HEAPTYPE, PY_TPFLAGS_INLINE_VALUES, PY_TPFLAGS_MANAGED_DICT,
    PY_TPFLAGS_TYPE_SUBCLASS,
};
use chronon_process::{ProcessMemory, RemoteAddress};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

const MAX_ATTR_NAME_CHARS: isize = 128;
const PTR_BYTES: usize = std::mem::size_of::<usize>();
const DICT_VALUES_U8_FIELD_WIDTH: usize = std::mem::size_of::<u8>();
// CPython 3.13 moved split instance values out of the managed-dict slot and
// introduced `Py_TPFLAGS_INLINE_VALUES` / `_PyObject_InlineValues()`.
const PY_MINOR_WITH_INLINE_VALUES_FLAG: u32 = 13;
// CPython 3.12 `PyDictOrValues` marks split values by storing
// `((char *)values) - 1`; `_PyDictOrValues_GetValues()` adds this tag back.
const PY_DICT_OR_VALUES_VALUES_TAG: usize = 1;

// CPython stores managed dictionaries in a pointer-sized pre-header before
// the object body; `_PyObject_ManagedDictPointer()` in Include/internal/
// pycore_object.h computes the address by stepping back over this pre-header
// on 3.13+. CPython 3.12 used `_PyObject_DictOrValuesPointer()` at the same
// GIL-build address, but its slot can hold either a dict pointer or a tagged
// `PyDictValues*`. These layouts model only the pointer-sized distance from
// that managed slot to `obj`; field names intentionally describe the source
// slot, not a full CPython pre-header.
#[repr(C)]
struct GilManagedDictSlotToObject {
    dict_or_values: usize,
    preheader_or_padding_0: usize,
    preheader_or_padding_1: usize,
}

#[repr(C)]
struct FreeThreadedManagedDictSlotToObject {
    dict: usize,
}

#[derive(Debug, Clone, Copy)]
enum ManagedDictSlot {
    Empty,
    Dict(RemoteAddress),
    SplitValues(RemoteAddress),
}

#[derive(Debug, Clone, Copy)]
enum AttributeSource {
    Dict(RemoteAddress),
    Split {
        keys_addr: RemoteAddress,
        values_addr: RemoteAddress,
    },
}

pub(super) fn container_style(type_name: &str) -> ContainerStyle {
    let display_name = if type_name.is_empty() {
        "object"
    } else {
        type_name
    };
    ContainerStyle {
        open: "<",
        close: ">",
        empty: format!("{display_name}<>").into(),
        prefix: display_name.to_string().into(),
        suffix: "",
        kv_separator: "=",
        trailing_comma_singleton: false,
    }
}

pub(super) fn display_name<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
    current_type_name: &str,
    max_len: usize,
) -> chronon_process::Result<String> {
    if current_type_name != "type"
        && TypeInfo::read(handle, offsets, addr)?
            .is_none_or(|type_info| type_info.flags & PY_TPFLAGS_TYPE_SUBCLASS == 0)
    {
        return Ok(current_type_name.to_string());
    }

    let name = read_type_name(handle, offsets, addr, max_len)?;
    if name.is_empty() {
        Ok(current_type_name.to_string())
    } else {
        Ok(name)
    }
}

pub(super) fn read_attr_count_hint<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
    slot_attrs_cache: &RefCell<HashMap<RemoteAddress, Vec<SlotAttr>>>,
) -> chronon_process::Result<Option<usize>> {
    let source = locate_attribute_source(handle, offsets, addr)?;
    let dict_count = match source {
        Some(AttributeSource::Dict(dict_addr)) => {
            read_dict_nentries_hint(handle, offsets, dict_addr)?
        }
        Some(AttributeSource::Split {
            keys_addr,
            values_addr,
        }) => read_split_values_used_hint(handle, offsets, keys_addr, values_addr)?,
        None => 0,
    };
    if dict_count > 0 {
        return Ok(Some(dict_count));
    }
    let count = cached_slot_attrs(handle, offsets, addr, slot_attrs_cache)?.len();
    Ok((count > 0).then_some(count))
}

pub(super) struct ObjectAttrCursor {
    offsets: PyDebugOffsets,
    dict: Option<DictCursor>,
    slots: Vec<SlotAttr>,
    slot_idx: usize,
    seen_labels: HashSet<String>,
}

impl ObjectAttrCursor {
    pub(super) fn new<P: ProcessMemory>(
        handle: &P,
        offsets: &PyDebugOffsets,
        addr: RemoteAddress,
        slot_attrs_cache: &RefCell<HashMap<RemoteAddress, Vec<SlotAttr>>>,
    ) -> chronon_process::Result<Option<Self>> {
        let source = locate_attribute_source(handle, offsets, addr)?;
        let slots = cached_slot_attrs(handle, offsets, addr, slot_attrs_cache)?;

        if source.is_none() && slots.is_empty() {
            return Ok(None);
        };

        let dict = match source {
            Some(AttributeSource::Dict(dict_addr)) => {
                Some(DictCursor::new(handle, offsets, dict_addr)?)
            }
            Some(AttributeSource::Split {
                keys_addr,
                values_addr,
            }) => Some(DictCursor::from_keys_and_values(
                handle,
                offsets,
                keys_addr,
                values_addr,
            )?),
            None => None,
        };

        Ok(Some(Self {
            offsets: *offsets,
            dict,
            slots,
            slot_idx: 0,
            seen_labels: HashSet::new(),
        }))
    }
}

fn cached_slot_attrs<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
    slot_attrs_cache: &RefCell<HashMap<RemoteAddress, Vec<SlotAttr>>>,
) -> chronon_process::Result<Vec<SlotAttr>> {
    if let Some(attrs) = slot_attrs_cache.borrow().get(&addr).cloned() {
        return Ok(attrs);
    }

    let attrs = read_slot_attrs(handle, offsets, addr)?;
    slot_attrs_cache.borrow_mut().insert(addr, attrs.clone());
    Ok(attrs)
}

impl<P: ProcessMemory> ChildCursor<P> for ObjectAttrCursor {
    fn next(&mut self, handle: &P) -> chronon_process::Result<Option<CursorItem>> {
        while let Some(slot) = self.slots.get(self.slot_idx) {
            self.slot_idx += 1;
            let label = format_attr_name(slot.name.clone());
            if !self.seen_labels.insert(label.clone()) {
                continue;
            }
            return Ok(Some(CursorItem::labeled(label, slot.value_addr)));
        }

        if let Some(dict) = self.dict.as_mut() {
            while let Some(item) = dict.next(handle)? {
                let Some(value_addr) = item.second else {
                    continue;
                };
                let Ok(name) = read_py_str(handle, &self.offsets, item.first, MAX_ATTR_NAME_CHARS)
                else {
                    continue;
                };
                let label = format_attr_name(name);
                if !self.seen_labels.insert(label.clone()) {
                    continue;
                }
                return Ok(Some(CursorItem::labeled(label, value_addr)));
            }
            self.dict = None;
        }
        Ok(None)
    }
}

fn locate_attribute_source<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    obj_addr: RemoteAddress,
) -> chronon_process::Result<Option<AttributeSource>> {
    let Some(type_info) = TypeInfo::read(handle, offsets, obj_addr)? else {
        return Ok(None);
    };

    if type_info.flags & PY_TPFLAGS_MANAGED_DICT != 0 {
        match read_managed_dict_slot(handle, offsets, obj_addr)? {
            ManagedDictSlot::Dict(dict_addr) => return Ok(Some(AttributeSource::Dict(dict_addr))),
            ManagedDictSlot::SplitValues(values_addr) => {
                if let Some(source) =
                    split_attribute_source_from_values(handle, offsets, type_info, values_addr)?
                {
                    return Ok(Some(source));
                }
            }
            ManagedDictSlot::Empty => {}
        }

        if type_info.flags & PY_TPFLAGS_INLINE_VALUES != 0 {
            if let Some(source) =
                inline_values_attribute_source(handle, offsets, obj_addr, type_info)?
            {
                return Ok(Some(source));
            }
        }
        return Ok(None);
    }

    // Negative tp_dictoffset points back from the end of variable-size
    // instances. Managed dictionaries and inline values cover the heap classes
    // Chronon currently renders here; skip the legacy variable-size form rather
    // than guessing the tail size from partially validated remote type data.
    if type_info.dictoffset > 0 {
        let dict_addr = handle.read_ptr(obj_addr + type_info.dictoffset as usize)?;
        if !dict_addr.is_null() {
            return Ok(Some(AttributeSource::Dict(dict_addr)));
        }
    }

    Ok(None)
}

fn read_managed_dict_slot<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    obj_addr: RemoteAddress,
) -> chronon_process::Result<ManagedDictSlot> {
    let offset = if offsets.free_threaded != 0 {
        std::mem::size_of::<FreeThreadedManagedDictSlotToObject>()
    } else {
        std::mem::size_of::<GilManagedDictSlotToObject>()
    };
    if obj_addr.as_usize() < offset {
        return Ok(ManagedDictSlot::Empty);
    }
    let slot_addr = handle.read_ptr(obj_addr - offset)?;
    if slot_addr.is_null() {
        return Ok(ManagedDictSlot::Empty);
    }

    // CPython 3.12's `PyDictOrValues` tags split-dict values by storing
    // `((char *)values) - 1`; `_PyDictOrValues_GetValues()` removes the tag by
    // adding it back. 3.13+ moved split values to `_PyObject_InlineValues()`.
    if offsets.minor_version() < PY_MINOR_WITH_INLINE_VALUES_FLAG
        && slot_addr.as_usize() & PY_DICT_OR_VALUES_VALUES_TAG != 0
    {
        return Ok(ManagedDictSlot::SplitValues(
            slot_addr + PY_DICT_OR_VALUES_VALUES_TAG,
        ));
    }

    if !slot_addr.is_aligned(PTR_BYTES) {
        return Ok(ManagedDictSlot::Empty);
    }
    Ok(ManagedDictSlot::Dict(slot_addr))
}

fn inline_values_attribute_source<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    obj_addr: RemoteAddress,
    type_info: TypeInfo,
) -> chronon_process::Result<Option<AttributeSource>> {
    let Some(values_addr) = type_info.inline_values_addr(obj_addr) else {
        return Ok(None);
    };
    if !inline_values_valid(handle, offsets, values_addr)? {
        return Ok(None);
    }
    split_attribute_source_from_values(handle, offsets, type_info, values_addr)
}

fn split_attribute_source_from_values<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    type_info: TypeInfo,
    values_addr: RemoteAddress,
) -> chronon_process::Result<Option<AttributeSource>> {
    if type_info.flags & PY_TPFLAGS_HEAPTYPE == 0 {
        return Ok(None);
    }
    let Some(offset) = heap_type_cached_keys_offset(offsets) else {
        return Ok(None);
    };
    let keys_addr = handle.read_ptr(type_info.addr + offset)?;
    Ok((!keys_addr.is_null()).then_some(AttributeSource::Split {
        keys_addr,
        values_addr,
    }))
}

fn inline_values_valid<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    values_addr: RemoteAddress,
) -> chronon_process::Result<bool> {
    let Some((_, valid_offset)) = dict_values_size_valid_offsets(offsets) else {
        return Ok(false);
    };
    let buf = handle.read_memory(values_addr, valid_offset + DICT_VALUES_U8_FIELD_WIDTH)?;
    Ok(buf.get(valid_offset).copied().unwrap_or(0) != 0)
}

fn read_split_values_used_hint<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    keys_addr: RemoteAddress,
    values_addr: RemoteAddress,
) -> chronon_process::Result<usize> {
    let Some((size_offset, _)) = dict_values_size_valid_offsets(offsets) else {
        return read_dict_keys_nentries_hint(handle, offsets, keys_addr);
    };
    let buf = handle.read_memory(values_addr, size_offset + DICT_VALUES_U8_FIELD_WIDTH)?;
    Ok(buf.get(size_offset).copied().unwrap_or(0) as usize)
}

pub(super) fn format_attr_name(name: String) -> String {
    if is_ascii_identifier(&name) {
        name
    } else {
        format!("[{}]", escape_and_quote_string(&name))
    }
}

fn is_ascii_identifier(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !(first == b'_' || first.is_ascii_alphabetic()) {
        return false;
    }
    bytes.all(|b| b == b'_' || b.is_ascii_alphanumeric())
}
