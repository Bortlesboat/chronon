use super::{
    dict::{read_dict_keys_nentries_hint, read_dict_nentries_hint, DictCursor},
    object_slots::{
        read_slot_attrs as read_object_slots, DescriptorTypeCache, SlotAttr, SlotAttrRead,
        SlotReadLimits,
    },
    type_object::{read_type_name, TypeInfo},
    LocalRenderMode,
};
use crate::objects::graph::{ChildCursor, CursorItem};
use crate::objects::locals::layout::{
    dict_values_size_valid_offsets, heap_type_cached_keys_offset,
};
use crate::objects::unicode::read_py_unicode_raw;
use crate::offsets::{
    PyDebugOffsets, PY_TPFLAGS_HEAPTYPE, PY_TPFLAGS_INLINE_VALUES, PY_TPFLAGS_MANAGED_DICT,
    PY_TPFLAGS_TYPE_SUBCLASS,
};
use crate::preview::Bounded;
use chronon_process::{ProcessMemory, RemoteAddress};
use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};
use std::sync::Arc;

const DUNDER_MARKER: &str = "__";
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
/// longer-lived [`super::RenderState`].
pub(super) struct ObjectAttrCache<'a> {
    /// Slot results keyed by instance address for this frame render.
    slot_reads: HashMap<RemoteAddress, SlotAttrRead>,
    /// Descriptor classifications borrowed for the current thread stack.
    descriptor_types: &'a mut DescriptorTypeCache,
}

impl<'a> ObjectAttrCache<'a> {
    pub(super) fn new(descriptor_types: &'a mut DescriptorTypeCache) -> Self {
        Self {
            slot_reads: HashMap::default(),
            descriptor_types,
        }
    }
}

/// Resolve the display name for type objects and their subclasses.
///
/// Ordinary instances keep their already-classified type name. An empty
/// type-object name falls back to that existing name; a remote read error is
/// returned to the caller.
pub(super) fn display_name<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
    type_info: TypeInfo,
    current_type_name: &str,
    max_len: usize,
) -> crate::Result<String> {
    if current_type_name != "type" && type_info.flags & PY_TPFLAGS_TYPE_SUBCLASS == 0 {
        return Ok(current_type_name.to_string());
    }

    let name = read_type_name(handle, offsets, addr, max_len)?;
    if name.is_empty() {
        Ok(current_type_name.to_string())
    } else {
        Ok(name)
    }
}

/// Estimate visible children without summing dictionary and descriptor counts.
///
/// Any nonempty instance dictionary is sufficient for planning order. Slot
/// discovery runs only when instance storage appears empty, which avoids a
/// second bounded descriptor scan for the common case.
pub(super) fn read_attr_count_hint<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
    type_info: TypeInfo,
    cache: &mut ObjectAttrCache<'_>,
    limits: ObjectAttrLimits,
) -> crate::Result<Option<usize>> {
    // A non-empty dictionary is enough for quota planning. Slot counts are
    // added only when no dictionary entries are visible.
    let source = locate_attribute_source(handle, offsets, addr, type_info)?;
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
    let count = cached_slot_attrs(handle, offsets, addr, type_info, cache, limits)?
        .attrs
        .len();
    Ok((count > 0).then_some(count))
}

/// Descriptor-first attribute cursor with one shared scan and output budget.
///
/// Data-descriptor names suppress equal names from instance storage. Unreadable
/// names, hidden dunder names, and scan limits set `incomplete`, which makes the
/// formatter emit an omission marker.
pub(super) struct ObjectAttrCursor {
    /// Layout offsets for the target Python version.
    offsets: PyDebugOffsets,
    /// Instance storage visited after slots; cleared when exhausted.
    dict: Option<DictCursor>,
    /// Shared immutable slot results in descriptor lookup order.
    slots: Arc<[SlotAttr]>,
    /// Next slot candidate, including candidates later hidden or deduplicated.
    slot_idx: usize,
    /// Raw emitted names used to suppress shadowed instance attributes.
    seen_labels: HashSet<String>,
    /// Filtering and output limits applied across both attribute sources.
    policy: ObjectAttrPolicy,
    /// Maximum Unicode codepoints read from one dictionary attribute name.
    name_chars: usize,
    /// Candidates charged to the shared scan budget, including skipped names.
    scanned_attrs: usize,
    /// Visible, unique attributes returned to the planner.
    emitted_attrs: usize,
    /// A read, filter, or quota prevented a complete attribute listing.
    incomplete: bool,
}

