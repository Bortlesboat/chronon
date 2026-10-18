use super::{
    dict::DictCursor,
    remote_array::RemoteArray,
    sequence::{read_tuple_items, read_tuple_len},
};
use crate::buffer::{get_member_isize, get_member_u64, get_member_usize};
use crate::objects::capture::{CaptureBudget, ChildAddresses, ChildReader};
use crate::objects::locals::layout::type_object_layout;
use crate::objects::unicode::read_py_unicode_preview;
use crate::offsets::{PyDebugOffsets, PY_TPFLAGS_HEAPTYPE, PY_TPFLAGS_UNICODE_SUBCLASS};
use crate::preview::{CapturedPart, MissingData, PythonString, StopReason};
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

    /// Object-valued members must fit in the fixed part of the actual instance.
    pub(super) fn contains_pointer_slot(self, offset: usize) -> bool {
        usize::try_from(self.basicsize)
            .is_ok_and(|size| offset.checked_add(PTR_BYTES).is_some_and(|end| end <= size))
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
    budget: &CaptureBudget,
) -> crate::Result<CapturedPart<Vec<u8>>> {
    let layout = type_object_layout(offsets);
    let name_addr = read_type_ptr_field(handle, type_addr, layout.tp_name)?;
    read_c_string(handle, name_addr, max_len, budget)
}

fn read_c_string<P: ProcessMemory>(
    handle: &P,
    addr: RemoteAddress,
    max_len: usize,
    budget: &CaptureBudget,
) -> crate::Result<CapturedPart<Vec<u8>>> {
    if addr.is_null() {
        return Err(crate::Error::InvalidData("null type name".into()));
    }
    let extent = max_len
        .checked_add(1)
        .ok_or_else(|| crate::Error::InvalidData("type name bound overflow".into()))?;
    let mut bytes = RemoteArray::new(addr, 1, extent);
    if !budget.reserve_storage(max_len) {
        return Err(crate::Error::InvalidData(
            "type label storage budget exhausted".into(),
        ));
    }
    let mut name = Vec::with_capacity(max_len);
    for index in 0..extent {
        let byte = match bytes.get(handle, index, budget) {
            Ok(Some(byte)) => byte[0],
            Ok(None) => unreachable!("bounded byte index"),
            Err(_) => {
                return Ok(CapturedPart::partial(
                    name,
                    MissingData::Unverified(budget.take_denial().unwrap_or(StopReason::ReadError)),
                ));
            }
        };
        if byte == 0 {
            return Ok(CapturedPart::complete(name));
        }
        if index == max_len {
            return Ok(CapturedPart::partial(name, MissingData::Unknown));
        }
        name.push(byte);
    }
    unreachable!("terminator or one-byte probe completes the bounded scan")
}

/// Establish Unicode layout before decoding a dictionary key or named slot.
pub(super) fn is_unicode<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
) -> crate::Result<bool> {
    Ok(TypeInfo::read(handle, offsets, addr)?
        .is_some_and(|info| info.flags & PY_TPFLAGS_UNICODE_SUBCLASS != 0))
}

/// Complete equality facts. The capture reader must bound decoded storage as
/// well as reads before this helper can request the whole name.
pub(super) fn read_name_identity<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
    budget: &CaptureBudget,
) -> crate::Result<Option<PythonString>> {
    if !is_unicode(handle, offsets, addr)? {
        return Ok(None);
    }
    let name = read_py_unicode_preview(handle, offsets, addr, usize::MAX, budget)?;
    if name.omitted.is_some() {
        return Err(crate::Error::InvalidData(
            "incomplete Python name identity".into(),
        ));
    }
    Ok(Some(name.value))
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

/// The managed dictionary of the static root object type is not necessarily in
/// tp_dict. Its only data descriptor is __class__. Other static bases remain
/// unavailable until their interpreter-owned dictionaries can be observed.
pub(super) fn is_static_object_base<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    type_addr: RemoteAddress,
    budget: &CaptureBudget,
) -> crate::Result<bool> {
    let info = TypeInfo::read_type(handle, offsets, type_addr)?;
    if info.flags & PY_TPFLAGS_HEAPTYPE != 0
        || usize::try_from(info.basicsize).ok() != Some(offsets.pyobject.size.as_usize())
        || !read_type_ptr_field(handle, type_addr, type_object_layout(offsets).tp_base)?.is_null()
    {
        return Ok(false);
    }
    let name = read_type_name(handle, offsets, type_addr, 6, budget)?;
    Ok(name.omitted == MissingData::None && name.value == b"object")
}

pub(super) fn type_module_has_prefix<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    type_addr: RemoteAddress,
    module_prefix: &str,
    budget: &CaptureBudget,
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
        let Some(item) = cursor.next(handle, budget)? else {
            break;
        };
        let ChildAddresses::KeyValue {
            key: name_addr,
            value: value_addr,
        } = item
        else {
            continue;
        };
        let Ok(Some(name)) = read_name_identity(handle, offsets, name_addr, budget) else {
            continue;
        };
        if !name.equals_str("__module__") {
            continue;
        }
        if !is_unicode(handle, offsets, value_addr)? {
            return Ok(false);
        }
        return Ok(read_py_unicode_preview(
            handle,
            offsets,
            value_addr,
            module_prefix_read_chars(module_prefix),
            budget,
        )
        .is_ok_and(|module| module_has_prefix(&module, module_prefix)));
    }

    Ok(false)
}

