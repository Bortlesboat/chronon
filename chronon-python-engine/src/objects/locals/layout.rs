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
    pub tp_dict: usize,
    pub tp_descr_set: usize,
    pub tp_dictoffset: usize,
    pub tp_mro: usize,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct MemberDescriptorLayout {
    pub d_member: usize,
    pub size: usize,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct MemberDefLayout {
    pub typ: usize,
    pub offset: usize,
    pub flags: usize,
    pub size: usize,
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
    tp_init: usize,
    tp_alloc: usize,
    tp_new: usize,
    tp_free: usize,
    tp_is_gc: usize,
    tp_bases: usize,
    tp_mro: usize,
}

#[repr(C)]
struct PyMemberDescrObjectPrefix {
    ob_base: PyObjectPrefixFallback,
    payload: PyMemberDescrObjectPayload,
}

#[repr(C)]
struct PyMemberDescrObjectPayload {
    d_type: usize,
    d_name: usize,
    d_qualname: usize,
    d_member: usize,
}

#[repr(C)]
struct PyMemberDefPrefix {
    name: usize,
    typ: i32,
    offset: isize,
    flags: i32,
    doc: usize,
}

// Method-suite payloads in `PyHeapTypeObject` are needed only to find
// `ht_cached_keys` when the runtime does not export that offset. Spelling the
// fields by name keeps the fallback tied to CPython's C structs instead of to
// unexplained pointer counts.
#[repr(C)]
struct PyAsyncMethodsFallback {
    am_await: usize,
    am_aiter: usize,
    am_anext: usize,
    am_send: usize,
}

#[repr(C)]
struct PyNumberMethodsFallback {
    nb_add: usize,
    nb_subtract: usize,
    nb_multiply: usize,
    nb_remainder: usize,
    nb_divmod: usize,
    nb_power: usize,
    nb_negative: usize,
    nb_positive: usize,
    nb_absolute: usize,
    nb_bool: usize,
    nb_invert: usize,
    nb_lshift: usize,
    nb_rshift: usize,
    nb_and: usize,
    nb_xor: usize,
    nb_or: usize,
    nb_int: usize,
    nb_reserved: usize,
    nb_float: usize,
    nb_inplace_add: usize,
    nb_inplace_subtract: usize,
    nb_inplace_multiply: usize,
    nb_inplace_remainder: usize,
    nb_inplace_power: usize,
    nb_inplace_lshift: usize,
    nb_inplace_rshift: usize,
    nb_inplace_and: usize,
    nb_inplace_xor: usize,
    nb_inplace_or: usize,
    nb_floor_divide: usize,
    nb_true_divide: usize,
    nb_inplace_floor_divide: usize,
    nb_inplace_true_divide: usize,
    nb_index: usize,
    nb_matrix_multiply: usize,
    nb_inplace_matrix_multiply: usize,
}

#[repr(C)]
struct PyMappingMethodsFallback {
    mp_length: usize,
    mp_subscript: usize,
    mp_ass_subscript: usize,
}

#[repr(C)]
struct PySequenceMethodsFallback {
    sq_length: usize,
    sq_concat: usize,
    sq_repeat: usize,
    sq_item: usize,
    was_sq_slice: usize,
    sq_ass_item: usize,
    was_sq_ass_slice: usize,
    sq_contains: usize,
    sq_inplace_concat: usize,
    sq_inplace_repeat: usize,
}

#[repr(C)]
struct PyBufferProcsFallback {
    bf_getbuffer: usize,
    bf_releasebuffer: usize,
}

#[repr(C)]
struct HeapTypeObjectPayload {
    as_async: PyAsyncMethodsFallback,
    as_number: PyNumberMethodsFallback,
    as_mapping: PyMappingMethodsFallback,
    as_sequence: PySequenceMethodsFallback,
    as_buffer: PyBufferProcsFallback,
    ht_name: usize,
    ht_slots: usize,
    ht_qualname: usize,
    ht_cached_keys: usize,
}

// CPython `structmember.h` values used to accept only absolute object-valued
// slots. These are enum/flag values, not byte offsets. Other member kinds or
// relative member slots cannot be read as PyObject*.
const PY_MEMBER_T_OBJECT_EX: i32 = 16;
const PY_MEMBER_RELATIVE_SLOT_FLAG: i32 = 1 << 3;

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
        0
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
        tp_dict: fallback.tp_dict,
        tp_descr_set: fallback.tp_descr_set,
        tp_dictoffset: nonzero_offset(offsets.type_object.tp_dictoffset, fallback.tp_dictoffset),
        tp_mro: fallback.tp_mro,
    }
}