/// Filtering and budgets shared by slot and instance-dictionary traversal.
struct ObjectAttrPolicy {
    /// Omit dunder names and mark the listing incomplete when encountered.
    hide_dunder_attrs: bool,
    /// Maximum unique attributes emitted from both sources combined.
    max_visible_attrs: usize,
    /// Maximum candidates examined, including hidden and duplicate names.
    max_scanned_attrs: usize,
}

#[derive(Clone, Copy)]
/// Separate output, candidate-scan, slot, and name bounds for one object.
pub(super) struct ObjectAttrLimits {
    /// Maximum unique attributes returned to the planner.
    visible: usize,
    /// Combined scan budget, at least `visible` after construction.
    candidates: usize,
    /// Slot discovery bound, at least `visible` after construction.
    slots: usize,
    /// Unicode codepoint limit for a remote attribute name.
    name_chars: usize,
}

impl ObjectAttrLimits {
    /// Normalize scan and slot bounds so neither is below the visible cap.
    pub(super) fn new(
        max_visible_attrs: usize,
        max_scanned_attrs: usize,
        max_slot_attrs: usize,
        max_name_chars: usize,
    ) -> Self {
        Self {
            visible: max_visible_attrs,
            candidates: max_scanned_attrs.max(max_visible_attrs),
            slots: max_slot_attrs.max(max_visible_attrs),
            name_chars: max_name_chars,
        }
    }

    /// Convert display limits into the bounds used by slot discovery.
    fn slot_read_limits(self) -> SlotReadLimits {
        SlotReadLimits {
            attrs: self.slots,
            candidates: self.candidates,
            name_chars: self.name_chars,
        }
    }
}

/// Decision after filtering one candidate and charging its output budget.
enum AttrItem {
    /// Return a visible attribute edge to the planner.
    Emit(CursorItem),
    /// Continue scanning after a hidden or duplicate name.
    Skip,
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
    /// Open attributes in descriptor-first order, followed by instance data.
    ///
    /// The cursor can be empty but incomplete when a bounded descriptor scan
    /// found no usable values.
    pub(super) fn new<P: ProcessMemory>(
        handle: &P,
        offsets: &PyDebugOffsets,
        addr: RemoteAddress,
        type_info: TypeInfo,
        cache: &mut ObjectAttrCache<'_>,
        render_mode: LocalRenderMode,
        limits: ObjectAttrLimits,
    ) -> crate::Result<Option<Self>> {
        let source = locate_attribute_source(handle, offsets, addr, type_info)?;
        let slot_read = cached_slot_attrs(handle, offsets, addr, type_info, cache, limits)?.clone();

        if source.is_none() && slot_read.attrs.is_empty() && !slot_read.incomplete {
            return Ok(None);
        }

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
            slots: slot_read.attrs,
            slot_idx: 0,
            seen_labels: HashSet::default(),
            policy: ObjectAttrPolicy::for_render_mode(render_mode, limits),
            name_chars: limits.name_chars,
            scanned_attrs: 0,
            emitted_attrs: 0,
            incomplete: slot_read.incomplete,
        }))
    }
}

fn cached_slot_attrs<'a, P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
    type_info: TypeInfo,
    cache: &'a mut ObjectAttrCache<'_>,
    limits: ObjectAttrLimits,
) -> crate::Result<&'a SlotAttrRead> {
    use std::collections::hash_map::Entry;

    let ObjectAttrCache {
        slot_reads,
        descriptor_types,
    } = cache;
    match slot_reads.entry(addr) {
        Entry::Occupied(entry) => Ok(entry.into_mut()),
        Entry::Vacant(entry) => {
            let attrs = read_object_slots(
                handle,
                offsets,
                addr,
                type_info,
                descriptor_types,
                limits.slot_read_limits(),
            )?;
            Ok(entry.insert(attrs))
        }
    }
}

