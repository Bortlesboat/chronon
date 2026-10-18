//! Read Python objects into a value table. Cache each object within this capture.

use super::{
    reserve_hash_entries, CaptureBudget, CaptureLimits, ChildAddresses, ObjectInfo, ObjectReader,
};
use crate::preview::{
    CapturedPart, CapturedValue, ChildItem, MissingData, SimpleValue, StopReason, ValueEntry,
    ValueIndex, ValueKind, ValueStatus,
};
use chronon_process::{ProcessMemory, RemoteAddress};
use rustc_hash::FxHashMap;
use std::mem::size_of;

#[derive(Clone, Copy)]
pub(in crate::objects) struct CapturePolicy {
    pub max_depth: usize,
    pub max_children: usize,
    pub max_attributes: usize,
}

struct Path {
    address: RemoteAddress,
    parent: Option<ValueIndex>,
    depth: usize,
}

struct CachedObject {
    info: ObjectInfo,
    value: CachedValue,
}

enum CachedValue {
    Scalar(SimpleValue),
    Children {
        prefix: Vec<ChildAddresses>,
        omitted: MissingData,
    },
}

struct ValueBuilder<'a> {
    entries: Vec<ValueEntry>,
    paths: Vec<Path>,
    pending: Vec<ValueIndex>,
    budget: &'a CaptureBudget,
}

fn grow_capacity(capacity: usize, required: usize) -> usize {
    if required <= capacity {
        capacity
    } else {
        capacity.saturating_mul(2).max(4).max(required)
    }
}

fn allocation_cost<T>(old: usize, new: usize) -> usize {
    if old == new {
        0
    } else {
        new.saturating_mul(size_of::<T>())
    }
}

