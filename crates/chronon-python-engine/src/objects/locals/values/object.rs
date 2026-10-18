use super::{
    dict::DictCursor,
    object_slots::{
        read_slot_attrs as read_object_slots, DescriptorTypeCache, SlotAttr, SlotAttrRead,
        SlotReadLimits, SlotValue, MAX_FUNCTIONAL_CANDIDATES,
    },
    type_object::{read_name_identity, read_type_dict, TypeInfo},
    LocalRenderMode,
};
use crate::objects::capture::{reserve_hash_entries, CaptureBudget, ChildAddresses, ChildReader};
use crate::objects::locals::layout::{
    dict_values_size_valid_offsets, heap_type_cached_keys_offset,
};
use crate::offsets::{
    PyDebugOffsets, PY_TPFLAGS_HEAPTYPE, PY_TPFLAGS_INLINE_VALUES, PY_TPFLAGS_MANAGED_DICT,
    PY_TPFLAGS_TYPE_SUBCLASS,
};
use crate::preview::{CapturedPart, MissingData, PythonString, StopReason};
use chronon_process::{ProcessMemory, RemoteAddress};
use rustc_hash::FxHashMap as HashMap;

const DICT_VALUES_U8_FIELD_WIDTH: usize = std::mem::size_of::<u8>();
// CPython 3.13 moved split instance values out of the managed-dict slot and
// introduced `Py_TPFLAGS_INLINE_VALUES` / `_PyObject_InlineValues()`.
const PY_MINOR_WITH_INLINE_VALUES_FLAG: u32 = 13;
// CPython 3.12 `PyDictOrValues` marks split values by storing
// `((char *)values) - 1`; `_PyDictOrValues_GetValues()` adds this tag back.
const PY_DICT_OR_VALUES_VALUES_TAG: usize = 1;

/// Decoded form of CPython's version-dependent managed dictionary word.
enum ManagedDictSlot {
    /// Null, unaligned, or otherwise unusable storage.
    Empty,
    /// Combined dictionary object.
    Dict(RemoteAddress),
    /// CPython 3.12 tagged parallel values array, with the tag removed.
    SplitValues(RemoteAddress),
}

/// Concrete instance-attribute storage chosen after type-layout validation.
enum AttributeSource {
    /// Combined dictionary storage.
    Dict(RemoteAddress),
    /// Heap-type cached keys paired with an instance values array.
    Split {
        /// Target keys object shared by instances of the heap type.
        keys_addr: RemoteAddress,
        /// Target instance storage containing the parallel value pointers.
        values_addr: RemoteAddress,
    },
}

/// Per-frame object attributes backed by a stack-scoped descriptor cache.
///
/// Object addresses can be reused after mutation or deallocation, so
/// `slot_reads` must not outlive the renderer for one frame. Descriptor type
/// classifications depend only on type objects and are borrowed from the
/// longer-lived [`super::ValueCache`].
pub(super) struct ObjectAttrCache<'a> {
    /// Slot results keyed by instance address for this frame render.
    slot_reads: HashMap<RemoteAddress, SlotAttrRead>,
    /// Descriptor classifications borrowed for the current thread stack.
    descriptor_types: &'a mut DescriptorTypeCache,
}

impl<'a> ObjectAttrCache<'a> {
    pub(super) fn clear_values(&mut self) {
        self.slot_reads.clear();
    }

    pub(super) fn new(descriptor_types: &'a mut DescriptorTypeCache) -> Self {
        Self {
            slot_reads: HashMap::default(),
            descriptor_types,
        }
    }
}

/// Attribute cursor with one shared scan and output budget.
///
/// Instances use descriptor-first lookup. Classes expose their own stored
/// namespace, without evaluating metaclass getters or inherited attributes.
pub(super) struct ObjectAttrCursor {
    /// Layout offsets for the target Python version.
    offsets: PyDebugOffsets,
    /// Stored namespace or instance dictionary; cleared when exhausted.
    dict: Option<DictCursor>,
    /// Lookup rules for the selected kind of attribute storage.
    scope: AttributeScope,
    /// Next slot candidate, including candidates later hidden or deduplicated.
    slot_idx: usize,
    /// Filtering and output limits applied across both attribute sources.
    policy: ObjectAttrPolicy,
    /// Maximum Unicode codepoints read from one dictionary attribute name.
    name_chars: usize,
    /// Candidates charged to the shared scan budget, including skipped names.
    scanned_attrs: usize,
    /// Visible, unique attributes returned to capture.
    emitted_attrs: usize,
    /// Completion evidence for this visible attribute listing.
    coverage: MissingData,
}

