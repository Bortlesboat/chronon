//! Derive CPython layouts for fields that the debug table does not export.
//!
//! Exported offsets remain authoritative. Fallback `repr(C)` prefixes assume
//! that the sampler and target have the same pointer width and byte order.

use crate::offsets::PyDebugOffsets;
use chronon_process::StructOffset;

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

#[derive(Clone, Copy)]
pub(super) struct DictKeysLayout {
    pub(super) dk_log2_index_bytes: usize,
    pub(super) dk_kind: usize,
    pub(super) dk_nentries: usize,
    pub(super) dk_indices: usize,
}

#[derive(Clone, Copy)]
pub(super) struct DictEntryLayout {
    pub(super) key: usize,
    pub(super) value: usize,
    pub(super) size: usize,
}

#[derive(Clone, Copy)]
pub(super) struct SetObjectLayout {
    pub(super) used: usize,
    pub(super) mask: usize,
    pub(super) table: usize,
}

#[derive(Clone, Copy)]
pub(super) struct SetEntryLayout {
    pub(super) key: usize,
    pub(super) hash: usize,
    pub(super) size: usize,
}

#[derive(Clone, Copy)]
pub(super) struct TypeObjectLayout {
    pub(super) tp_name: usize,
    pub(super) tp_basicsize: usize,
    pub(super) tp_flags: usize,
    pub(super) tp_flags_from_debug_offsets: bool,
    pub(super) tp_dict: usize,
    pub(super) tp_base: usize,
    pub(super) tp_descr_get: usize,
    pub(super) tp_descr_set: usize,
    pub(super) tp_dictoffset: usize,
    pub(super) tp_mro: usize,
}

#[derive(Clone, Copy)]
pub(super) struct MemberDescriptorLayout {
    pub(super) d_type: usize,
    pub(super) d_member: usize,
    pub(super) size: usize,
}