impl ValueBuilder<'_> {
    /// Reserve the complete pair and its storage before publishing either ID.
    fn add_entries(
        &mut self,
        addresses: &[RemoteAddress],
        parent: Option<ValueIndex>,
    ) -> Result<ValueIndex, StopReason> {
        let required = self
            .entries
            .len()
            .checked_add(addresses.len())
            .ok_or(StopReason::StorageLimit)?;
        let node_cap = grow_capacity(self.entries.capacity(), required);
        let path_cap = grow_capacity(self.paths.capacity(), required);
        let storage = allocation_cost::<ValueEntry>(self.entries.capacity(), node_cap)
            .saturating_add(allocation_cost::<Path>(self.paths.capacity(), path_cap));
        self.budget.charge(CaptureLimits {
            work: 0,
            storage,
            occurrences: addresses.len(),
        })?;
        self.entries
            .try_reserve_exact(node_cap.saturating_sub(self.entries.len()))
            .map_err(|_| StopReason::StorageLimit)?;
        self.paths
            .try_reserve_exact(path_cap.saturating_sub(self.paths.len()))
            .map_err(|_| StopReason::StorageLimit)?;
        let first = ValueIndex::new(self.entries.len());
        let depth = parent.map_or(0, |id| self.paths[id.index()].depth + 1);
        // Initialize each placeholder in the table without a full entry copy.
        self.entries.resize_with(required, || {
            ValueEntry::Simple(SimpleValue::Status(ValueStatus::Unavailable(
                StopReason::WorkLimit,
            )))
        });
        for address in addresses {
            self.paths.push(Path {
                address: *address,
                parent,
                depth,
            });
        }
        Ok(first)
    }

    fn is_cycle(&self, id: ValueIndex) -> bool {
        let path = &self.paths[id.index()];
        let mut parent = path.parent;
        while let Some(id) = parent {
            let ancestor = &self.paths[id.index()];
            if ancestor.address == path.address {
                return true;
            }
            parent = ancestor.parent;
        }
        false
    }

    fn set_unavailable(&mut self, id: ValueIndex, reason: StopReason) {
        self.entries[id.index()] =
            ValueEntry::Simple(SimpleValue::Status(ValueStatus::Unavailable(reason)));
    }

    fn fill_entry(&mut self, id: ValueIndex, cached: &CachedObject, depth_cut: bool) {
        let type_bytes = cached.info.type_name.value.len();
        match &cached.value {
            CachedValue::Scalar(value) => {
                if self.budget.reserve_storage(scalar_payload_bytes(value)) {
                    self.entries[id.index()] = ValueEntry::Simple(value.clone());
                } else {
                    self.set_unavailable(id, StopReason::StorageLimit);
                }
            }
            CachedValue::Children { prefix, omitted } => {
                if !self.budget.reserve_storage(type_bytes) {
                    self.set_unavailable(id, StopReason::StorageLimit);
                    return;
                }
                self.entries[id.index()] = ValueEntry::Children {
                    kind: cached.info.kind,
                    type_name: cached.info.type_name.clone(),
                    items: Vec::new(),
                    omitted: omitted.combine(prefix.len()),
                };
                if !depth_cut && self.fill_child(id, cached) {
                    let capacity = grow_capacity(self.pending.capacity(), self.pending.len() + 1);
                    if self.budget.reserve_storage(allocation_cost::<ValueIndex>(
                        self.pending.capacity(),
                        capacity,
                    )) && self
                        .pending
                        .try_reserve_exact(capacity.saturating_sub(self.pending.len()))
                        .is_ok()
                    {
                        self.pending.push(id);
                    }
                }
            }
        }
    }

    /// Append one logical child. Return whether another child remains to be tried.
    fn fill_child(&mut self, id: ValueIndex, cached: &CachedObject) -> bool {
        let CachedValue::Children { prefix, omitted } = &cached.value else {
            return false;
        };
        let ValueEntry::Children { items, .. } = &mut self.entries[id.index()] else {
            return false;
        };
        let Some(edge) = prefix.get(items.len()) else {
            return false;
        };
        // Charge every attempted turn, including one that cannot admit its child.
        if !self.budget.charge_work(1) {
            return false;
        }
        let capacity = grow_capacity(items.capacity(), items.len() + 1);
        let name_bytes = match edge {
            ChildAddresses::Attribute { label, .. } => {
                label.value.len().saturating_mul(size_of::<u32>())
            }
            _ => 0,
        };
        if !self.budget.reserve_storage(
            allocation_cost::<ChildItem>(items.capacity(), capacity).saturating_add(name_bytes),
        ) || items
            .try_reserve_exact(capacity.saturating_sub(items.len()))
            .is_err()
        {
            return false;
        }
        let next = match edge {
            ChildAddresses::Value(address) | ChildAddresses::Attribute { value: address, .. } => {
                self.add_entries(&[*address], Some(id))
            }
            ChildAddresses::KeyValue { key, value } => self.add_entries(&[*key, *value], Some(id)),
        };
        let Ok(child) = next else {
            return false;
        };
        // add_entries can reallocate the table, so borrow the parent again.
        let ValueEntry::Children {
            items,
            omitted: missing,
            ..
        } = &mut self.entries[id.index()]
        else {
            unreachable!("a child reservation does not change its parent");
        };
        items.push(match edge {
            ChildAddresses::Value(_) => ChildItem::Value(child),
            ChildAddresses::KeyValue { .. } => ChildItem::KeyValue {
                key: child,
                value: ValueIndex::new(child.index() + 1),
            },
            ChildAddresses::Attribute { label, .. } => ChildItem::Attr {
                label: label.clone(),
                value: child,
            },
        });
        // Always start from the observation, never an earlier output omission.
        *missing = omitted.combine(prefix.len() - items.len());
        items.len() < prefix.len()
    }

    fn fill_pending(&mut self, cache: &FxHashMap<RemoteAddress, CachedObject>) {
        let mut pending = std::mem::take(&mut self.pending);
        while !pending.is_empty() {
            pending.retain(|&id| {
                let cached = &cache[&self.paths[id.index()].address];
                self.fill_child(id, cached)
            });
        }
        // Retain the allocation for the next depth. Every growth stays charged.
        self.pending = pending;
    }
}