enum AttributeScope {
    /// Descriptor lookup establishes which instance dictionary values are hidden.
    Instance(SlotAttrRead),
    /// Stored entries from the represented class's own dictionary.
    ClassNamespace,
}

/// Filtering and budgets shared by slot and instance-dictionary traversal.
struct ObjectAttrPolicy {
    /// Omit dunder names before checking the output bound.
    hide_dunder_attrs: bool,
    /// Maximum unique attributes emitted from both sources combined.
    max_visible_attrs: usize,
    /// Maximum candidates examined, including hidden and duplicate names.
    max_scanned_attrs: usize,
}

#[derive(Clone, Copy)]
/// Output, candidate scan, and name bounds for one object.
pub(super) struct ObjectAttrLimits {
    /// Maximum unique attributes returned to capture.
    visible: usize,
    /// Combined scan budget, at least `visible` after construction.
    candidates: usize,
    /// Unicode codepoint limit for a remote attribute name.
    name_chars: usize,
}

impl ObjectAttrLimits {
    /// Keep the scan bound at least as large as the output bound.
    pub(super) fn new(
        max_visible_attrs: usize,
        max_scanned_attrs: usize,
        max_name_chars: usize,
    ) -> Self {
        Self {
            visible: max_visible_attrs,
            candidates: max_scanned_attrs.max(max_visible_attrs),
            name_chars: max_name_chars,
        }
    }
}

/// Decision after filtering one candidate and charging its output budget.
enum AttrItem {
    /// Return a visible attribute edge to capture.
    Emit(ChildAddresses),
    /// End the cursor because the output budget is exhausted.
    Stop,
}

impl ObjectAttrPolicy {
    fn for_render_mode(render_mode: LocalRenderMode, limits: ObjectAttrLimits) -> Self {
        match render_mode {
            LocalRenderMode::Normal => Self {
                hide_dunder_attrs: true,
                max_visible_attrs: limits.visible,
                max_scanned_attrs: limits.candidates,
            },
            LocalRenderMode::Verbose => Self {
                hide_dunder_attrs: false,
                max_visible_attrs: limits.visible,
                max_scanned_attrs: limits.candidates,
            },
        }
    }
}

impl ObjectAttrCursor {
    /// Open instance attributes or the represented class's stored namespace.
    ///
    /// The cursor can be empty but incomplete when a bounded descriptor scan
    /// found no usable values.
    // Keep target layout, object identity, shared cache and capture limits explicit.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new<P: ProcessMemory>(
        handle: &P,
        offsets: &PyDebugOffsets,
        addr: RemoteAddress,
        type_info: TypeInfo,
        cache: &mut ObjectAttrCache<'_>,
        render_mode: LocalRenderMode,
        limits: ObjectAttrLimits,
        budget: &CaptureBudget,
    ) -> crate::Result<Option<Self>> {
        let (source, scope, coverage) = if type_info.flags & PY_TPFLAGS_TYPE_SUBCLASS != 0 {
            let dict_addr = read_type_dict(handle, offsets, addr)?;
            if dict_addr.is_null() {
                // Static builtin namespaces can live in interpreter state.
                // Preserve an opaque value rather than claim an empty namespace.
                return Ok(None);
            }
            (
                Some(AttributeSource::Dict(dict_addr)),
                AttributeScope::ClassNamespace,
                MissingData::None,
            )
        } else {
            let source = locate_attribute_source(handle, offsets, addr, type_info)?;
            if source.is_none() && type_info.flags & PY_TPFLAGS_HEAPTYPE == 0 {
                // Static instances without a recognized dictionary retain an opaque preview.
                return Ok(None);
            }
            let slots = cached_slot_attrs(handle, offsets, addr, type_info, cache, budget)?.clone();
            if source.is_none()
                && !slots.attrs.iter().any(|attr| {
                    matches!(
                        attr.value,
                        SlotValue::Present(_) | SlotValue::Unavailable(_)
                    )
                })
                && !slots.coverage.is_some()
            {
                return Ok(None);
            }
            let coverage = slots.coverage;
            (source, AttributeScope::Instance(slots), coverage)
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
            coverage,
            scope,
            slot_idx: 0,
            policy: ObjectAttrPolicy::for_render_mode(render_mode, limits),
            name_chars: limits.name_chars,
            scanned_attrs: 0,
            emitted_attrs: 0,
        }))
    }
}

