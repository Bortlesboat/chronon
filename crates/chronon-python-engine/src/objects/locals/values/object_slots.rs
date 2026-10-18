//! Resolve class lookup before reading supported member values.

use super::{
    dict::DictCursor,
    type_object::{
        is_static_object_base, read_name_identity, read_object_type_addr, read_type_dict,
        read_type_mro, read_type_name, type_is_data_descriptor, TypeInfo,
    },
};
use crate::buffer::{get_member_i32, get_member_isize, get_member_usize};
use crate::objects::capture::{
    reserve_hash_entries, reserve_hash_set_entries, CaptureBudget, ChildAddresses, ChildReader,
};
use crate::objects::locals::layout::{
    member_def_is_absolute_object_slot, member_def_layout, member_descriptor_layout,
};
use crate::offsets::{PyDebugOffsets, PY_TPFLAGS_HEAPTYPE};
use crate::preview::{CapturedPart, MissingData, PythonString, StopReason};
use chronon_process::{ProcessMemory, RemoteAddress};
use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};
use std::sync::Arc;

// Class lookup establishes attribute precedence, independently of display limits.
pub(super) const MAX_FUNCTIONAL_CANDIDATES: usize = 512;

/// A data descriptor blocks instance storage even when its value is unavailable.
#[derive(Clone, Copy)]
pub(super) enum SlotValue {
    /// The first class binding does not take precedence over instance storage.
    Ordinary,
    Present(RemoteAddress),
    Unbound,
    /// A known computed descriptor is outside the stored-field preview.
    Unsupported,
    Unavailable(StopReason),
}

pub(super) struct SlotAttr {
    pub(super) name: PythonString,
    pub(super) value: SlotValue,
}

#[derive(Clone)]
pub(super) struct SlotAttrRead {
    pub(super) attrs: Arc<[SlotAttr]>,
    /// Incomplete lookup cannot establish that an instance value is unshadowed.
    pub(super) coverage: MissingData,
}

#[derive(Clone, Copy)]
pub(super) struct SlotReadLimits {
    pub(super) candidates: usize,
}

#[derive(Default)]
pub(super) struct DescriptorTypeCache {
    type_addr: HashMap<RemoteAddress, Option<RemoteAddress>>,
    info: HashMap<RemoteAddress, DescriptorTypeInfo>,
}

#[derive(Clone, Copy)]
enum DescriptorTypeInfo {
    Ordinary,
    Member,
    Unsupported,
    Unavailable(StopReason),
}

fn stopped(budget: &CaptureBudget) -> MissingData {
    MissingData::Unverified(budget.take_denial().unwrap_or(StopReason::ReadError))
}

fn push_attr(
    attrs: &mut Vec<SlotAttr>,
    attr: SlotAttr,
    budget: &CaptureBudget,
) -> crate::Result<()> {
    if attrs.len() == attrs.capacity() {
        let capacity = attrs.capacity().saturating_mul(2).max(4);
        let bytes = capacity.saturating_mul(std::mem::size_of::<SlotAttr>());
        if !budget.reserve_storage(bytes) {
            return Err(crate::Error::InvalidData(
                "slot result storage budget exhausted".into(),
            ));
        }
        attrs
            .try_reserve_exact(capacity - attrs.len())
            .map_err(|_| crate::Error::InvalidData("slot result allocation failed".into()))?;
    }
    attrs.push(attr);
    Ok(())
}

/// Keep the first class binding for every complete name in MRO order. Ordinary
/// bindings hide base descriptors. Only the selected data descriptor can hide
/// instance storage, regardless of whether its getter can be decoded here.
pub(super) fn read_slot_attrs<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    obj_addr: RemoteAddress,
    type_info: TypeInfo,
    descriptor_cache: &mut DescriptorTypeCache,
    limits: SlotReadLimits,
    budget: &CaptureBudget,
) -> crate::Result<SlotAttrRead> {
    let ancestry = read_type_mro(handle, offsets, type_info.addr, budget)?;
    let mut coverage = match ancestry.omitted {
        MissingData::None => MissingData::None,
        MissingData::Unverified(reason) => MissingData::Unverified(reason),
        _ => MissingData::Unverified(StopReason::ScanLimit),
    };
    let mut seen = HashSet::default();
    let mut attrs = Vec::new();
    let mut scanned = 0usize;
    'classes: for &class_addr in &ancestry.value {
        let dict_addr = match read_type_dict(handle, offsets, class_addr) {
            Ok(addr) => addr,
            Err(_) => {
                coverage = stopped(budget);
                break;
            }
        };
        if dict_addr.is_null() {
            if is_static_object_base(handle, offsets, class_addr, budget)? {
                if !budget.reserve_storage(PythonString::allocation_bytes(9)) {
                    coverage = stopped(budget);
                    break;
                }
                let name = PythonString::from("__class__");
                if !seen.contains(&name) {
                    push_attr(
                        &mut attrs,
                        SlotAttr {
                            name,
                            value: SlotValue::Unsupported,
                        },
                        budget,
                    )?;
                }
                continue;
            }
            coverage = MissingData::Unverified(StopReason::InvalidData);
            break;
        }
        let mut cursor = match DictCursor::new(handle, offsets, dict_addr) {
            Ok(cursor) => cursor.with_scan_limit(limits.candidates.saturating_sub(scanned)),
            Err(_) => {
                coverage = stopped(budget);
                break;
            }
        };
        loop {
            let item = match cursor.next(handle, budget) {
                Ok(Some(item)) => item,
                Ok(None) => break,
                Err(_) => {
                    coverage = stopped(budget);
                    break 'classes;
                }
            };
            let ChildAddresses::KeyValue { key, value } = item else {
                continue;
            };
            let name = match read_name_identity(handle, offsets, key, budget) {
                Ok(Some(name)) => name,
                Ok(None) => continue,
                Err(_) => {
                    coverage = stopped(budget);
                    break 'classes;
                }
            };
            if seen.contains(&name) {
                continue;
            }
            if let Err(reason) = reserve_hash_set_entries(&mut seen, 1, budget) {
                coverage = MissingData::Unverified(reason);
                break 'classes;
            }
            let descriptor = match descriptor_info(handle, offsets, value, descriptor_cache, budget)
            {
                Ok(info) => info,
                Err(_) => {
                    coverage = stopped(budget);
                    break 'classes;
                }
            };
            seen.insert(name.clone());
            let value = match descriptor {
                DescriptorTypeInfo::Ordinary => SlotValue::Ordinary,
                DescriptorTypeInfo::Unsupported => SlotValue::Unsupported,
                DescriptorTypeInfo::Unavailable(reason) => SlotValue::Unavailable(reason),
                DescriptorTypeInfo::Member => match read_slot_value(
                    handle,
                    offsets,
                    obj_addr,
                    type_info,
                    &ancestry.value,
                    value,
                ) {
                    Ok(value) => value,
                    Err(_) => SlotValue::Unavailable(
                        budget.take_denial().unwrap_or(StopReason::ReadError),
                    ),
                },
            };
            if push_attr(&mut attrs, SlotAttr { name, value }, budget).is_err() {
                coverage = stopped(budget);
                break 'classes;
            }
        }
        scanned = scanned.saturating_add(cursor.scanned());
        if cursor.coverage().is_some() {
            coverage = cursor.coverage();
            break;
        }
    }
    let arc_bytes = attrs
        .len()
        .saturating_mul(std::mem::size_of::<SlotAttr>())
        .saturating_add(2 * std::mem::size_of::<usize>());
    if !budget.reserve_storage(arc_bytes) {
        return Err(crate::Error::InvalidData(
            "slot result storage budget exhausted".into(),
        ));
    }
    Ok(SlotAttrRead {
        attrs: attrs.into(),
        coverage,
    })
}