/// The adapter receives no display width or color option.
pub(in crate::objects) fn capture<P: ProcessMemory, A: ObjectReader<P>>(
    handle: &P,
    adapter: &mut A,
    root: RemoteAddress,
    policy: CapturePolicy,
    budget: &CaptureBudget,
) -> Result<CapturedValue, StopReason> {
    let mut builder = ValueBuilder {
        entries: Vec::new(),
        paths: Vec::new(),
        pending: Vec::new(),
        budget,
    };
    let root_id = builder.add_entries(&[root], None)?;
    let mut cache = FxHashMap::<RemoteAddress, CachedObject>::default();
    let mut layer_start = 0;
    while layer_start < builder.entries.len() {
        // First admit one child per parent in this layer. Appended children wait
        // until every parent has finished its rounds before their own reads.
        let layer_end = builder.entries.len();
        for next in layer_start..layer_end {
            let id = ValueIndex::new(next);
            // A true ancestor cycle takes priority at the depth boundary.
            if builder.is_cycle(id) {
                builder.entries[id.index()] =
                    ValueEntry::Simple(SimpleValue::Status(ValueStatus::Recursion));
                continue;
            }
            let address = builder.paths[id.index()].address;
            let depth = builder.paths[id.index()].depth;
            debug_assert!(depth <= policy.max_depth);
            if !budget.charge_work(1) {
                builder.set_unavailable(id, StopReason::WorkLimit);
                continue;
            }
            if let Some(cached) = cache.get(&address) {
                builder.fill_entry(id, cached, depth == policy.max_depth);
                continue;
            }
            if let Err(reason) = reserve_hash_entries(&mut cache, 1, budget) {
                builder.set_unavailable(id, reason);
                continue;
            }
            budget.take_denial();
            let info = match adapter.read_info(handle, address) {
                Ok(info) => info,
                Err(_) => {
                    let reason = budget.take_denial().unwrap_or(StopReason::ReadError);
                    let failure = CachedObject {
                        info: ObjectInfo {
                            kind: ValueKind::Generic,
                            type_name: CapturedPart::complete(Vec::new()),
                            can_have_children: false,
                        },
                        value: CachedValue::Scalar(SimpleValue::Status(ValueStatus::Unavailable(
                            reason,
                        ))),
                    };
                    builder.fill_entry(id, &failure, false);
                    cache.insert(address, failure);
                    continue;
                }
            };
            // A depth cut affects this output record, not the cached object.
            if info.can_have_children && depth == policy.max_depth {
                if budget.reserve_storage(info.type_name.value.len()) {
                    builder.entries[id.index()] = ValueEntry::Children {
                        kind: info.kind,
                        type_name: info.type_name,
                        items: Vec::new(),
                        omitted: MissingData::Unverified(StopReason::DepthLimit),
                    };
                } else {
                    builder.set_unavailable(id, StopReason::StorageLimit);
                }
                continue;
            }
            let value = if info.can_have_children {
                let arity = if info.kind == ValueKind::Dict { 2 } else { 1 };
                let child_cap = if info.kind == ValueKind::Generic {
                    policy.max_attributes
                } else {
                    policy.max_children
                };
                let cap = child_cap.min(budget.remaining().occurrences / arity);
                read_children(handle, adapter, address, &info, cap, budget)
            } else {
                read_scalar(handle, adapter, address, &info, budget)
            };
            let cached = CachedObject { info, value };
            builder.fill_entry(id, &cached, false);
            cache.insert(address, cached);
        }
        builder.fill_pending(&cache);
        layer_start = layer_end;
    }
    Ok(CapturedValue::from_capture(root_id, builder.entries))
}

fn read_children<P: ProcessMemory, A: ObjectReader<P>>(
    handle: &P,
    adapter: &mut A,
    address: RemoteAddress,
    info: &ObjectInfo,
    cap: usize,
    budget: &CaptureBudget,
) -> CachedValue {
    let mut prefix = Vec::new();
    let mut cursor = match adapter.open_children(handle, address, info) {
        Ok(Some(cursor)) => cursor,
        Ok(None) if info.kind == ValueKind::Generic => {
            return read_scalar(handle, adapter, address, info, budget)
        }
        Ok(None) => {
            return CachedValue::Children {
                prefix,
                omitted: MissingData::Unverified(StopReason::InvalidData),
            };
        }
        Err(_) => {
            return CachedValue::Children {
                prefix,
                omitted: MissingData::Unverified(
                    budget.take_denial().unwrap_or(StopReason::ReadError),
                ),
            };
        }
    };
    let count = cursor.exact_count();
    let omitted = loop {
        // The exact-cap end/lookahead is the same charged, failable operation.
        if !budget.charge_work(1) {
            break MissingData::Unverified(StopReason::WorkLimit);
        }
        match cursor.next(handle, budget) {
            Ok(Some(_edge)) if prefix.len() == cap => {
                let missing_count = count
                    .and_then(|total| total.checked_sub(prefix.len()))
                    .filter(|count| *count > 0);
                break missing_count.map_or(MissingData::Unknown, MissingData::Count);
            }
            Ok(Some(edge)) => {
                let capacity = grow_capacity(prefix.capacity(), prefix.len() + 1);
                if !budget.reserve_storage(allocation_cost::<ChildAddresses>(
                    prefix.capacity(),
                    capacity,
                )) {
                    break MissingData::Unverified(StopReason::StorageLimit);
                }
                if prefix
                    .try_reserve_exact(capacity.saturating_sub(prefix.len()))
                    .is_err()
                {
                    break MissingData::Unverified(StopReason::StorageLimit);
                }
                prefix.push(edge);
            }
            Ok(None) => {
                let completion = cursor.completion();
                break if completion == MissingData::None
                    && count.is_some_and(|count| count != prefix.len())
                {
                    MissingData::Unverified(StopReason::InvalidData)
                } else {
                    completion
                };
            }
            Err(_) => {
                break MissingData::Unverified(
                    budget.take_denial().unwrap_or(StopReason::ReadError),
                );
            }
        }
    };
    if info.kind == ValueKind::Generic && prefix.is_empty() && omitted == MissingData::None {
        read_scalar(handle, adapter, address, info, budget)
    } else {
        CachedValue::Children { prefix, omitted }
    }
}