#[derive(Clone, Copy)]
pub(super) struct MemberDefLayout {
    pub(super) typ: usize,
    pub(super) offset: usize,
    pub(super) flags: usize,
    pub(super) size: usize,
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
struct SetObjectPayload {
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

pub(super) fn dict_keys_layout(offsets: &PyDebugOffsets) -> DictKeysLayout {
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

pub(super) fn dict_values_values_offset(offsets: &PyDebugOffsets) -> usize {
    if offsets.minor_version() >= PY_MINOR_WITH_COMPACT_UNICODE_DICT_VALUES_LAYOUT {
        std::mem::offset_of!(DictValuesV313, values)
    } else {
        0
    }
}

pub(super) fn dict_values_size_valid_offsets(offsets: &PyDebugOffsets) -> Option<(usize, usize)> {
    if offsets.minor_version() >= PY_MINOR_WITH_COMPACT_UNICODE_DICT_VALUES_LAYOUT {
        Some((
            std::mem::offset_of!(DictValuesV313, size),
            std::mem::offset_of!(DictValuesV313, valid),
        ))
    } else {
        None
    }
}

pub(super) fn dict_entry_layout(kind: u8) -> DictEntryLayout {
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

pub(super) fn set_object_layout(offsets: &PyDebugOffsets) -> SetObjectLayout {
    if let Some(set_object) = offsets.set_object {
        SetObjectLayout {
            used: set_object.used.as_usize(),
            mask: set_object.mask.as_usize(),
            table: set_object.table.as_usize(),
        }
    } else {
        let payload = pyobject_payload_offset(offsets);
        SetObjectLayout {
            used: payload + std::mem::offset_of!(SetObjectPayload, used),
            mask: payload + std::mem::offset_of!(SetObjectPayload, mask),
            table: payload + std::mem::offset_of!(SetObjectPayload, table),
        }
    }
}

pub(super) fn set_entry_layout() -> SetEntryLayout {
    SetEntryLayout {
        key: std::mem::offset_of!(SetEntry, key),
        hash: std::mem::offset_of!(SetEntry, hash),
        size: std::mem::size_of::<SetEntry>(),
    }
}

pub(super) fn type_object_layout(offsets: &PyDebugOffsets) -> TypeObjectLayout {
    let fallback = type_object_fallback_layout(offsets);
    TypeObjectLayout {
        tp_name: offsets.type_object.tp_name.as_usize(),
        tp_basicsize: offsets
            .type_object
            .tp_basicsize
            .map_or(fallback.tp_basicsize, StructOffset::as_usize),
        tp_flags: offsets.type_object.tp_flags.as_usize(),
        tp_flags_from_debug_offsets: true,
        tp_dict: fallback.tp_dict,
        tp_base: fallback.tp_base,
        tp_descr_get: fallback.tp_descr_get,
        tp_descr_set: fallback.tp_descr_set,
        tp_dictoffset: offsets
            .type_object
            .tp_dictoffset
            .map_or(fallback.tp_dictoffset, StructOffset::as_usize),
        tp_mro: fallback.tp_mro,
    }
}

fn type_object_fallback_layout(offsets: &PyDebugOffsets) -> TypeObjectLayout {
    let payload = pyvar_object_payload_offset(offsets);

    TypeObjectLayout {
        tp_name: payload + std::mem::offset_of!(TypeObjectPayload, tp_name),
        tp_basicsize: payload + std::mem::offset_of!(TypeObjectPayload, tp_basicsize),
        tp_flags: payload + std::mem::offset_of!(TypeObjectPayload, tp_flags),
        tp_flags_from_debug_offsets: false,
        tp_dict: payload + std::mem::offset_of!(TypeObjectPayload, tp_dict),
        tp_base: payload + std::mem::offset_of!(TypeObjectPayload, tp_base),
        tp_descr_get: payload + std::mem::offset_of!(TypeObjectPayload, tp_descr_get),
        tp_descr_set: payload + std::mem::offset_of!(TypeObjectPayload, tp_descr_set),
        tp_dictoffset: payload + std::mem::offset_of!(TypeObjectPayload, tp_dictoffset),
        tp_mro: payload + std::mem::offset_of!(TypeObjectPayload, tp_mro),
    }
}

fn pyobject_payload_offset(offsets: &PyDebugOffsets) -> usize {
    offsets.pyobject.size.as_usize()
}

fn pyvar_object_payload_offset(offsets: &PyDebugOffsets) -> usize {
    offsets.pyobject.size.as_usize() + ISIZE_BYTES
}

pub(super) fn member_descriptor_layout(offsets: &PyDebugOffsets) -> MemberDescriptorLayout {
    let payload = pyobject_payload_offset(offsets);
    let d_member = payload + std::mem::offset_of!(PyMemberDescrObjectPayload, d_member);
    MemberDescriptorLayout {
        d_type: payload + std::mem::offset_of!(PyMemberDescrObjectPayload, d_type),
        d_member,
        size: d_member + PTR_BYTES,
    }
}

pub(super) fn member_def_layout() -> MemberDefLayout {
    MemberDefLayout {
        typ: std::mem::offset_of!(PyMemberDefPrefix, typ),
        offset: std::mem::offset_of!(PyMemberDefPrefix, offset),
        flags: std::mem::offset_of!(PyMemberDefPrefix, flags),
        size: std::mem::size_of::<PyMemberDefPrefix>(),
    }
}

pub(super) fn member_def_is_absolute_object_slot(
    member_type: i32,
    member_flags: i32,
    member_offset: isize,
) -> bool {
    member_type == PY_MEMBER_T_OBJECT_EX
        && member_flags & PY_MEMBER_RELATIVE_SLOT_FLAG == 0
        && member_offset >= 0
}

pub(super) fn heap_type_cached_keys_offset(offsets: &PyDebugOffsets) -> usize {
    // Python 3.15 exports this directly. Older layouts do not, but they do
    // export `PyTypeObject` size, so the heap-type payload prefix can still
    // locate `ht_cached_keys` without baking in byte offsets.
    offsets.heap_type_object.map_or_else(
        || {
            offsets.type_object.size.as_usize()
                + std::mem::offset_of!(HeapTypeObjectPayload, ht_cached_keys)
        },
        |offsets| offsets.ht_cached_keys.as_usize(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroUsize;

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
    fn set_fallback_starts_after_the_target_object_header() {
        let mut offsets = crate::offsets::test_offsets();
        offsets.set_object = None;
        for header in [16, 32] {
            offsets.pyobject.size = crate::offsets::RemoteStructSize::try_new(header).unwrap();
            let layout = set_object_layout(&offsets);
            assert_eq!(layout.used, header + ISIZE_BYTES);
            assert_eq!(layout.mask, header + 2 * ISIZE_BYTES);
            assert_eq!(layout.table, header + 3 * ISIZE_BYTES);
        }
    }

    #[test]
    fn type_object_fallback_offsets_cover_descriptor_fields() {
        // GIVEN
        let offsets = crate::offsets::test_offsets();

        // WHEN
        let layout = type_object_layout(&offsets);

        // THEN
        assert_eq!(
            layout.tp_dict,
            offsets.pyobject.size.as_usize()
                + ISIZE_BYTES
                + std::mem::offset_of!(TypeObjectPayload, tp_dict)
        );
        assert_eq!(
            layout.tp_descr_set,
            offsets.pyobject.size.as_usize()
                + ISIZE_BYTES
                + std::mem::offset_of!(TypeObjectPayload, tp_descr_set)
        );
        assert_eq!(
            layout.tp_dictoffset,
            offsets.pyobject.size.as_usize()
                + ISIZE_BYTES
                + std::mem::offset_of!(TypeObjectPayload, tp_dictoffset)
        );
        assert_eq!(
            layout.tp_mro,
            offsets.pyobject.size.as_usize()
                + ISIZE_BYTES
                + std::mem::offset_of!(TypeObjectPayload, tp_mro)
        );
        assert_eq!(
            layout.tp_base,
            offsets.pyobject.size.as_usize()
                + ISIZE_BYTES
                + std::mem::offset_of!(TypeObjectPayload, tp_base)
        );
        assert_eq!(
            layout.tp_descr_get,
            offsets.pyobject.size.as_usize()
                + ISIZE_BYTES
                + std::mem::offset_of!(TypeObjectPayload, tp_descr_get)
        );
        assert!(layout.tp_dict < layout.tp_descr_set);
        assert!(layout.tp_descr_set < layout.tp_dictoffset);
        assert!(layout.tp_dictoffset < layout.tp_mro);
    }

    #[test]
    fn type_object_fallback_offsets_follow_pyobject_header_size() {
        // GIVEN
        let mut offsets = crate::offsets::test_offsets();
        let Some(size) = NonZeroUsize::new(std::mem::size_of::<FreeThreadedPyObjectPrefix>())
        else {
            panic!("test object prefix must be nonempty");
        };
        offsets.pyobject.size = crate::offsets::RemoteStructSize::new(size);

        // WHEN
        let layout = type_object_layout(&offsets);

        // THEN
        let payload = std::mem::size_of::<FreeThreadedPyObjectPrefix>() + ISIZE_BYTES;
        assert_eq!(
            layout.tp_dict,
            payload + std::mem::offset_of!(TypeObjectPayload, tp_dict)
        );
        assert_eq!(
            layout.tp_descr_set,
            payload + std::mem::offset_of!(TypeObjectPayload, tp_descr_set)
        );
        assert_eq!(
            layout.tp_mro,
            payload + std::mem::offset_of!(TypeObjectPayload, tp_mro)
        );
    }

    #[test]
    fn member_descriptor_layout_points_to_member_def_pointer() {
        // GIVEN / WHEN
        let offsets = crate::offsets::test_offsets();
        let layout = member_descriptor_layout(&offsets);

        // THEN
        assert_eq!(
            layout.d_member,
            offsets.pyobject.size.as_usize()
                + std::mem::offset_of!(PyMemberDescrObjectPayload, d_member)
        );
        assert_eq!(layout.d_type, offsets.pyobject.size.as_usize());
        assert_eq!(layout.size, layout.d_member + PTR_BYTES);
    }

    #[test]
    fn member_descriptor_layout_follows_pyobject_header_size() {
        // GIVEN
        let mut offsets = crate::offsets::test_offsets();
        let Some(size) = NonZeroUsize::new(std::mem::size_of::<FreeThreadedPyObjectPrefix>())
        else {
            panic!("test object prefix must be nonempty");
        };
        offsets.pyobject.size = crate::offsets::RemoteStructSize::new(size);

        // WHEN
        let layout = member_descriptor_layout(&offsets);

        // THEN
        assert_eq!(
            layout.d_member,
            std::mem::size_of::<FreeThreadedPyObjectPrefix>()
                + std::mem::offset_of!(PyMemberDescrObjectPayload, d_member)
        );
        assert_eq!(layout.d_type, offsets.pyobject.size.as_usize());
        assert_eq!(layout.size, layout.d_member + PTR_BYTES);
    }

    #[test]
    fn heap_type_cached_keys_fallback_uses_named_payload_field() {
        // GIVEN
        let mut offsets = crate::offsets::test_offsets();
        offsets.heap_type_object = None;
        let type_object_size = 1024;
        let Some(size) = NonZeroUsize::new(type_object_size) else {
            panic!("test type object prefix must be nonempty");
        };
        offsets.type_object.size = crate::offsets::RemoteStructSize::new(size);

        // WHEN / THEN
        assert_eq!(
            heap_type_cached_keys_offset(&offsets),
            type_object_size + std::mem::offset_of!(HeapTypeObjectPayload, ht_cached_keys)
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