fn nonzero_offset(offset: u64, fallback: usize) -> usize {
    nonzero_usize(offset).unwrap_or(fallback)
}

fn nonzero_usize(offset: u64) -> Option<usize> {
    (offset != 0).then_some(offset as usize)
}

fn type_object_fallback_layout(offsets: &PyDebugOffsets) -> TypeObjectLayout {
    let payload = pyvar_object_payload_offset(
        offsets,
        std::mem::offset_of!(TypeObjectPrefixFallback, payload),
    );

    TypeObjectLayout {
        tp_name: payload + std::mem::offset_of!(TypeObjectPayload, tp_name),
        tp_basicsize: payload + std::mem::offset_of!(TypeObjectPayload, tp_basicsize),
        tp_flags: payload + std::mem::offset_of!(TypeObjectPayload, tp_flags),
        tp_flags_from_debug_offsets: false,
        tp_dict: payload + std::mem::offset_of!(TypeObjectPayload, tp_dict),
        tp_descr_set: payload + std::mem::offset_of!(TypeObjectPayload, tp_descr_set),
        tp_dictoffset: payload + std::mem::offset_of!(TypeObjectPayload, tp_dictoffset),
        tp_mro: payload + std::mem::offset_of!(TypeObjectPayload, tp_mro),
    }
}

fn pyobject_payload_offset(offsets: &PyDebugOffsets, fallback: usize) -> usize {
    nonzero_offset(offsets.pyobject.size, fallback)
}

fn pyvar_object_payload_offset(offsets: &PyDebugOffsets, fallback: usize) -> usize {
    nonzero_usize(offsets.pyobject.size)
        .map(|size| size + ISIZE_BYTES)
        .unwrap_or(fallback)
}

pub(crate) fn member_descriptor_layout(offsets: &PyDebugOffsets) -> MemberDescriptorLayout {
    let payload = pyobject_payload_offset(
        offsets,
        std::mem::offset_of!(PyMemberDescrObjectPrefix, payload),
    );
    let d_member = payload + std::mem::offset_of!(PyMemberDescrObjectPayload, d_member);
    MemberDescriptorLayout {
        d_member,
        size: d_member + PTR_BYTES,
    }
}

pub(crate) fn member_def_layout() -> MemberDefLayout {
    MemberDefLayout {
        typ: std::mem::offset_of!(PyMemberDefPrefix, typ),
        offset: std::mem::offset_of!(PyMemberDefPrefix, offset),
        flags: std::mem::offset_of!(PyMemberDefPrefix, flags),
        size: std::mem::size_of::<PyMemberDefPrefix>(),
    }
}