fn cached_slot_attrs<'a, P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
    type_info: TypeInfo,
    cache: &'a mut ObjectAttrCache<'_>,
    budget: &CaptureBudget,
) -> crate::Result<&'a SlotAttrRead> {
    if !cache.slot_reads.contains_key(&addr) {
        reserve_hash_entries(&mut cache.slot_reads, 1, budget).map_err(|_| {
            crate::Error::InvalidData("attribute cache storage budget exhausted".into())
        })?;
        let attrs = read_object_slots(
            handle,
            offsets,
            addr,
            type_info,
            cache.descriptor_types,
            SlotReadLimits {
                candidates: MAX_FUNCTIONAL_CANDIDATES,
            },
            budget,
        )?;
        cache.slot_reads.insert(addr, attrs);
    }
    Ok(cache
        .slot_reads
        .get(&addr)
        .expect("slot observation inserted above"))
}

impl<P: ProcessMemory> ChildReader<P> for ObjectAttrCursor {
    fn next(
        &mut self,
        handle: &P,
        budget: &CaptureBudget,
    ) -> crate::Result<Option<ChildAddresses>> {
        while let AttributeScope::Instance(slots) = &self.scope {
            let Some(slot) = slots.attrs.get(self.slot_idx) else {
                break;
            };
            if !budget.charge_work(1) {
                return Err(crate::Error::InvalidData(
                    "attribute scan work budget exhausted".into(),
                ));
            }
            self.slot_idx += 1;
            if self.policy.hide_dunder_attrs && is_dunder_name(&slot.name) {
                continue;
            }
            match slot.value {
                SlotValue::Ordinary | SlotValue::Unbound | SlotValue::Unsupported => continue,
                SlotValue::Unavailable(reason) => {
                    self.coverage = MissingData::Unverified(reason);
                    continue;
                }
                SlotValue::Present(addr) => {
                    let label = slot.name.clone().into_prefix(self.name_chars);
                    if !self.take_attr_scan_budget() {
                        return Ok(None);
                    }
                    match self.maybe_emit_attr(label, addr) {
                        AttrItem::Emit(item) => return Ok(Some(item)),
                        AttrItem::Stop => return Ok(None),
                    }
                }
            }
        }
        while let Some(dict) = self.dict.as_mut() {
            let Some(item) = dict.next(handle, budget)? else {
                if dict.coverage().is_some() {
                    self.coverage = dict.coverage();
                }
                self.dict = None;
                break;
            };
            let ChildAddresses::KeyValue { key, value } = item else {
                continue;
            };
            if !self.take_attr_scan_budget() {
                return Ok(None);
            }
            let name = match read_name_identity(handle, &self.offsets, key, budget) {
                Ok(Some(name)) => name,
                Ok(None) => continue,
                Err(_) => {
                    self.coverage = MissingData::Unverified(
                        budget.take_denial().unwrap_or(StopReason::ReadError),
                    );
                    continue;
                }
            };
            if self.policy.hide_dunder_attrs && is_dunder_name(&name) {
                // Class output is a view of its stored namespace, so filtered
                // entries are witnessed omissions. Instance output excludes
                // hidden names from its eligible attribute set instead.
                if matches!(self.scope, AttributeScope::ClassNamespace)
                    && !matches!(self.coverage, MissingData::Unverified(_))
                {
                    self.coverage = MissingData::Unknown;
                }
                continue;
            }
            if let AttributeScope::Instance(slots) = &self.scope {
                if !budget.charge_work(slots.attrs.len()) {
                    return Err(crate::Error::InvalidData(
                        "attribute lookup work budget exhausted".into(),
                    ));
                }
                match slots.attrs.iter().find(|slot| slot.name == name) {
                    Some(SlotAttr {
                        value: SlotValue::Ordinary,
                        ..
                    }) => {}
                    Some(_) => continue,
                    None if slots.coverage.is_some() => {
                        self.coverage = slots.coverage;
                        continue;
                    }
                    None => {}
                }
            }
            let label = name.into_prefix(self.name_chars);
            match self.maybe_emit_attr(label, value) {
                AttrItem::Emit(item) => return Ok(Some(item)),
                AttrItem::Stop => return Ok(None),
            }
        }
        Ok(None)
    }