impl<P: ProcessMemory> ChildCursor<P> for ObjectAttrCursor {
    fn next(&mut self, handle: &P) -> crate::Result<Option<CursorItem>> {
        // Data descriptors shadow instance values. Raw-name deduplication below
        // preserves that order without invoking Python attribute lookup.
        while let Some(slot) = self.slots.get(self.slot_idx) {
            let name = slot.name.clone();
            let value_addr = slot.value_addr;
            self.slot_idx += 1;
            if !self.take_attr_scan_budget() {
                return Ok(None);
            }
            match self.maybe_emit_attr(name, value_addr) {
                AttrItem::Emit(item) => return Ok(Some(item)),
                AttrItem::Skip => {}
                AttrItem::Stop => return Ok(None),
            }
        }

        while let Some(dict) = self.dict.as_mut() {
            let item = dict.next(handle)?;
            let Some(item) = item else {
                self.dict = None;
                break;
            };
            let CursorItem::KeyValue {
                key: name_addr,
                value: value_addr,
            } = item
            else {
                continue;
            };
            if !self.take_attr_scan_budget() {
                return Ok(None);
            }
            let Ok(name) = read_py_unicode_raw(handle, &self.offsets, name_addr, self.name_chars)
            else {
                self.incomplete = true;
                continue;
            };
            match self.maybe_emit_attr(name, value_addr) {
                AttrItem::Emit(item) => return Ok(Some(item)),
                AttrItem::Skip => {}
                AttrItem::Stop => return Ok(None),
            }
        }
        Ok(None)
    }

    fn is_incomplete(&self) -> bool {
        self.incomplete
    }
}

impl ObjectAttrCursor {
    fn take_attr_scan_budget(&mut self) -> bool {
        if self.scanned_attrs >= self.policy.max_scanned_attrs {
            self.incomplete = true;
            return false;
        }
        self.scanned_attrs += 1;
        true
    }