fn module_prefix_read_chars(module_prefix: &str) -> usize {
    module_prefix.len().saturating_add(MODULE_PREFIX_READ_AHEAD)
}

fn module_has_prefix(module: &CapturedPart<PythonString>, module_prefix: &str) -> bool {
    let points = module.value.codepoints();
    let prefix_len = module_prefix.chars().count();
    points
        .iter()
        .copied()
        .take(prefix_len)
        .eq(module_prefix.chars().map(u32::from))
        && (points.get(prefix_len) == Some(&u32::from('.'))
            || (points.len() == prefix_len && module.omitted == MissingData::None))
}

pub(super) fn type_is_data_descriptor<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    type_addr: RemoteAddress,
) -> crate::Result<bool> {
    let layout = type_object_layout(offsets);
    let get = read_type_ptr_field(handle, type_addr, layout.tp_descr_get)?;
    let set = read_type_ptr_field(handle, type_addr, layout.tp_descr_set)?;
    Ok(!get.is_null() && !set.is_null())
}

pub(super) fn read_type_mro<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    type_addr: RemoteAddress,
    budget: &CaptureBudget,
) -> crate::Result<CapturedPart<Vec<RemoteAddress>>> {
    // Null, empty, and all-null MROs fall back to the type itself. The fixed cap
    // prevents a corrupt tuple length from causing an unbounded read.
    let layout = type_object_layout(offsets);
    let mro_addr = read_type_ptr_field(handle, type_addr, layout.tp_mro)?;
    if !budget.reserve_storage(PTR_BYTES) {
        return Err(crate::Error::InvalidData(
            "MRO storage budget exhausted".into(),
        ));
    }
    if mro_addr.is_null() {
        return Ok(CapturedPart::partial(
            vec![type_addr],
            MissingData::Unverified(StopReason::InvalidData),
        ));
    }

    let total = read_tuple_len(handle, offsets, mro_addr)?;
    let len = total.min(MAX_MRO_ENTRIES);
    if len == 0 {
        return Ok(CapturedPart::partial(
            vec![type_addr],
            MissingData::Unverified(StopReason::InvalidData),
        ));
    }

    let mut out = read_tuple_items(handle, offsets, mro_addr, len, budget)?;
    let invalid = out.iter().any(|item| item.is_null()) || out.first() != Some(&type_addr);
    out.retain(|item| !item.is_null());
    if out.is_empty() {
        out.push(type_addr);
    }
    let omitted = if invalid {
        MissingData::Unverified(StopReason::InvalidData)
    } else {
        MissingData::build(total, len)
    };
    Ok(CapturedPart::partial(out, omitted))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects::capture::CaptureLimits;
    use chronon_test_support::MockProcess;

    fn budget() -> CaptureBudget {
        CaptureBudget::new(CaptureLimits {
            work: 4096,
            storage: 4096,
            occurrences: 16,
        })
    }

    #[test]
    fn module_prefix_matches_exact_or_dotted_child_only() {
        assert!(module_has_prefix(
            &CapturedPart::complete("pathlib".into()),
            "pathlib"
        ));
        assert!(module_has_prefix(
            &CapturedPart::complete("pathlib._local".into()),
            "pathlib"
        ));
        assert!(!module_has_prefix(
            &CapturedPart::complete("pathlib2".into()),
            "pathlib"
        ));
    }

    #[test]
    fn module_prefix_requires_complete_exact_match_or_observed_dot() {
        assert!(!module_has_prefix(
            &CapturedPart::partial("pathlib".into(), MissingData::Unknown),
            "pathlib"
        ));
        assert!(module_has_prefix(
            &CapturedPart::partial("pathlib.".into(), MissingData::Unknown),
            "pathlib"
        ));
    }

    #[test]
    fn c_name_probe_distinguishes_exact_end_more_and_unreadable_tail() {
        for (data, expected) in [
            (b"name\0".as_slice(), MissingData::None),
            (b"names".as_slice(), MissingData::Unknown),
            (
                b"name".as_slice(),
                MissingData::Unverified(StopReason::ReadError),
            ),
        ] {
            let memory = MockProcess::new(0);
            memory.set_memory(0x1000, data);
            let name = read_c_string(&memory, RemoteAddress::new(0x1000), 4, &budget()).unwrap();
            assert_eq!(name.value, b"name");
            assert_eq!(name.omitted, expected);
        }
    }

    #[test]
    fn c_names_preserve_non_utf8_bytes_and_zero_cap_uses_a_probe() {
        let memory = MockProcess::new(0);
        memory.set_memory(0x1000, &[0xff, 0]);
        assert_eq!(
            read_c_string(&memory, RemoteAddress::new(0x1000), 1, &budget())
                .unwrap()
                .value,
            [0xff]
        );
        let name = read_c_string(&memory, RemoteAddress::new(0x1000), 0, &budget()).unwrap();
        assert!(name.value.is_empty());
        assert_eq!(name.omitted, MissingData::Unknown);
        memory.set_memory(0x1000, &[0]);
        assert_eq!(
            read_c_string(&memory, RemoteAddress::new(0x1000), 0, &budget())
                .unwrap()
                .omitted,
            MissingData::None
        );
    }
}