pub(crate) fn member_def_is_absolute_object_slot(
    member_type: i32,
    member_flags: i32,
    member_offset: isize,
) -> bool {
    member_type == PY_MEMBER_T_OBJECT_EX
        && member_flags & PY_MEMBER_RELATIVE_SLOT_FLAG == 0
        && member_offset >= 0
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

#[cfg(test)]
mod tests {
    use super::*;

    #[repr(C)]
    struct FreeThreadedPyObjectPrefix {
        ob_tid: usize,
        ob_flags: u16,
        ob_mutex: PyMutex,
        ob_gc_bits: u8,
        ob_ref_local: u32,
        ob_ref_shared: isize,
        ob_type: usize,
    }

    #[test]
    fn type_object_fallback_offsets_cover_descriptor_fields() {
        // GIVEN
        let offsets = PyDebugOffsets::default();

        // WHEN
        let layout = type_object_layout(&offsets);

        // THEN
        assert_eq!(
            layout.tp_dict,
            std::mem::offset_of!(TypeObjectPrefixFallback, payload)
                + std::mem::offset_of!(TypeObjectPayload, tp_dict)
        );
        assert_eq!(
            layout.tp_descr_set,
            std::mem::offset_of!(TypeObjectPrefixFallback, payload)
                + std::mem::offset_of!(TypeObjectPayload, tp_descr_set)
        );
        assert_eq!(
            layout.tp_dictoffset,
            std::mem::offset_of!(TypeObjectPrefixFallback, payload)
                + std::mem::offset_of!(TypeObjectPayload, tp_dictoffset)
        );
        assert_eq!(
            layout.tp_mro,
            std::mem::offset_of!(TypeObjectPrefixFallback, payload)
                + std::mem::offset_of!(TypeObjectPayload, tp_mro)
        );
        assert!(layout.tp_dict < layout.tp_descr_set);
        assert!(layout.tp_descr_set < layout.tp_dictoffset);
        assert!(layout.tp_dictoffset < layout.tp_mro);
    }

    #[test]
    fn type_object_fallback_offsets_follow_pyobject_header_size() {
        // GIVEN
        let mut offsets = PyDebugOffsets::default();
        offsets.pyobject.size = std::mem::size_of::<FreeThreadedPyObjectPrefix>() as u64;

        // WHEN
        let layout = type_object_layout(&offsets);

        // THEN
        let payload = std::mem::size_of::<FreeThreadedPyObjectPrefix>() + ISIZE_BYTES;
        assert_eq!(
            layout.tp_name,
            payload + std::mem::offset_of!(TypeObjectPayload, tp_name)
        );
        assert_eq!(
            layout.tp_basicsize,
            payload + std::mem::offset_of!(TypeObjectPayload, tp_basicsize)
        );
        assert_eq!(
            layout.tp_flags,
            payload + std::mem::offset_of!(TypeObjectPayload, tp_flags)
        );
        assert_eq!(
            layout.tp_dict,
            payload + std::mem::offset_of!(TypeObjectPayload, tp_dict)
        );
        assert_eq!(
            layout.tp_descr_set,
            payload + std::mem::offset_of!(TypeObjectPayload, tp_descr_set)
        );
        assert_eq!(
            layout.tp_dictoffset,
            payload + std::mem::offset_of!(TypeObjectPayload, tp_dictoffset)
        );
        assert_eq!(
            layout.tp_mro,
            payload + std::mem::offset_of!(TypeObjectPayload, tp_mro)
        );
    }

    #[test]
    fn member_descriptor_layout_points_to_member_def_pointer() {
        // GIVEN / WHEN
        let layout = member_descriptor_layout(&PyDebugOffsets::default());

        // THEN
        assert_eq!(
            layout.d_member,
            std::mem::offset_of!(PyMemberDescrObjectPrefix, payload)
                + std::mem::offset_of!(PyMemberDescrObjectPayload, d_member)
        );
        assert_eq!(layout.size, layout.d_member + PTR_BYTES);
    }

    #[test]
    fn member_descriptor_layout_follows_pyobject_header_size() {
        // GIVEN
        let mut offsets = PyDebugOffsets::default();
        offsets.pyobject.size = std::mem::size_of::<FreeThreadedPyObjectPrefix>() as u64;

        // WHEN
        let layout = member_descriptor_layout(&offsets);

        // THEN
        assert_eq!(
            layout.d_member,
            std::mem::size_of::<FreeThreadedPyObjectPrefix>()
                + std::mem::offset_of!(PyMemberDescrObjectPayload, d_member)
        );
        assert_eq!(layout.size, layout.d_member + PTR_BYTES);
    }

    #[test]
    fn heap_type_cached_keys_fallback_uses_named_payload_field() {
        // GIVEN
        let mut offsets = PyDebugOffsets::default();
        offsets.type_object.size = std::mem::size_of::<TypeObjectPrefixFallback>() as u64;

        // WHEN / THEN
        assert_eq!(
            heap_type_cached_keys_offset(&offsets),
            Some(
                std::mem::size_of::<TypeObjectPrefixFallback>()
                    + std::mem::offset_of!(HeapTypeObjectPayload, ht_cached_keys)
            )
        );
    }

    #[test]
    fn member_def_layout_covers_slot_fields() {
        // GIVEN / WHEN
        let layout = member_def_layout();

        // THEN
        assert_eq!(layout.typ, std::mem::offset_of!(PyMemberDefPrefix, typ));
        assert_eq!(
            layout.offset,
            std::mem::offset_of!(PyMemberDefPrefix, offset)
        );
        assert_eq!(layout.flags, std::mem::offset_of!(PyMemberDefPrefix, flags));
        assert_eq!(layout.size, std::mem::size_of::<PyMemberDefPrefix>());
    }
}