pub(super) fn read_slot_values_by_names<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    obj_addr: RemoteAddress,
    target_names: &[&str],
    budget: &CaptureBudget,
) -> crate::Result<CapturedPart<Vec<Option<RemoteAddress>>>> {
    if !budget.reserve_storage(
        target_names
            .len()
            .saturating_mul(std::mem::size_of::<Option<RemoteAddress>>()),
    ) {
        return Err(crate::Error::InvalidData(
            "selected slot storage budget exhausted".into(),
        ));
    }
    let mut values = vec![None; target_names.len()];
    let Some(info) = TypeInfo::read(handle, offsets, obj_addr)? else {
        return Ok(CapturedPart::partial(
            values,
            MissingData::Unverified(StopReason::InvalidData),
        ));
    };
    let slots = read_slot_attrs(
        handle,
        offsets,
        obj_addr,
        info,
        &mut DescriptorTypeCache::default(),
        SlotReadLimits {
            candidates: MAX_FUNCTIONAL_CANDIDATES,
        },
        budget,
    )?;
    let mut coverage = slots.coverage;
    for attr in slots.attrs.iter() {
        if let Some(index) = target_names
            .iter()
            .position(|name| attr.name.equals_str(name))
        {
            match attr.value {
                SlotValue::Present(addr) => values[index] = Some(addr),
                SlotValue::Ordinary | SlotValue::Unbound => {}
                SlotValue::Unsupported => {
                    if !matches!(coverage, MissingData::Unverified(_)) {
                        coverage = MissingData::Unverified(StopReason::InvalidData);
                    }
                }
                SlotValue::Unavailable(reason) => coverage = MissingData::Unverified(reason),
            }
        }
    }
    Ok(CapturedPart::partial(values, coverage))
}

fn read_slot_value<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    obj_addr: RemoteAddress,
    type_info: TypeInfo,
    ancestry: &[RemoteAddress],
    descriptor: RemoteAddress,
) -> crate::Result<SlotValue> {
    let layout = member_descriptor_layout(offsets);
    let data = handle.read_memory(descriptor, layout.size)?;
    let owner = RemoteAddress::new(get_member_usize(&data, layout.d_type)?);
    if owner.is_null() || !ancestry.contains(&owner) {
        return Ok(SlotValue::Unavailable(StopReason::InvalidData));
    }
    let member_addr = RemoteAddress::new(get_member_usize(&data, layout.d_member)?);
    if member_addr.is_null() {
        return Ok(SlotValue::Unavailable(StopReason::InvalidData));
    }
    let layout = member_def_layout();
    let member = handle.read_memory(member_addr, layout.size)?;
    let kind = get_member_i32(&member, layout.typ)?;
    let flags = get_member_i32(&member, layout.flags)?;
    let offset = get_member_isize(&member, layout.offset)?;
    if !member_def_is_absolute_object_slot(kind, flags, offset)
        || offset.unsigned_abs() < offsets.pyobject.size.as_usize()
        || !type_info.contains_pointer_slot(offset.unsigned_abs())
    {
        return Ok(SlotValue::Unavailable(StopReason::InvalidData));
    }
    let value = handle.read_ptr(crate::types::checked_remote_add(
        obj_addr,
        offset.unsigned_abs(),
    )?)?;
    if value.is_null() {
        Ok(SlotValue::Unbound)
    } else if value.is_aligned_for::<usize>() {
        Ok(SlotValue::Present(value))
    } else {
        Ok(SlotValue::Unavailable(StopReason::InvalidData))
    }
}

