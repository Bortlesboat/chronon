use crate::offsets::PyDebugOffsets;

// CPython 3.13 introduced the dk_mutex byte in dict keys headers (used by both
// GIL and free-threaded builds).
const PY_MINOR_WITH_DICTKEYS_MUTEX_LAYOUT: u32 = 13;
// CPython 3.13 changed the split-dict values header layout.
const PY_MINOR_WITH_COMPACT_UNICODE_DICT_VALUES_LAYOUT: u32 = 13;
const DICT_KEYS_UNICODE: u8 = 1;
const DICT_KEYS_SPLIT: u8 = 2;
// Host word sizes used for CPython layout calculations. Chronon samples a
// same-architecture target, so these match the remote process word sizes.
const PTR_BYTES: usize = std::mem::size_of::<usize>();
const ISIZE_BYTES: usize = std::mem::size_of::<isize>();

#[derive(Debug, Clone, Copy)]
pub(crate) struct DictKeysLayout {
    pub dk_log2_index_bytes: usize,
    pub dk_kind: usize,
    pub dk_nentries: usize,
    pub dk_indices: usize,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct DictEntryLayout {
    pub key: usize,
    pub value: usize,
    pub size: usize,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct SetObjectLayout {
    pub used: usize,
    pub mask: usize,
    pub table: usize,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct SetEntryLayout {
    pub key: usize,
    pub hash: usize,
    pub size: usize,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct TypeObjectLayout {
    pub tp_name: usize,
    pub tp_basicsize: usize,
    pub tp_flags: usize,
    pub tp_flags_from_debug_offsets: bool,
    pub tp_dictoffset: usize,
}

#[repr(C)]
struct DictKeysV312 {
    dk_refcnt: isize,
    dk_log2_size: u8,
    dk_log2_index_bytes: u8,
    dk_kind: u8,
    _pad0: u8,
    dk_version: u32,
    dk_usable: isize,
    dk_nentries: isize,
    dk_indices: [u8; 0],
}

#[repr(C)]
struct PyMutex {
    _bits: u8,
}

#[repr(C)]
struct DictKeysV313Ft {
    dk_refcnt: isize,
    dk_log2_size: u8,
    dk_log2_index_bytes: u8,
    dk_kind: u8,
    dk_mutex: PyMutex,
    dk_version: u32,
    dk_usable: isize,
    dk_nentries: isize,
    dk_indices: [u8; 0],
}

#[repr(C)]
struct DictValuesV312 {
    values: [usize; 1],
}

#[repr(C)]
struct DictValuesV313 {
    capacity: u8,
    size: u8,
    embedded: u8,
    valid: u8,
    values: [usize; 1],
}

#[repr(C)]
struct DictEntryGeneral {
    me_hash: isize,
    me_key: usize,
    me_value: usize,
}

#[repr(C)]
struct DictEntryUnicode {
    me_key: usize,
    me_value: usize,
}

// These fallback prefixes are only used when CPython's exported debug-offset
// table is missing a field. Runtime offsets stay authoritative; the repr(C)
// shapes keep older/partial tables usable, and `pyobject.size` lets the same
// field payloads work with the larger free-threaded object header.
#[repr(C)]
struct PyObjectPrefixFallback {
    ob_refcnt: usize,
    ob_type: usize,
}

#[repr(C)]
struct SetObjectFallback {
    ob_base: PyObjectPrefixFallback,
    fill: isize,
    used: isize,
    mask: isize,
    table: usize,
}

#[repr(C)]
struct SetEntry {
    key: usize,
    hash: isize,
}

#[repr(C)]
struct PyVarObjectPrefixFallback {
    ob_base: PyObjectPrefixFallback,
    ob_size: isize,
}

#[repr(C)]
struct TypeObjectPrefixFallback {
    ob_base: PyVarObjectPrefixFallback,
    payload: TypeObjectPayload,
}

#[repr(C)]
struct TypeObjectPayload {
    tp_name: usize,
    tp_basicsize: isize,
    tp_itemsize: isize,
    tp_dealloc: usize,
    tp_vectorcall_offset: isize,
    tp_getattr: usize,
    tp_setattr: usize,
    tp_as_async: usize,
    tp_repr: usize,
    tp_as_number: usize,
    tp_as_sequence: usize,
    tp_as_mapping: usize,
    tp_hash: usize,
    tp_call: usize,
    tp_str: usize,
    tp_getattro: usize,
    tp_setattro: usize,
    tp_as_buffer: usize,
    tp_flags: usize,
    tp_doc: usize,
    tp_traverse: usize,
    tp_clear: usize,
    tp_richcompare: usize,
    tp_weaklistoffset: isize,
    tp_iter: usize,
    tp_iternext: usize,
    tp_methods: usize,
    tp_members: usize,
    tp_getset: usize,
    tp_base: usize,
    tp_dict: usize,
    tp_descr_get: usize,
    tp_descr_set: usize,
    tp_dictoffset: isize,
}

pub(crate) fn dict_keys_layout(offsets: &PyDebugOffsets) -> DictKeysLayout {
    if offsets.minor_version() >= PY_MINOR_WITH_DICTKEYS_MUTEX_LAYOUT {
        // CPython 3.13+ uses compatible offsets for these fields in both GIL and
        // free-threaded builds; `dk_mutex` occupies the byte that was padding.
        DictKeysLayout {
            dk_log2_index_bytes: std::mem::offset_of!(DictKeysV313Ft, dk_log2_index_bytes),
            dk_kind: std::mem::offset_of!(DictKeysV313Ft, dk_kind),
            dk_nentries: std::mem::offset_of!(DictKeysV313Ft, dk_nentries),
            dk_indices: std::mem::offset_of!(DictKeysV313Ft, dk_indices),
        }
    } else {
        DictKeysLayout {
            dk_log2_index_bytes: std::mem::offset_of!(DictKeysV312, dk_log2_index_bytes),
            dk_kind: std::mem::offset_of!(DictKeysV312, dk_kind),
            dk_nentries: std::mem::offset_of!(DictKeysV312, dk_nentries),
            dk_indices: std::mem::offset_of!(DictKeysV312, dk_indices),
        }
    }
}

pub(crate) fn dict_values_values_offset(offsets: &PyDebugOffsets) -> usize {
    if offsets.minor_version() >= PY_MINOR_WITH_COMPACT_UNICODE_DICT_VALUES_LAYOUT {
        std::mem::offset_of!(DictValuesV313, values)
    } else {
        std::mem::offset_of!(DictValuesV312, values)
    }
}

pub(crate) fn dict_values_size_valid_offsets(offsets: &PyDebugOffsets) -> Option<(usize, usize)> {
    if offsets.minor_version() >= PY_MINOR_WITH_COMPACT_UNICODE_DICT_VALUES_LAYOUT {
        Some((
            std::mem::offset_of!(DictValuesV313, size),
            std::mem::offset_of!(DictValuesV313, valid),
        ))
    } else {
        None
    }
}

pub(crate) fn dict_entry_layout(kind: u8) -> DictEntryLayout {
    match kind {
        // DICT_KEYS_UNICODE / DICT_KEYS_SPLIT
        // For split dicts value comes from ma_values; `value` offset here is
        // only used for combined dicts.
        DICT_KEYS_UNICODE | DICT_KEYS_SPLIT => DictEntryLayout {
            key: std::mem::offset_of!(DictEntryUnicode, me_key),
            value: std::mem::offset_of!(DictEntryUnicode, me_value),
            size: std::mem::size_of::<DictEntryUnicode>(),
        },
        // DICT_KEYS_GENERAL (0) and unknown kinds: conservative general layout.
        _ => DictEntryLayout {
            key: std::mem::offset_of!(DictEntryGeneral, me_key),
            value: std::mem::offset_of!(DictEntryGeneral, me_value),
            size: std::mem::size_of::<DictEntryGeneral>(),
        },
    }
}

pub(crate) fn set_object_layout(offsets: &PyDebugOffsets) -> SetObjectLayout {
    if offsets.set_object.used != 0 && offsets.set_object.mask != 0 && offsets.set_object.table != 0
    {
        SetObjectLayout {
            used: offsets.set_object.used as usize,
            mask: offsets.set_object.mask as usize,
            table: offsets.set_object.table as usize,
        }
    } else {
        // Fallback for runtimes where set debug offsets are unavailable. This
        // keeps set rendering functional on newer/variant builds while still
        // preferring runtime-provided offsets when present.
        SetObjectLayout {
            used: std::mem::offset_of!(SetObjectFallback, used),
            mask: std::mem::offset_of!(SetObjectFallback, mask),
            table: std::mem::offset_of!(SetObjectFallback, table),
        }
    }
}

pub(crate) fn set_entry_layout() -> SetEntryLayout {
    SetEntryLayout {
        key: std::mem::offset_of!(SetEntry, key),
        hash: std::mem::offset_of!(SetEntry, hash),
        size: std::mem::size_of::<SetEntry>(),
    }
}

pub(crate) fn type_object_layout(offsets: &PyDebugOffsets) -> TypeObjectLayout {
    let fallback = type_object_fallback_layout(offsets);
    TypeObjectLayout {
        tp_name: nonzero_offset(offsets.type_object.tp_name, fallback.tp_name),
        tp_basicsize: nonzero_offset(offsets.type_object.tp_basicsize, fallback.tp_basicsize),
        tp_flags: nonzero_offset(offsets.type_object.tp_flags, fallback.tp_flags),
        tp_flags_from_debug_offsets: offsets.type_object.tp_flags != 0,
        tp_dictoffset: std::mem::offset_of!(TypeObjectPrefixFallback, tp_dictoffset),
    }
}

pub(crate) fn heap_type_cached_keys_offset(offsets: &PyDebugOffsets) -> Option<usize> {
    // Python 3.15 exports this directly. Older layouts do not, but they do
    // export `PyTypeObject` size, so the heap-type payload prefix can still
    // locate `ht_cached_keys` without baking in byte offsets.
    nonzero_usize(offsets.heap_type_object.ht_cached_keys).or_else(|| {
        nonzero_usize(offsets.type_object.size)
            .map(|size| size + std::mem::offset_of!(HeapTypeObjectPayload, ht_cached_keys))
    })
}