    fn completion(&self) -> MissingData {
        self.coverage
    }
}

impl ObjectAttrCursor {
    fn take_attr_scan_budget(&mut self) -> bool {
        if self.scanned_attrs >= self.policy.max_scanned_attrs {
            self.coverage = MissingData::Unverified(StopReason::ScanLimit);
            return false;
        }
        self.scanned_attrs += 1;
        true
    }

    fn maybe_emit_attr(
        &mut self,
        name: CapturedPart<PythonString>,
        value_addr: RemoteAddress,
    ) -> AttrItem {
        if self.emitted_attrs >= self.policy.max_visible_attrs {
            if !matches!(self.coverage, MissingData::Unverified(_)) {
                self.coverage = MissingData::Unknown;
            }
            return AttrItem::Stop;
        }
        self.emitted_attrs += 1;
        AttrItem::Emit(ChildAddresses::labeled(name, value_addr))
    }
}

/// Locate instance storage in CPython-version order.
///
/// Managed storage takes precedence over legacy `tp_dictoffset`. Unsupported
/// negative legacy offsets return no source because computing them requires a
/// validated variable-sized instance tail.
fn locate_attribute_source<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    obj_addr: RemoteAddress,
    type_info: TypeInfo,
) -> crate::Result<Option<AttributeSource>> {
    // Prefer managed storage, including 3.12 tagged split values and 3.13+
    // inline values. Fall back only to a positive legacy `tp_dictoffset`.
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
        let dict_slot =
            crate::types::checked_remote_add(obj_addr, type_info.dictoffset.unsigned_abs())?;
        let dict_addr = handle.read_ptr(dict_slot)?;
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
) -> crate::Result<ManagedDictSlot> {
    // Free-threaded builds store one pointer before the object; GIL builds
    // store the managed-dict slot three pointer widths before it.
    let pointer_widths = if offsets.free_threaded { 1 } else { 3 };
    let offset = std::mem::size_of::<usize>() * pointer_widths;
    if obj_addr.as_usize() < offset {
        return Ok(ManagedDictSlot::Empty);
    }
    let slot_address = crate::types::checked_remote_sub(obj_addr, offset)?;
    let slot_addr = handle.read_ptr(slot_address)?;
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
            crate::types::checked_remote_add(slot_addr, PY_DICT_OR_VALUES_VALUES_TAG)?,
        ));
    }

    if !slot_addr.is_aligned_for::<usize>() {
        return Ok(ManagedDictSlot::Empty);
    }
    Ok(ManagedDictSlot::Dict(slot_addr))
}

fn inline_values_attribute_source<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    obj_addr: RemoteAddress,
    type_info: TypeInfo,
) -> crate::Result<Option<AttributeSource>> {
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
) -> crate::Result<Option<AttributeSource>> {
    if type_info.flags & PY_TPFLAGS_HEAPTYPE == 0 {
        return Ok(None);
    }
    let offset = heap_type_cached_keys_offset(offsets);
    let keys_addr = handle.read_ptr(crate::types::checked_remote_add(type_info.addr, offset)?)?;
    Ok((!keys_addr.is_null()).then_some(AttributeSource::Split {
        keys_addr,
        values_addr,
    }))
}

fn inline_values_valid<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    values_addr: RemoteAddress,
) -> crate::Result<bool> {
    let Some((_, valid_offset)) = dict_values_size_valid_offsets(offsets) else {
        return Ok(false);
    };
    let buf = handle.read_memory(values_addr, valid_offset + DICT_VALUES_U8_FIELD_WIDTH)?;
    let valid = buf.get(valid_offset).copied().ok_or_else(|| {
        crate::Error::InvalidData("dict values validity byte is missing".to_string())
    })?;
    Ok(valid != 0)
}

pub(super) fn is_dunder_name(name: &PythonString) -> bool {
    let points = name.codepoints();
    points.len() > 4 && points.starts_with(&[95, 95]) && points.ends_with(&[95, 95])
}