fn descriptor_info<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    descriptor: RemoteAddress,
    cache: &mut DescriptorTypeCache,
    budget: &CaptureBudget,
) -> crate::Result<DescriptorTypeInfo> {
    let type_addr = if let Some(addr) = cache.type_addr.get(&descriptor) {
        *addr
    } else {
        let addr = read_object_type_addr(handle, offsets, descriptor)?;
        reserve_hash_entries(&mut cache.type_addr, 1, budget).map_err(|_| {
            crate::Error::InvalidData("descriptor cache storage budget exhausted".into())
        })?;
        cache.type_addr.insert(descriptor, addr);
        addr
    };
    let type_addr =
        type_addr.ok_or_else(|| crate::Error::InvalidData("descriptor has no type".into()))?;
    if let Some(info) = cache.info.get(&type_addr) {
        return Ok(*info);
    }
    let info = if type_is_data_descriptor(handle, offsets, type_addr)? {
        let info = TypeInfo::read_type(handle, offsets, type_addr)?;
        let name = read_type_name(handle, offsets, type_addr, 128, budget)?;
        match name.omitted {
            MissingData::Unverified(reason) => DescriptorTypeInfo::Unavailable(reason),
            MissingData::Unknown | MissingData::Count(_) => {
                DescriptorTypeInfo::Unavailable(StopReason::ScanLimit)
            }
            MissingData::None if name.value != b"member_descriptor" => {
                DescriptorTypeInfo::Unsupported
            }
            MissingData::None
                if info.flags & PY_TPFLAGS_HEAPTYPE == 0
                    && info.contains_pointer_slot(member_descriptor_layout(offsets).d_member) =>
            {
                DescriptorTypeInfo::Member
            }
            MissingData::None => DescriptorTypeInfo::Unavailable(StopReason::InvalidData),
        }
    } else {
        DescriptorTypeInfo::Ordinary
    };
    reserve_hash_entries(&mut cache.info, 1, budget).map_err(|_| {
        crate::Error::InvalidData("descriptor facts storage budget exhausted".into())
    })?;
    cache.info.insert(type_addr, info);
    Ok(info)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects::capture::CaptureLimits;
    use crate::objects::locals::layout::{dict_entry_layout, dict_keys_layout, type_object_layout};
    use crate::objects::locals::values::object::{
        ObjectAttrCache, ObjectAttrCursor, ObjectAttrLimits,
    };
    use crate::objects::locals::values::LocalRenderMode;
    use crate::offsets::{RemoteStructSize, PY_TPFLAGS_UNICODE_SUBCLASS};
    use chronon_process::StructOffset;
    use chronon_test_support::MockProcess;

    struct Fixture {
        memory: MockProcess,
        offsets: PyDebugOffsets,
        next: usize,
        unicode_type: RemoteAddress,
        ordinary_type: RemoteAddress,
        member_type: RemoteAddress,
    }

    fn budget() -> CaptureBudget {
        CaptureBudget::new(CaptureLimits {
            work: 1 << 20,
            storage: 1 << 22,
            occurrences: 256,
        })
    }

    impl Fixture {
        fn new() -> Self {
            let mut offsets = crate::offsets::test_offsets();
            offsets.pyobject.size = RemoteStructSize::try_new(16).unwrap();
            offsets.pyobject.ob_type = StructOffset::new(8);
            offsets.type_object.tp_name = StructOffset::new(24);
            offsets.type_object.tp_flags = StructOffset::new(168);
            offsets.tuple_object.size = RemoteStructSize::try_new(24).unwrap();
            offsets.tuple_object.ob_size = StructOffset::new(16);
            offsets.tuple_object.ob_item = StructOffset::new(24);
            offsets.list_object.size = RemoteStructSize::try_new(40).unwrap();
            offsets.list_object.ob_size = StructOffset::new(16);
            offsets.list_object.ob_item = StructOffset::new(24);
            offsets.dict_object.size = RemoteStructSize::try_new(48).unwrap();
            offsets.dict_object.ma_keys = StructOffset::new(32);
            offsets.dict_object.ma_values = StructOffset::new(40);
            offsets.unicode_object.size = RemoteStructSize::try_new(64).unwrap();
            offsets.unicode_object.length = StructOffset::new(16);
            offsets.unicode_object.state = StructOffset::new(32);
            offsets.unicode_object.asciiobject_size = StructOffset::new(40);
            let mut fixture = Self {
                memory: MockProcess::new(0),
                offsets,
                next: 0x1000,
                unicode_type: RemoteAddress::NULL,
                ordinary_type: RemoteAddress::NULL,
                member_type: RemoteAddress::NULL,
            };
            fixture.unicode_type = fixture.typ("str", PY_TPFLAGS_UNICODE_SUBCLASS, false, false);
            fixture.ordinary_type = fixture.typ("int", 0, false, false);
            fixture.member_type = fixture.typ("member_descriptor", 0, true, true);
            fixture
        }

        fn alloc(&mut self, data: Vec<u8>) -> RemoteAddress {
            let addr = RemoteAddress::new(self.next);
            self.next += ((data.len() + 0xfff) & !0xfff).max(0x1000);
            self.memory.set_memory(addr.as_usize(), &data);
            addr
        }

        fn word(&self, addr: RemoteAddress, offset: usize, value: usize) {
            self.memory
                .write(addr.checked_add(offset).unwrap(), &value.to_ne_bytes())
                .unwrap();
        }

        fn typ(&mut self, name: &str, flags: u64, get: bool, set: bool) -> RemoteAddress {
            let name = self.alloc([name.as_bytes(), &[0]].concat());
            let typ = self.alloc(vec![0; 512]);
            let layout = type_object_layout(&self.offsets);
            self.word(typ, layout.tp_name, name.as_usize());
            self.word(typ, layout.tp_basicsize, 64);
            self.word(typ, layout.tp_flags, flags as usize);
            self.word(typ, layout.tp_descr_get, usize::from(get));
            self.word(typ, layout.tp_descr_set, usize::from(set));
            typ
        }

        fn object(&mut self, typ: RemoteAddress) -> RemoteAddress {
            let object = self.alloc(vec![0; 64]);
            self.word(object, 8, typ.as_usize());
            object
        }

        fn text(&mut self, value: &str) -> RemoteAddress {
            assert!(value.is_ascii());
            let mut data = vec![0; (40 + value.len()).max(64)];
            data[8..16].copy_from_slice(&self.unicode_type.as_usize().to_ne_bytes());
            data[16..24].copy_from_slice(&value.len().to_ne_bytes());
            data[32..36].copy_from_slice(&((1u32 << 2) | (1 << 5) | (1 << 6)).to_ne_bytes());
            data[40..40 + value.len()].copy_from_slice(value.as_bytes());
            self.alloc(data)
        }

        fn dictionary(&mut self, entries: &[(RemoteAddress, RemoteAddress)]) -> RemoteAddress {
            let layout = dict_keys_layout(&self.offsets);
            let entry_layout = dict_entry_layout(1);
            let start = layout.dk_indices + 1;
            let mut data = vec![0; start + entries.len() * entry_layout.size];
            data[layout.dk_kind] = 1;
            data[layout.dk_nentries..layout.dk_nentries + 8]
                .copy_from_slice(&entries.len().to_ne_bytes());
            for (index, (key, value)) in entries.iter().enumerate() {
                let start = start + index * entry_layout.size;
                data[start + entry_layout.key..start + entry_layout.key + 8]
                    .copy_from_slice(&key.as_usize().to_ne_bytes());
                data[start + entry_layout.value..start + entry_layout.value + 8]
                    .copy_from_slice(&value.as_usize().to_ne_bytes());
            }
            let keys = self.alloc(data);
            let dict = self.alloc(vec![0; 48]);
            self.word(dict, 16, entries.len());
            self.word(dict, 32, keys.as_usize());
            dict
        }

        fn bindings(&mut self, typ: RemoteAddress, entries: &[(RemoteAddress, RemoteAddress)]) {
            let dict = self.dictionary(entries);
            self.word(
                typ,
                type_object_layout(&self.offsets).tp_dict,
                dict.as_usize(),
            );
        }

        fn mro(&mut self, typ: RemoteAddress, ancestors: &[RemoteAddress]) {
            let mut data = vec![0; 24 + ancestors.len() * 8];
            data[16..24].copy_from_slice(&ancestors.len().to_ne_bytes());
            for (index, ancestor) in ancestors.iter().enumerate() {
                data[24 + index * 8..32 + index * 8]
                    .copy_from_slice(&ancestor.as_usize().to_ne_bytes());
            }
            let tuple = self.alloc(data);
            self.word(
                typ,
                type_object_layout(&self.offsets).tp_mro,
                tuple.as_usize(),
            );
        }

        fn member(&mut self, owner: RemoteAddress, offset: usize) -> RemoteAddress {
            let layout = member_def_layout();
            let mut data = vec![0; layout.size];
            data[layout.typ..layout.typ + 4].copy_from_slice(&16i32.to_ne_bytes());
            data[layout.offset..layout.offset + 8].copy_from_slice(&offset.to_ne_bytes());
            let definition = self.alloc(data);
            let descriptor = self.object(self.member_type);
            let layout = member_descriptor_layout(&self.offsets);
            self.word(descriptor, layout.d_type, owner.as_usize());
            self.word(descriptor, layout.d_member, definition.as_usize());
            descriptor
        }

        fn slots(&self, object: RemoteAddress, candidates: usize) -> SlotAttrRead {
            let info = TypeInfo::read(&self.memory, &self.offsets, object)
                .unwrap()
                .unwrap();
            read_slot_attrs(
                &self.memory,
                &self.offsets,
                object,
                info,
                &mut DescriptorTypeCache::default(),
                SlotReadLimits { candidates },
                &budget(),
            )
            .unwrap()
        }

        fn attrs(
            &self,
            object: RemoteAddress,
            visible: usize,
            name_chars: usize,
        ) -> (
            Vec<(CapturedPart<PythonString>, RemoteAddress)>,
            MissingData,
        ) {
            self.attrs_with_limits(
                object,
                ObjectAttrLimits::new(visible, 1024, name_chars),
                LocalRenderMode::Normal,
            )
        }

        fn attrs_with_limits(
            &self,
            object: RemoteAddress,
            limits: ObjectAttrLimits,
            mode: LocalRenderMode,
        ) -> (
            Vec<(CapturedPart<PythonString>, RemoteAddress)>,
            MissingData,
        ) {
            let info = TypeInfo::read(&self.memory, &self.offsets, object)
                .unwrap()
                .unwrap();
            let mut descriptors = DescriptorTypeCache::default();
            let mut cache = ObjectAttrCache::new(&mut descriptors);
            let budget = budget();
            let Some(mut cursor) = ObjectAttrCursor::new(
                &self.memory,
                &self.offsets,
                object,
                info,
                &mut cache,
                mode,
                limits,
                &budget,
            )
            .unwrap() else {
                return (Vec::new(), MissingData::None);
            };
            let mut output = Vec::new();
            while let Some(item) = cursor.next(&self.memory, &budget).unwrap() {
                let ChildAddresses::Attribute { label, value } = item else {
                    panic!("attribute edge expected")
                };
                output.push((label, value));
            }
            (
                output,
                <ObjectAttrCursor as ChildReader<MockProcess>>::completion(&cursor),
            )
        }
    }

    #[test]
    fn class_lookup_does_not_use_the_display_candidate_limit() {
        let mut f = Fixture::new();
        let typ = f.typ("Owner", PY_TPFLAGS_HEAPTYPE, false, false);
        let ordinary = f.object(f.ordinary_type);
        let entries: Vec<_> = (0..48)
            .map(|index| (f.text(&format!("method_{index}")), ordinary))
            .collect();
        f.bindings(typ, &entries);
        f.mro(typ, &[typ]);
        let object = f.object(typ);
        let name = f.text("stored_value");
        let value = RemoteAddress::new(0xcafe0);
        let dict = f.dictionary(&[(name, value)]);
        f.word(typ, type_object_layout(&f.offsets).tp_dictoffset, 32);
        f.word(object, 32, dict.as_usize());

        for display_candidates in [16, 40] {
            let (attrs, completion) = f.attrs_with_limits(
                object,
                ObjectAttrLimits::new(8, display_candidates, 128),
                LocalRenderMode::Normal,
            );
            assert_eq!(attrs.len(), 1);
            assert!(attrs[0].0.value.equals_str("stored_value"));
            assert_eq!(attrs[0].1, value);
            assert_eq!(completion, MissingData::None);
        }
    }

    #[test]
    fn fixed_class_lookup_limit_keeps_unproven_instance_values_hidden() {
        let mut f = Fixture::new();
        let typ = f.typ("Owner", PY_TPFLAGS_HEAPTYPE, false, false);
        let ordinary = f.object(f.ordinary_type);
        let entries: Vec<_> = (0..=MAX_FUNCTIONAL_CANDIDATES)
            .map(|index| (f.text(&format!("method_{index}")), ordinary))
            .collect();
        f.mro(typ, &[typ]);
        let object = f.object(typ);
        let name = f.text("stored_value");
        let dict = f.dictionary(&[(name, RemoteAddress::new(0xcafe0))]);
        f.word(typ, type_object_layout(&f.offsets).tp_dictoffset, 32);
        f.word(object, 32, dict.as_usize());

        f.bindings(typ, &entries[..MAX_FUNCTIONAL_CANDIDATES]);
        let (attrs, completion) = f.attrs(object, 8, 128);
        assert_eq!(attrs.len(), 1);
        assert_eq!(completion, MissingData::None);

        f.bindings(typ, &entries);
        let (attrs, completion) = f.attrs(object, 8, 128);
        assert!(attrs.is_empty());
        assert_eq!(completion, MissingData::Unverified(StopReason::ScanLimit));
    }

    #[test]
    fn first_ordinary_binding_hides_a_base_slot_and_permits_instance_storage() {
        let mut f = Fixture::new();
        let derived = f.typ("Derived", PY_TPFLAGS_HEAPTYPE, false, false);
        let base = f.typ("Base", PY_TPFLAGS_HEAPTYPE, false, false);
        let name = f.text("x");
        let ordinary = f.object(f.ordinary_type);
        let descriptor = f.member(base, 24);
        f.bindings(derived, &[(name, ordinary)]);
        f.bindings(base, &[(name, descriptor)]);
        f.mro(derived, &[derived, base]);
        let object = f.object(derived);
        f.word(object, 24, 0xbad0);
        let dict = f.dictionary(&[(name, RemoteAddress::new(0xcafe0))]);
        f.word(derived, type_object_layout(&f.offsets).tp_dictoffset, 32);
        f.word(object, 32, dict.as_usize());
        let slots = f.slots(object, 100);
        assert_eq!(slots.attrs.len(), 1);
        assert!(matches!(slots.attrs[0].value, SlotValue::Ordinary));
        let (attrs, completion) = f.attrs(object, 8, 128);
        assert_eq!(attrs.len(), 1);
        assert_eq!(attrs[0].1.as_usize(), 0xcafe0);
        assert_eq!(completion, MissingData::None);
    }

    #[test]
    fn foreign_member_owner_is_unavailable_but_an_ancestral_alias_is_valid() {
        let mut f = Fixture::new();
        let owner = f.typ("Owner", PY_TPFLAGS_HEAPTYPE, false, false);
        let unrelated = f.typ("Other", PY_TPFLAGS_HEAPTYPE, false, false);
        let name = f.text("alias");
        let descriptor = f.member(owner, 24);
        f.bindings(unrelated, &[(name, descriptor)]);
        f.bindings(owner, &[]);
        let object = f.object(unrelated);
        f.word(object, 24, 0xface0);
        f.mro(unrelated, &[unrelated]);
        assert!(matches!(
            f.slots(object, 100).attrs[0].value,
            SlotValue::Unavailable(StopReason::InvalidData)
        ));
        f.mro(unrelated, &[unrelated, owner]);
        assert!(
            matches!(f.slots(object, 100).attrs[0].value, SlotValue::Present(addr) if addr.as_usize() == 0xface0)
        );
    }

    #[test]
    fn computed_and_unbound_data_descriptors_block_instance_values() {
        for computed in [false, true] {
            let mut f = Fixture::new();
            let typ = f.typ("Owner", PY_TPFLAGS_HEAPTYPE, false, false);
            let name = f.text("x");
            let descriptor = if computed {
                let property = f.typ("property", 0, true, true);
                f.object(property)
            } else {
                f.member(typ, 24)
            };
            f.bindings(typ, &[(name, descriptor)]);
            f.mro(typ, &[typ]);
            let object = f.object(typ);
            let dict = f.dictionary(&[(name, RemoteAddress::new(0xbad0))]);
            f.word(typ, type_object_layout(&f.offsets).tp_dictoffset, 32);
            f.word(object, 32, dict.as_usize());
            let (attrs, completion) = f.attrs(object, 8, 128);
            assert!(attrs.is_empty());
            assert_eq!(completion, MissingData::None);
            if computed {
                let selected =
                    read_slot_values_by_names(&f.memory, &f.offsets, object, &["x"], &budget())
                        .unwrap();
                assert_eq!(selected.value, vec![None]);
                assert_eq!(
                    selected.omitted,
                    MissingData::Unverified(StopReason::InvalidData)
                );
            }
        }
    }

    #[test]
    fn unreadable_member_still_blocks_instance_storage_and_marks_incomplete() {
        let mut f = Fixture::new();
        let typ = f.typ("Owner", PY_TPFLAGS_HEAPTYPE, false, false);
        let name = f.text("x");
        let descriptor = f.member(typ, 24);
        f.word(
            descriptor,
            member_descriptor_layout(&f.offsets).d_member,
            0xdead0,
        );
        f.bindings(typ, &[(name, descriptor)]);
        f.mro(typ, &[typ]);
        let object = f.object(typ);
        let dict = f.dictionary(&[(name, RemoteAddress::new(0xbad0))]);
        f.word(typ, type_object_layout(&f.offsets).tp_dictoffset, 32);
        f.word(object, 32, dict.as_usize());
        let (attrs, completion) = f.attrs(object, 8, 128);
        assert!(attrs.is_empty());
        assert_eq!(completion, MissingData::Unverified(StopReason::ReadError));
    }

    #[test]
    fn incomplete_descriptor_identity_does_not_become_unsupported() {
        for (bytes, reason) in [
            (vec![b'p'; 129], StopReason::ScanLimit),
            (b"property".to_vec(), StopReason::ReadError),
        ] {
            let mut f = Fixture::new();
            let typ = f.typ("Owner", PY_TPFLAGS_HEAPTYPE, false, false);
            let descriptor_type = f.typ("property", 0, true, true);
            let name_bytes = f.alloc(bytes);
            f.word(
                descriptor_type,
                type_object_layout(&f.offsets).tp_name,
                name_bytes.as_usize(),
            );
            let descriptor = f.object(descriptor_type);
            let name = f.text("x");
            f.bindings(typ, &[(name, descriptor)]);
            f.mro(typ, &[typ]);
            let object = f.object(typ);
            let (attrs, completion) = f.attrs(object, 8, 128);
            assert!(attrs.is_empty());
            assert_eq!(completion, MissingData::Unverified(reason));
        }
    }

    #[test]
    fn setter_without_getter_does_not_block_instance_storage() {
        let mut f = Fixture::new();
        let typ = f.typ("Owner", PY_TPFLAGS_HEAPTYPE, false, false);
        let setter = f.typ("SetOnly", PY_TPFLAGS_HEAPTYPE, false, true);
        let name = f.text("x");
        let descriptor = f.object(setter);
        f.bindings(typ, &[(name, descriptor)]);
        f.mro(typ, &[typ]);
        let object = f.object(typ);
        assert!(matches!(
            f.slots(object, 100).attrs[0].value,
            SlotValue::Ordinary
        ));
    }

    #[test]
    fn full_names_remain_distinct_after_display_truncation() {
        let mut f = Fixture::new();
        let typ = f.typ("Owner", PY_TPFLAGS_HEAPTYPE, false, false);
        let left = f.text(&format!("{}a", "x".repeat(256)));
        let right = f.text(&format!("{}b", "x".repeat(256)));
        let first = f.member(typ, 24);
        let second = f.member(typ, 32);
        f.bindings(typ, &[(left, first), (right, second)]);
        f.mro(typ, &[typ]);
        let object = f.object(typ);
        f.word(object, 24, 0xa0000);
        f.word(object, 32, 0xb0000);
        let (attrs, completion) = f.attrs(object, 8, 256);
        assert_eq!(attrs.len(), 2);
        assert_eq!(attrs[0].0, attrs[1].0);
        assert_eq!(attrs[0].0.omitted, MissingData::Count(1));
        assert_ne!(attrs[0].1, attrs[1].1);
        assert_eq!(completion, MissingData::None);
    }

    #[test]
    fn exact_output_cap_and_hidden_tail_are_complete() {
        let mut f = Fixture::new();
        let typ = f.typ("Owner", PY_TPFLAGS_HEAPTYPE, false, false);
        let visible = f.text("x");
        let hidden = f.text("__hidden__");
        let first = f.member(typ, 24);
        let second = f.member(typ, 32);
        f.bindings(typ, &[(visible, first), (hidden, second)]);
        f.mro(typ, &[typ]);
        let object = f.object(typ);
        f.word(object, 24, 0xa0000);
        f.word(object, 32, 0xb0000);
        let (attrs, completion) = f.attrs(object, 1, 128);
        assert_eq!(attrs.len(), 1);
        assert_eq!(completion, MissingData::None);
        let extra = f.text("y");
        f.bindings(typ, &[(visible, first), (extra, second)]);
        assert_eq!(f.attrs(object, 1, 128).1, MissingData::Unknown);
        let unavailable = f.text("broken_member");
        let foreign = f.typ("Foreign", PY_TPFLAGS_HEAPTYPE, false, false);
        let broken_member = f.member(foreign, 24);
        f.bindings(
            typ,
            &[
                (unavailable, broken_member),
                (visible, first),
                (extra, second),
            ],
        );
        assert_eq!(
            f.attrs(object, 1, 128).1,
            MissingData::Unverified(StopReason::InvalidData)
        );
    }

    #[test]
    fn nonstring_instance_keys_are_not_decoded_as_attribute_names() {
        let mut f = Fixture::new();
        let typ = f.typ("Owner", PY_TPFLAGS_HEAPTYPE, false, false);
        f.bindings(typ, &[]);
        f.mro(typ, &[typ]);
        let key = f.object(f.ordinary_type);
        let dict = f.dictionary(&[(key, RemoteAddress::new(0xbad0))]);
        let object = f.object(typ);
        f.word(typ, type_object_layout(&f.offsets).tp_dictoffset, 32);
        f.word(object, 32, dict.as_usize());
        let (attrs, completion) = f.attrs(object, 8, 128);
        assert!(attrs.is_empty());
        assert_eq!(completion, MissingData::None);
    }

    #[test]
    fn mro_and_candidate_caps_preserve_uncertain_coverage() {
        let mut f = Fixture::new();
        let mut types = Vec::new();
        for _ in 0..65 {
            let typ = f.typ("Base", PY_TPFLAGS_HEAPTYPE, false, false);
            f.bindings(typ, &[]);
            types.push(typ);
        }
        f.mro(types[0], &types);
        let object = f.object(types[0]);
        assert_eq!(
            f.slots(object, 100).coverage,
            MissingData::Unverified(StopReason::ScanLimit)
        );
        f.mro(types[0], &types[..64]);
        assert_eq!(f.slots(object, 100).coverage, MissingData::None);
        let first = f.text("x");
        let second = f.text("y");
        let value = f.object(f.ordinary_type);
        f.bindings(types[0], &[(first, value), (second, value)]);
        assert_eq!(
            f.slots(object, 1).coverage,
            MissingData::Unverified(StopReason::ScanLimit)
        );
        assert_eq!(f.slots(object, 2).coverage, MissingData::None);
    }
    #[test]
    fn member_descriptor_name_requires_a_supported_layout() {
        for (flags, basicsize) in [(PY_TPFLAGS_HEAPTYPE, 64), (0, 16)] {
            let mut f = Fixture::new();
            let typ = f.typ("Owner", PY_TPFLAGS_HEAPTYPE, false, false);
            let impostor = f.typ("member_descriptor", flags, true, true);
            f.word(
                impostor,
                type_object_layout(&f.offsets).tp_basicsize,
                basicsize,
            );
            let descriptor = f.object(impostor);
            let name = f.text("x");
            f.bindings(typ, &[(name, descriptor)]);
            f.mro(typ, &[typ]);
            let object = f.object(typ);
            assert!(matches!(
                f.slots(object, 100).attrs[0].value,
                SlotValue::Unavailable(StopReason::InvalidData)
            ));
        }
    }

    #[test]
    fn static_object_without_tp_dict_preserves_ordinary_instance_attributes() {
        let mut f = Fixture::new();
        let typ = f.typ("Owner", PY_TPFLAGS_HEAPTYPE, false, false);
        let object_type = f.typ("object", 0, false, false);
        f.word(object_type, type_object_layout(&f.offsets).tp_basicsize, 16);
        f.bindings(typ, &[]);
        f.mro(typ, &[typ, object_type]);
        let object = f.object(typ);
        let name = f.text("x");
        let hidden = f.text("__class__");
        let dict = f.dictionary(&[
            (name, RemoteAddress::new(0xab000)),
            (hidden, RemoteAddress::new(0xbad0)),
        ]);
        f.word(typ, type_object_layout(&f.offsets).tp_dictoffset, 32);
        f.word(object, 32, dict.as_usize());
        for mode in [LocalRenderMode::Normal, LocalRenderMode::Verbose] {
            let (attrs, completion) =
                f.attrs_with_limits(object, ObjectAttrLimits::new(8, 1024, 128), mode);
            assert_eq!(attrs.len(), 1);
            assert!(attrs[0].0.value.equals_str("x"));
            assert_eq!(completion, MissingData::None);
        }
        // An unknown static base cannot establish that the same name is clear.
        f.word(object_type, type_object_layout(&f.offsets).tp_basicsize, 24);
        let (attrs, completion) = f.attrs(object, 8, 128);
        assert!(attrs.is_empty());
        assert_eq!(completion, MissingData::Unverified(StopReason::InvalidData));
    }

    #[test]
    fn nonheap_instances_without_storage_remain_opaque() {
        for name in ["range", "slice"] {
            let mut f = Fixture::new();
            let typ = f.typ(name, 0, false, false);
            let object = f.object(typ);
            // No MRO or type dictionary is available. Opaque capture needs neither.
            let info = TypeInfo::read(&f.memory, &f.offsets, object)
                .unwrap()
                .unwrap();
            let mut descriptors = DescriptorTypeCache::default();
            let mut cache = ObjectAttrCache::new(&mut descriptors);
            assert!(ObjectAttrCursor::new(
                &f.memory,
                &f.offsets,
                object,
                info,
                &mut cache,
                LocalRenderMode::Normal,
                ObjectAttrLimits::new(8, 1024, 128),
                &budget(),
            )
            .unwrap()
            .is_none());
        }
    }
    #[test]
    fn class_namespace_reads_own_entries_without_metaclass_lookup() {
        use crate::offsets::PY_TPFLAGS_TYPE_SUBCLASS;

        for flags in [
            PY_TPFLAGS_TYPE_SUBCLASS,
            PY_TPFLAGS_TYPE_SUBCLASS | PY_TPFLAGS_HEAPTYPE,
        ] {
            let mut f = Fixture::new();
            // Neither metaclass has a readable MRO or dictionary in this fixture.
            let metaclass = f.typ("Meta", flags, false, false);
            let class = f.typ("CustomClass", PY_TPFLAGS_HEAPTYPE, false, false);
            f.word(class, 8, metaclass.as_usize());
            let marker = f.text("marker");
            let module = f.text("__module__");
            let doc = f.text("__doc__");
            let custom = f.text("custom");
            let main = f.text("__main__");
            let documentation = f.text("Class documentation");
            f.bindings(
                class,
                &[(marker, custom), (module, main), (doc, documentation)],
            );

            let (attrs, completion) = f.attrs(class, 3, 128);
            assert_eq!(attrs.len(), 1);
            assert!(attrs[0].0.value.equals_str("marker"));
            assert_eq!(attrs[0].1, custom);
            assert_eq!(completion, MissingData::Unknown);

            let (attrs, completion) = f.attrs_with_limits(
                class,
                ObjectAttrLimits::new(3, 16, 128),
                LocalRenderMode::Verbose,
            );
            assert_eq!(attrs.len(), 3);
            for ((label, value), (name, expected)) in attrs.iter().zip([
                ("marker", custom),
                ("__module__", main),
                ("__doc__", documentation),
            ]) {
                assert!(label.value.equals_str(name));
                assert_eq!(label.omitted, MissingData::None);
                assert_eq!(*value, expected);
            }
            assert_eq!(completion, MissingData::None);

            // Hidden-only namespaces still have stored entries omitted in normal mode.
            f.bindings(class, &[(module, main), (doc, documentation)]);
            let (attrs, completion) = f.attrs(class, 3, 128);
            assert!(attrs.is_empty());
            assert_eq!(completion, MissingData::Unknown);
        }
    }

    #[test]
    fn class_namespace_does_not_apply_metaclass_getters() {
        use crate::offsets::PY_TPFLAGS_TYPE_SUBCLASS;

        let mut f = Fixture::new();
        let metaclass = f.typ(
            "Meta",
            PY_TPFLAGS_TYPE_SUBCLASS | PY_TPFLAGS_HEAPTYPE,
            false,
            false,
        );
        let marker = f.text("marker");
        let property_type = f.typ("property", 0, true, true);
        let getter = f.object(property_type);
        f.bindings(metaclass, &[(marker, getter)]);
        f.mro(metaclass, &[metaclass]);
        let class = f.typ("CustomClass", PY_TPFLAGS_HEAPTYPE, false, false);
        f.word(class, 8, metaclass.as_usize());
        let stored = f.text("stored value");
        f.bindings(class, &[(marker, stored)]);

        let (attrs, completion) = f.attrs(class, 1, 128);
        assert_eq!(attrs.len(), 1);
        assert!(attrs[0].0.value.equals_str("marker"));
        assert_eq!(attrs[0].1, stored);
        assert_eq!(completion, MissingData::None);
    }

    #[test]
    fn class_namespace_distinguishes_absent_and_unreadable_storage() {
        use crate::offsets::PY_TPFLAGS_TYPE_SUBCLASS;

        let mut f = Fixture::new();
        let metaclass = f.typ("type", PY_TPFLAGS_TYPE_SUBCLASS, false, false);
        let class = f.typ("Class", PY_TPFLAGS_HEAPTYPE, false, false);
        f.word(class, 8, metaclass.as_usize());
        let short_class = f.object(metaclass);
        let open = |addr| {
            let info = TypeInfo::read(&f.memory, &f.offsets, addr)
                .unwrap()
                .unwrap();
            let mut descriptors = DescriptorTypeCache::default();
            ObjectAttrCursor::new(
                &f.memory,
                &f.offsets,
                addr,
                info,
                &mut ObjectAttrCache::new(&mut descriptors),
                LocalRenderMode::Normal,
                ObjectAttrLimits::new(3, 16, 128),
                &budget(),
            )
        };
        // A static class namespace can be stored outside tp_dict. Keep it opaque.
        assert!(open(class).unwrap().is_none());
        assert!(open(short_class).is_err());
        f.word(class, type_object_layout(&f.offsets).tp_dict, 0xdead0000);
        assert!(open(class).is_err());
    }

    #[test]
    fn class_namespace_read_error_retains_prefix_and_overrides_hidden_omission() {
        use crate::offsets::PY_TPFLAGS_TYPE_SUBCLASS;

        let mut f = Fixture::new();
        let metaclass = f.typ("type", PY_TPFLAGS_TYPE_SUBCLASS, false, false);
        let class = f.typ("Class", PY_TPFLAGS_HEAPTYPE, false, false);
        f.word(class, 8, metaclass.as_usize());
        let marker = f.text("marker");
        let hidden = f.text("__module__");
        let stored = f.text("custom");
        let unreadable = RemoteAddress::new(0xdead0000);
        for names in [[hidden, marker, unreadable], [unreadable, hidden, marker]] {
            f.bindings(class, &names.map(|name| (name, stored)));
            let (attrs, completion) = f.attrs(class, 3, 128);
            assert_eq!(attrs.len(), 1);
            assert!(attrs[0].0.value.equals_str("marker"));
            assert_eq!(attrs[0].1, stored);
            assert_eq!(completion, MissingData::Unverified(StopReason::ReadError));
        }
    }

    #[test]
    fn cached_and_uncached_paths_agree_after_more_than_sixteen_segments() {
        use crate::objects::locals::values::paths::read_path;
        use crate::offsets::PY_TPFLAGS_LIST_SUBCLASS;
        use crate::preview::{PathType, SimpleValue};
        let mut f = Fixture::new();
        let typ = f.typ("PurePosixPath", PY_TPFLAGS_HEAPTYPE, false, false);
        let cached_name = f.text("_str");
        let raw_name = f.text("_raw_paths");
        let cached_slot = f.member(typ, 24);
        let raw_slot = f.member(typ, 32);
        f.bindings(typ, &[(cached_name, cached_slot), (raw_name, raw_slot)]);
        f.mro(typ, &[typ]);
        let object = f.object(typ);
        let mut items = Vec::new();
        for _ in 0..20 {
            items.push(f.text("prefix"));
        }
        items.push(f.text("/late-reset"));
        let final_part = f.text("tail");
        items.push(final_part);
        let pointers = items
            .iter()
            .flat_map(|addr| addr.as_usize().to_ne_bytes())
            .collect();
        let pointers = f.alloc(pointers);
        let list_type = f.typ("list", PY_TPFLAGS_LIST_SUBCLASS, false, false);
        let list = f.object(list_type);
        f.word(list, 16, items.len());
        f.word(list, 24, pointers.as_usize());
        f.word(object, 32, list.as_usize());
        let label = CapturedPart::complete(b"PurePosixPath".to_vec());
        let captured = read_path(
            &f.memory,
            &f.offsets,
            object,
            &label,
            PathType::Posix,
            8,
            &budget(),
        )
        .unwrap()
        .unwrap();
        let cached = f.text("/late-reset/tail");
        f.word(object, 24, cached.as_usize());
        let from_cache = read_path(
            &f.memory,
            &f.offsets,
            object,
            &label,
            PathType::Posix,
            8,
            &budget(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(captured, from_cache);
        let SimpleValue::Path { path, .. } = captured else {
            panic!("path expected")
        };
        assert_eq!(path.value.to_utf8().as_deref(), Some("/late-re"));
        assert_eq!(path.omitted, MissingData::Count(8));
        // A computed _str must not look unset and permit the raw-path fallback.
        f.word(object, 24, 0);
        let property_type = f.typ("property", 0, true, true);
        let property = f.object(property_type);
        f.bindings(typ, &[(cached_name, property), (raw_name, raw_slot)]);
        assert!(read_path(
            &f.memory,
            &f.offsets,
            object,
            &label,
            PathType::Posix,
            8,
            &budget(),
        )
        .unwrap()
        .is_none());
        f.bindings(typ, &[(cached_name, cached_slot), (raw_name, raw_slot)]);
        // A missing raw segment invalidates normalization, even after a reset.
        f.word(object, 24, 0);
        f.word(final_part, 16, 1024);
        assert!(read_path(
            &f.memory,
            &f.offsets,
            object,
            &label,
            PathType::Posix,
            8,
            &budget()
        )
        .is_err());
    }
}