fn read_scalar<P: ProcessMemory, A: ObjectReader<P>>(
    handle: &P,
    adapter: &mut A,
    address: RemoteAddress,
    info: &ObjectInfo,
    budget: &CaptureBudget,
) -> CachedValue {
    CachedValue::Scalar(
        adapter
            .read_scalar(handle, address, info)
            .unwrap_or_else(|_| {
                SimpleValue::Status(ValueStatus::Unavailable(
                    budget.take_denial().unwrap_or(StopReason::ReadError),
                ))
            }),
    )
}

// Shared strings need no clone allocation, but every occurrence reserves its
// logical payload size so aliases cannot exceed the downstream format allowance.
fn scalar_payload_bytes(value: &SimpleValue) -> usize {
    match value {
        SimpleValue::Str(value) => value.value.len().saturating_mul(size_of::<u32>()),
        SimpleValue::Bytes(value) => value.value.len(),
        SimpleValue::Path {
            type_name, path, ..
        } => type_name
            .value
            .len()
            .saturating_add(path.value.len().saturating_mul(size_of::<u32>())),
        SimpleValue::Addr { type_name, .. } => type_name.value.len(),
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects::capture::ChildReader;
    use chronon_test_support::MockProcess;

    enum Source {
        Int(i64),
        Text(crate::preview::PythonString),
        Generic(Vec<usize>),
        Opaque,
        List(Vec<usize>),
        Dict(Vec<(usize, usize)>),
        FailedEnd(Vec<usize>),
        Failure,
    }
    struct Reader {
        source: Vec<Source>,
        info_reads: Vec<usize>,
        scalars: usize,
        child_reads: usize,
    }
    struct Cursor {
        items: std::vec::IntoIter<ChildAddresses>,
        fail_end: bool,
        count: usize,
    }
    impl<P: ProcessMemory> ChildReader<P> for Cursor {
        fn exact_count(&self) -> Option<usize> {
            Some(self.count)
        }
        fn next(&mut self, _: &P, _: &CaptureBudget) -> crate::Result<Option<ChildAddresses>> {
            let next = self.items.next();
            if next.is_none() && self.fail_end {
                return Err(crate::Error::InvalidData("end read failed".into()));
            }
            Ok(next)
        }
    }
    impl<P: ProcessMemory> ObjectReader<P> for Reader {
        fn read_info(&mut self, _: &P, address: RemoteAddress) -> crate::Result<ObjectInfo> {
            let i = address.as_usize();
            self.info_reads[i] += 1;
            let (kind, can_have_children) = match &self.source[i] {
                Source::Int(_) => (ValueKind::Int, false),
                Source::Text(_) => (ValueKind::String, false),
                Source::Generic(_) | Source::Opaque => (ValueKind::Generic, true),
                Source::List(_) | Source::FailedEnd(_) => (ValueKind::List, true),
                Source::Dict(_) => (ValueKind::Dict, true),
                Source::Failure => return Err(crate::Error::InvalidData("summary failed".into())),
            };
            Ok(ObjectInfo {
                kind,
                type_name: CapturedPart::complete(Vec::new()),
                can_have_children,
            })
        }
        fn open_children(
            &mut self,
            _: &P,
            address: RemoteAddress,
            _: &ObjectInfo,
        ) -> crate::Result<Option<Box<dyn ChildReader<P>>>> {
            self.child_reads += 1;
            let (items, fail_end) = match &self.source[address.as_usize()] {
                Source::List(items) | Source::Generic(items) => (
                    items
                        .iter()
                        .map(|id| ChildAddresses::single(RemoteAddress::new(*id)))
                        .collect::<Vec<_>>(),
                    false,
                ),
                Source::FailedEnd(items) => (
                    items
                        .iter()
                        .map(|id| ChildAddresses::single(RemoteAddress::new(*id)))
                        .collect::<Vec<_>>(),
                    true,
                ),
                Source::Dict(items) => (
                    items
                        .iter()
                        .map(|(key, value)| {
                            ChildAddresses::pair(
                                RemoteAddress::new(*key),
                                RemoteAddress::new(*value),
                            )
                        })
                        .collect::<Vec<_>>(),
                    false,
                ),
                _ => return Ok(None),
            };
            Ok(Some(Box::new(Cursor {
                count: items.len(),
                items: items.into_iter(),
                fail_end,
            })))
        }
        fn read_scalar(
            &mut self,
            _: &P,
            address: RemoteAddress,
            _: &ObjectInfo,
        ) -> crate::Result<SimpleValue> {
            self.scalars += 1;
            match &self.source[address.as_usize()] {
                Source::Int(value) => Ok(SimpleValue::Int(*value)),
                Source::Text(value) => Ok(SimpleValue::Str(CapturedPart::complete(value.clone()))),
                Source::Opaque | Source::Generic(_) => Ok(SimpleValue::Addr {
                    type_name: CapturedPart::complete(b"object".to_vec()),
                    addr: address.as_usize(),
                }),
                _ => unreachable!(),
            }
        }
    }
    fn reader(source: Vec<Source>) -> Reader {
        Reader {
            info_reads: vec![0; source.len()],
            source,
            scalars: 0,
            child_reads: 0,
        }
    }
    fn budget(occurrences: usize) -> CaptureBudget {
        CaptureBudget::new(CaptureLimits {
            work: 1_000_000,
            storage: 8 << 20,
            occurrences,
        })
    }
    fn policy(depth: usize, children: usize) -> CapturePolicy {
        CapturePolicy {
            max_depth: depth,
            max_children: children,
            max_attributes: children,
        }
    }
    fn run(reader: &mut Reader, policy: CapturePolicy, budget: &CaptureBudget) -> CapturedValue {
        capture(
            &MockProcess::new(0),
            reader,
            RemoteAddress::new(0),
            policy,
            budget,
        )
        .unwrap()
    }
    fn coverage(preview: &CapturedValue, id: usize) -> MissingData {
        match preview.entry(ValueIndex::new(id)).unwrap() {
            ValueEntry::Children { omitted, .. } => *omitted,
            _ => panic!("expected composite"),
        }
    }

    #[test]
    fn aliases_use_separate_nodes_but_read_each_object_once() {
        let mut reader = reader(vec![
            Source::List(vec![1, 1]),
            Source::List(vec![2, 2]),
            Source::Int(7),
        ]);
        let budget = budget(20);
        let preview = run(&mut reader, policy(4, 10), &budget);
        assert_eq!(preview.len(), 7);
        assert_eq!(budget.used().occurrences, 7);
        assert_eq!(reader.info_reads, vec![1, 1, 1]);
        assert_eq!(reader.scalars, 1);
        assert_valid(&preview);
    }

    #[test]
    fn pair_reservation_never_uses_the_last_single_credit() {
        let mut reader = reader(vec![
            Source::Dict(vec![(1, 2)]),
            Source::Int(1),
            Source::Int(2),
        ]);
        let budget = budget(2);
        let preview = run(&mut reader, policy(4, 10), &budget);
        assert_eq!(preview.len(), 1);
        assert_eq!(budget.used().occurrences, 1);
        assert_eq!(coverage(&preview, 0), MissingData::Count(1));
        assert_eq!(reader.info_reads, vec![1, 0, 0]);
    }

    #[test]
    fn cycle_detection_precedes_the_depth_cut() {
        let mut reader = reader(vec![Source::List(vec![1]), Source::List(vec![0])]);
        let preview = run(&mut reader, policy(2, 10), &budget(10));
        assert_eq!(
            preview.entry(ValueIndex::new(2)),
            Some(&ValueEntry::Simple(SimpleValue::Status(
                ValueStatus::Recursion
            )))
        );
    }

    #[test]
    fn a_failed_end_probe_never_becomes_complete() {
        let mut reader = reader(vec![Source::FailedEnd(vec![1]), Source::Int(5)]);
        let preview = run(&mut reader, policy(4, 1), &budget(10));
        assert_eq!(
            coverage(&preview, 0),
            MissingData::Unverified(StopReason::ReadError)
        );
        assert_eq!(
            preview.entry(ValueIndex::new(1)),
            Some(&ValueEntry::Simple(SimpleValue::Int(5)))
        );
    }

    #[test]
    fn exact_cap_confirms_end_but_more_items_show_a_remainder() {
        let mut exact = reader(vec![Source::List(vec![1]), Source::Int(5)]);
        assert_eq!(
            coverage(&run(&mut exact, policy(4, 1), &budget(10)), 0),
            MissingData::None
        );
        let mut more = reader(vec![Source::List(vec![1, 1]), Source::Int(5)]);
        assert_eq!(
            coverage(&run(&mut more, policy(4, 1), &budget(10)), 0),
            MissingData::Count(1)
        );
    }

    #[test]
    fn failed_reads_are_cached_without_erasing_the_child() {
        let mut reader = reader(vec![Source::List(vec![1, 1]), Source::Failure]);
        let preview = run(&mut reader, policy(4, 10), &budget(10));
        assert_eq!(preview.len(), 3);
        assert_eq!(reader.info_reads, vec![1, 1]);
        for id in [1, 2] {
            assert_eq!(
                preview.entry(ValueIndex::new(id)),
                Some(&ValueEntry::Simple(SimpleValue::Status(
                    ValueStatus::Unavailable(StopReason::ReadError)
                )))
            );
        }
    }

    #[test]
    fn generic_depth_cut_does_not_open_an_attribute_cursor() {
        let mut reader = reader(vec![Source::Generic(vec![1]), Source::Int(3)]);
        let preview = run(&mut reader, policy(0, 10), &budget(10));
        assert_eq!(reader.child_reads, 0);
        assert_eq!(reader.scalars, 0);
        assert_eq!(
            coverage(&preview, 0),
            MissingData::Unverified(StopReason::DepthLimit)
        );
    }

    #[test]
    fn proven_empty_generic_uses_an_opaque_scalar() {
        for source in [Source::Generic(Vec::new()), Source::Opaque] {
            let mut reader = reader(vec![source]);
            let preview = run(&mut reader, policy(3, 10), &budget(10));
            assert!(matches!(
                preview.entry(preview.root()),
                Some(ValueEntry::Simple(SimpleValue::Addr { .. }))
            ));
            assert_eq!(reader.child_reads, 1);
            assert_eq!(reader.scalars, 1);
        }
    }

    #[test]
    fn shared_strings_still_reserve_each_occurrences_presentation_size() {
        let mut reader = reader(vec![
            Source::List(vec![1, 1, 1]),
            Source::Text(crate::preview::PythonString::from("x".repeat(4096))),
        ]);
        let budget = CaptureBudget::new(CaptureLimits {
            work: 1_000_000,
            storage: 40_000,
            occurrences: 20,
        });
        let preview = run(&mut reader, policy(4, 10), &budget);
        let strings = (1..preview.len())
            .filter(|id| {
                matches!(
                    preview.entry(ValueIndex::new(*id)),
                    Some(ValueEntry::Simple(SimpleValue::Str(_)))
                )
            })
            .count();
        assert!(strings > 0 && strings < 3);
        assert!(budget.used().storage >= strings * 4096 * size_of::<u32>());
        assert_eq!(reader.scalars, 1);
    }

    #[test]
    fn a_shorter_alias_preserves_known_missing_prefix_evidence() {
        let mut reader = reader(vec![
            Source::List(vec![1, 1]),
            Source::List(vec![2, 3, 4]),
            Source::Int(2),
            Source::Int(3),
            Source::Int(4),
        ]);
        let preview = run(&mut reader, policy(4, 10), &budget(6));
        assert_eq!(preview.len(), 6);
        assert_eq!(coverage(&preview, 1), MissingData::Count(1));
        assert_eq!(coverage(&preview, 2), MissingData::Count(2));
        assert_eq!(reader.info_reads, vec![1, 1, 1, 1, 0]);
        assert_eq!(reader.child_reads, 2);
    }

    fn children(preview: &CapturedValue, id: usize) -> &[ChildItem] {
        match preview.entry(ValueIndex::new(id)).unwrap() {
            ValueEntry::Children { items, .. } => items,
            _ => panic!("expected children"),
        }
    }

    fn integers(preview: &CapturedValue, id: usize) -> Vec<i64> {
        children(preview, id)
            .iter()
            .map(|item| {
                let ChildItem::Value(child) = item else {
                    panic!("expected list item");
                };
                let Some(ValueEntry::Simple(SimpleValue::Int(value))) = preview.entry(*child)
                else {
                    panic!("expected integer");
                };
                *value
            })
            .collect()
    }

    fn assert_valid(preview: &CapturedValue) {
        let entries = (0..preview.len())
            .map(|index| preview.entry(ValueIndex::new(index)).unwrap().clone())
            .collect();
        assert!(CapturedValue::new(preview.root(), entries).is_ok());
    }

    #[test]
    fn each_sibling_gets_a_child_before_the_first_gets_another() {
        let mut reader = reader(vec![
            Source::List(vec![1, 2]),
            Source::List(vec![3, 4]),
            Source::List(vec![5]),
            Source::Int(1),
            Source::Int(2),
            Source::Int(3),
        ]);
        let preview = run(&mut reader, policy(3, 10), &budget(5));
        assert_eq!(integers(&preview, 1), vec![1]);
        assert_eq!(integers(&preview, 2), vec![3]);
        assert_eq!(coverage(&preview, 1), MissingData::Count(1));
        assert_eq!(coverage(&preview, 2), MissingData::None);
        assert_eq!(reader.info_reads, vec![1, 1, 1, 1, 0, 1]);
        assert_valid(&preview);
    }

    #[test]
    fn completed_siblings_leave_the_remaining_slots_for_others() {
        for order in [vec![1, 2], vec![2, 1]] {
            let mut reader = reader(vec![
                Source::List(order.clone()),
                Source::List(vec![3]),
                Source::List(vec![4, 5, 6]),
                Source::Int(1),
                Source::Int(2),
                Source::Int(3),
                Source::Int(4),
            ]);
            let preview = run(&mut reader, policy(3, 10), &budget(7));
            for (offset, address) in order.into_iter().enumerate() {
                let expected = if address == 1 { vec![1] } else { vec![2, 3, 4] };
                assert_eq!(integers(&preview, offset + 1), expected);
                assert_eq!(coverage(&preview, offset + 1), MissingData::None);
            }
            assert_eq!(preview.len(), 7);
            assert_valid(&preview);
        }
    }

    #[test]
    fn an_unaffordable_pair_leaves_the_last_slot_for_a_single_child() {
        let mut reader = reader(vec![
            Source::List(vec![1, 2]),
            Source::Dict(vec![(3, 4), (5, 6)]),
            Source::List(vec![7, 8, 9]),
            Source::Int(10),
            Source::Int(11),
            Source::Int(20),
            Source::Int(21),
            Source::Int(30),
            Source::Int(31),
            Source::Int(32),
        ]);
        let preview = run(&mut reader, policy(3, 10), &budget(7));
        assert_eq!(children(&preview, 1).len(), 1);
        let ChildItem::KeyValue { key, value } = children(&preview, 1)[0] else {
            panic!("expected intact dictionary pair");
        };
        assert_eq!(
            preview.entry(key),
            Some(&ValueEntry::Simple(SimpleValue::Int(10)))
        );
        assert_eq!(
            preview.entry(value),
            Some(&ValueEntry::Simple(SimpleValue::Int(11)))
        );
        assert_eq!(integers(&preview, 2), vec![30, 31]);
        assert_eq!(coverage(&preview, 1), MissingData::Count(1));
        assert_eq!(coverage(&preview, 2), MissingData::Count(1));
        assert_eq!(preview.len(), 7);
        assert_valid(&preview);
    }

    #[test]
    fn rounds_do_not_erase_failed_end_evidence_from_aliases() {
        let mut reader = reader(vec![
            Source::List(vec![1, 1]),
            Source::FailedEnd(vec![2, 3]),
            Source::Int(7),
            Source::Int(8),
        ]);
        let preview = run(&mut reader, policy(3, 10), &budget(6));
        assert_eq!(integers(&preview, 1), vec![7, 8]);
        assert_eq!(integers(&preview, 2), vec![7]);
        for id in [1, 2] {
            assert_eq!(
                coverage(&preview, id),
                MissingData::Unverified(StopReason::ReadError)
            );
        }
        assert_eq!(reader.child_reads, 2);
        assert_valid(&preview);
    }

    #[test]
    fn denied_pending_storage_keeps_the_first_child_and_its_omissions() {
        let storage = 4 * (size_of::<ValueEntry>() + size_of::<Path>() + size_of::<ChildItem>());
        let budget = CaptureBudget::new(CaptureLimits {
            work: 100,
            storage,
            occurrences: 10,
        });
        let mut builder = ValueBuilder {
            entries: Vec::new(),
            paths: Vec::new(),
            pending: Vec::new(),
            budget: &budget,
        };
        let root = builder.add_entries(&[RemoteAddress::new(0)], None).unwrap();
        let cached = CachedObject {
            info: ObjectInfo {
                kind: ValueKind::List,
                type_name: CapturedPart::complete(Vec::new()),
                can_have_children: true,
            },
            value: CachedValue::Children {
                prefix: vec![
                    ChildAddresses::single(RemoteAddress::new(1)),
                    ChildAddresses::single(RemoteAddress::new(2)),
                ],
                omitted: MissingData::None,
            },
        };
        builder.fill_entry(root, &cached, false);
        assert!(builder.pending.is_empty());
        assert_eq!(builder.pending.capacity(), 0);
        let preview = CapturedValue::from_capture(root, builder.entries);
        assert_eq!(children(&preview, 0).len(), 1);
        assert_eq!(coverage(&preview, 0), MissingData::Count(1));
        assert_eq!(budget.used().storage, storage);
        assert_valid(&preview);
    }

    #[test]
    fn list_rounds_keep_prefixes_and_balance_unfinished_siblings() {
        for a in 0..=4 {
            for b in 0..=4 {
                for c in 0..=4 {
                    let lengths = [a, b, c];
                    for cap in 4..=5 + a + b + c {
                        let mut source = vec![Source::List(vec![1, 2, 3])];
                        let mut address = 4;
                        for len in lengths {
                            source.push(Source::List((address..address + len).collect()));
                            address += len;
                        }
                        for (parent, len) in lengths.into_iter().enumerate() {
                            source.extend((0..len).map(|n| Source::Int((parent * 10 + n) as i64)));
                        }
                        let mut reader = reader(source);
                        let preview = run(&mut reader, policy(3, 10), &budget(cap));
                        assert_eq!(preview.len(), cap.min(4 + a + b + c));
                        let counts =
                            std::array::from_fn::<_, 3, _>(|i| children(&preview, i + 1).len());
                        for (parent, len) in lengths.into_iter().enumerate() {
                            let got = counts[parent];
                            let expected: Vec<_> =
                                (0..got).map(|n| (parent * 10 + n) as i64).collect();
                            assert_eq!(integers(&preview, parent + 1), expected);
                            assert_eq!(
                                coverage(&preview, parent + 1),
                                MissingData::None.combine(len - got)
                            );
                            if got < len {
                                assert!(counts.iter().all(|&other| other <= got + 1));
                            }
                        }
                        assert_valid(&preview);
                    }
                }
            }
        }
    }

    #[test]
    fn rounds_finish_with_valid_data_under_combined_limits() {
        for work in [0, 1, 2, 4, 8, 16, 32, 64, 128] {
            for storage in [0, 128, 256, 512, 1024, 2048, 4096, 8192] {
                for occurrences in 0..=12 {
                    let limits = CaptureLimits {
                        work,
                        storage,
                        occurrences,
                    };
                    let budget = CaptureBudget::new(limits);
                    let mut reader = reader(vec![
                        Source::List(vec![1, 2, 1]),
                        Source::FailedEnd(vec![3, 4, 5]),
                        Source::Dict(vec![(3, 4), (4, 5)]),
                        Source::Int(3),
                        Source::Int(4),
                        Source::Int(5),
                    ]);
                    let result = capture(
                        &MockProcess::new(0),
                        &mut reader,
                        RemoteAddress::new(0),
                        policy(3, 10),
                        &budget,
                    );
                    if let Ok(preview) = result {
                        assert_valid(&preview);
                        assert_eq!(preview.len(), budget.used().occurrences);
                    }
                    let used = budget.used();
                    assert!(
                        used.work <= work
                            && used.storage <= storage
                            && used.occurrences <= occurrences
                    );
                    assert!(reader.info_reads.iter().all(|&count| count <= 1));
                }
            }
        }
    }

    #[test]
    fn no_root_credit_means_no_object_read() {
        let mut reader = reader(vec![Source::Int(4)]);
        let result = capture(
            &MockProcess::new(0),
            &mut reader,
            RemoteAddress::new(0),
            policy(4, 10),
            &budget(0),
        );
        assert_eq!(result, Err(StopReason::OccurrenceLimit));
        assert_eq!(reader.info_reads, vec![0]);
    }

    #[test]
    fn cached_alias_uses_its_own_layer_depth() {
        let mut reader = reader(vec![
            Source::List(vec![1, 2]),
            Source::List(vec![3]),
            Source::List(vec![1]),
            Source::Int(7),
        ]);
        let preview = run(&mut reader, policy(2, 10), &budget(20));
        assert_eq!(preview.len(), 5);
        assert_eq!(integers(&preview, 1), vec![7]);
        assert_eq!(coverage(&preview, 1), MissingData::None);
        assert_eq!(
            children(&preview, 2),
            &[ChildItem::Value(ValueIndex::new(4))]
        );
        assert!(children(&preview, 4).is_empty());
        assert_eq!(coverage(&preview, 4), MissingData::Count(1));
        assert_eq!(reader.info_reads, vec![1, 1, 1, 1]);
        assert_eq!(reader.child_reads, 3);
        assert_eq!(reader.scalars, 1);
        assert_valid(&preview);
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn tight_storage_keeps_string_contents() {
        // Smaller records previously admitted five empty slots at this limit.
        let mut reader = reader(vec![
            Source::List(vec![1, 2]),
            Source::List(vec![3, 4, 5]),
            Source::List(vec![6, 7]),
            Source::Text("🦀 café".into()),
            Source::Text("e\u{301}".into()),
            Source::Text("👩\u{200d}💻".into()),
            Source::Text("界".into()),
            Source::Text("hello".into()),
        ]);
        let budget = CaptureBudget::new(CaptureLimits {
            work: 1_000_000,
            storage: 3_232,
            occurrences: 4_096,
        });
        let preview = run(&mut reader, policy(3, 16), &budget);
        assert_eq!(preview.len(), 4);
        assert_eq!(children(&preview, 1).len(), 1);
        assert!(children(&preview, 2).is_empty());
        assert_eq!(coverage(&preview, 1), MissingData::Count(2));
        assert_eq!(coverage(&preview, 2), MissingData::Count(2));
        assert_eq!(
            preview.entry(ValueIndex::new(3)),
            Some(&ValueEntry::Simple(SimpleValue::Str(
                CapturedPart::complete("🦀 café".into(),)
            )))
        );
        assert_eq!(
            budget.used(),
            CaptureLimits {
                work: 19,
                storage: 2_712,
                occurrences: 4,
            }
        );
        assert_valid(&preview);
    }
}