    fn maybe_emit_attr(&mut self, name: String, value_addr: RemoteAddress) -> AttrItem {
        let cap_reached = self.emitted_attrs >= self.policy.max_visible_attrs;

        if self.policy.hide_dunder_attrs && is_dunder_name(&name) {
            self.incomplete = true;
            return if cap_reached {
                AttrItem::Stop
            } else {
                AttrItem::Skip
            };
        }

        // Dedup on the raw attribute name; the CLI decides how to display it.
        if self.seen_labels.contains(&name) {
            return AttrItem::Skip;
        }

        if cap_reached {
            self.incomplete = true;
            return AttrItem::Stop;
        }

        self.seen_labels.insert(name.clone());
        self.emitted_attrs += 1;
        AttrItem::Emit(CursorItem::labeled(Bounded::complete(name), value_addr))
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
    let pointer_widths = if offsets.free_threaded != 0 { 1 } else { 3 };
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

fn read_split_values_used_hint<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    keys_addr: RemoteAddress,
    values_addr: RemoteAddress,
) -> crate::Result<usize> {
    let Some((size_offset, _)) = dict_values_size_valid_offsets(offsets) else {
        return read_dict_keys_nentries_hint(handle, offsets, keys_addr);
    };
    let buf = handle.read_memory(values_addr, size_offset + DICT_VALUES_U8_FIELD_WIDTH)?;
    buf.get(size_offset)
        .copied()
        .map(usize::from)
        .ok_or_else(|| crate::Error::InvalidData("dict values size byte is missing".to_string()))
}

pub(super) fn is_dunder_name(name: &str) -> bool {
    name.len() > DUNDER_MARKER.len() * 2
        && name.starts_with(DUNDER_MARKER)
        && name.ends_with(DUNDER_MARKER)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_cursor(render_mode: LocalRenderMode, max_visible_attrs: usize) -> ObjectAttrCursor {
        ObjectAttrCursor {
            offsets: crate::offsets::test_offsets(),
            dict: None,
            slots: Arc::default(),
            slot_idx: 0,
            seen_labels: HashSet::default(),
            policy: ObjectAttrPolicy::for_render_mode(
                render_mode,
                ObjectAttrLimits::new(
                    max_visible_attrs,
                    max_visible_attrs * 2,
                    max_visible_attrs,
                    128,
                ),
            ),
            name_chars: 128,
            scanned_attrs: 0,
            emitted_attrs: 0,
            incomplete: false,
        }
    }

    fn value_addr(id: usize) -> RemoteAddress {
        RemoteAddress::new(id)
    }

    fn attr(name: &str) -> String {
        name.to_string()
    }

    fn emitted_label(item: AttrItem) -> Option<String> {
        match item {
            AttrItem::Emit(CursorItem::Attribute { label, .. }) => Some(label.value),
            AttrItem::Emit(_) | AttrItem::Skip | AttrItem::Stop => None,
        }
    }

    #[test]
    fn dunder_detection_requires_both_markers_and_a_name() {
        // GIVEN
        let names = [
            ("__module__", true),
            ("__x__", true),
            ("____", false),
            ("__x", false),
            ("x__", false),
        ];

        // WHEN
        let actual = names.map(|(name, _)| is_dunder_name(&attr(name)));

        // THEN
        assert_eq!(actual, names.map(|(_, expected)| expected));
    }

    #[test]
    fn normal_mode_hides_dunders_and_marks_incomplete() {
        // GIVEN
        let mut cursor = test_cursor(LocalRenderMode::Normal, 2);

        // WHEN
        assert!(cursor.take_attr_scan_budget());
        let item = cursor.maybe_emit_attr(attr("__module__"), value_addr(1));

        // THEN
        assert!(matches!(item, AttrItem::Skip));
        assert!(cursor.incomplete);
        assert_eq!(cursor.emitted_attrs, 0);
    }

    #[test]
    fn normal_mode_caps_visible_attrs() {
        // GIVEN
        let mut cursor = test_cursor(LocalRenderMode::Normal, 1);

        // WHEN
        let first = cursor.maybe_emit_attr(attr("first"), value_addr(1));
        let second = cursor.maybe_emit_attr(attr("second"), value_addr(2));

        // THEN
        assert_eq!(emitted_label(first).as_deref(), Some("first"));
        assert!(matches!(second, AttrItem::Stop));
        assert!(cursor.incomplete);
    }

    #[test]
    fn duplicate_attrs_do_not_consume_visible_cap() {
        // GIVEN
        let mut cursor = test_cursor(LocalRenderMode::Normal, 2);

        // WHEN
        let first = cursor.maybe_emit_attr(attr("first"), value_addr(1));
        let duplicate = cursor.maybe_emit_attr(attr("first"), value_addr(2));
        let second = cursor.maybe_emit_attr(attr("second"), value_addr(3));

        // THEN
        assert!(matches!(first, AttrItem::Emit(_)));
        assert!(matches!(duplicate, AttrItem::Skip));
        assert_eq!(emitted_label(second).as_deref(), Some("second"));
        assert!(!cursor.incomplete);
    }

    #[test]
    fn scan_budget_counts_hidden_attrs() {
        // GIVEN
        let mut cursor = test_cursor(LocalRenderMode::Normal, 2);
        cursor.policy.max_scanned_attrs = 1;

        // WHEN
        assert!(cursor.take_attr_scan_budget());
        let item = cursor.maybe_emit_attr(attr("__module__"), value_addr(1));

        // THEN
        assert!(matches!(item, AttrItem::Skip));
        assert!(!cursor.take_attr_scan_budget());
        assert!(cursor.incomplete);
    }

    #[test]
    fn normal_policy_never_scans_fewer_attrs_than_visible_cap() {
        // GIVEN
        let limits = ObjectAttrLimits::new(3, 1, 1, 128);

        // WHEN
        let policy = ObjectAttrPolicy::for_render_mode(LocalRenderMode::Normal, limits);

        // THEN
        assert_eq!(policy.max_visible_attrs, 3);
        assert_eq!(policy.max_scanned_attrs, 3);
    }

    #[test]
    fn verbose_mode_emits_dunders_and_caps_visible_attrs() {
        // GIVEN
        let mut cursor = test_cursor(LocalRenderMode::Verbose, 1);

        // WHEN
        let dunder = cursor.maybe_emit_attr(attr("__module__"), value_addr(1));
        let plain = cursor.maybe_emit_attr(attr("second"), value_addr(2));

        // THEN
        assert_eq!(emitted_label(dunder).as_deref(), Some("__module__"));
        assert!(matches!(plain, AttrItem::Stop));
        assert!(cursor.incomplete);
    }
}
