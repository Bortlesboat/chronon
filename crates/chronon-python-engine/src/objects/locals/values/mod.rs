//! Read Python values into typed, owned records.
//!
//! Target readers have no terminal width, color, or formatting callbacks.
//!
mod dict;
mod float;
mod object;
mod object_slots;
mod paths;
mod remote_array;
mod sequence;
mod set;
mod type_object;

use crate::objects::capture::{
    capture, reserve_hash_entries, CaptureBudget, CaptureLimits, CapturePolicy, ChildAddresses,
    ChildReader, ObjectInfo, ObjectReader, ValueKind,
};
use crate::objects::reading::{read_py_bytes_preview, read_py_long};
use crate::objects::unicode::read_py_unicode_preview;
use crate::offsets::{
    PyDebugOffsets, PY_TPFLAGS_BYTES_SUBCLASS, PY_TPFLAGS_DICT_SUBCLASS, PY_TPFLAGS_HEAPTYPE,
    PY_TPFLAGS_LIST_SUBCLASS, PY_TPFLAGS_LONG_SUBCLASS, PY_TPFLAGS_TUPLE_SUBCLASS,
    PY_TPFLAGS_TYPE_SUBCLASS, PY_TPFLAGS_UNICODE_SUBCLASS,
};
use crate::preview::{
    CapturedPart, CapturedValue, MissingData, PythonString, SimpleValue, StopReason,
};
use chronon_process::{ProcessMemory, RemoteAddress, RemoteRead};
use rustc_hash::FxHashMap as HashMap;

use dict::DictCursor;
use sequence::PtrSequenceCursor;
pub(super) use sequence::{read_tuple_items, read_tuple_len};
use set::SetCursor;
use type_object::{read_object_type_addr, read_type_name, TypeInfo};

#[derive(Clone)]
/// Classification data shared by every object with the same Python type.
struct CachedTypeMetadata {
    /// Classification shared by instances of this type.
    kind: ValueKind,
    /// Bounded Python type name, or empty when subclass flags suffice.
    type_name: CapturedPart<Vec<u8>>,
    /// Target type address, flags, and layout facts used by object readers.
    type_info: TypeInfo,
}

#[derive(Default)]
/// Metadata retained while capturing one thread stack.
///
/// Cached objects belong to each value capture. Only facts stable for a
/// Python type or descriptor type persist across frames.
pub(super) struct ValueCache {
    /// Metadata keyed by target type-object address for this thread stack.
    type_metadata: HashMap<RemoteAddress, CachedTypeMetadata>,
    /// Descriptor type pointers and classifications shared across frames.
    descriptor_types: object_slots::DescriptorTypeCache,
}

impl ValueCache {
    /// Create a frame reader using the stack caches.
    ///
    /// Read root type pointers together after the first root record is added.
    pub(super) fn reader<'a, P: ProcessMemory>(
        &'a mut self,
        handle: &'a P,
        offsets: &'a PyDebugOffsets,
        policy: ValuePolicy,
        roots: &'a [RemoteAddress],
        budget: &'a CaptureBudget,
    ) -> ValueReader<'a, P> {
        let adapter = PythonObjectReader {
            offsets,
            policy,
            budget,
            object_type_cache: HashMap::default(),
            prefetch_roots: Some(roots),
            type_metadata: &mut self.type_metadata,
            path_flavor_cache: HashMap::default(),
            object_attrs: object::ObjectAttrCache::new(&mut self.descriptor_types),
        };
        ValueReader {
            handle,
            adapter,
            budget,
        }
    }
}
fn nonnegative_size(value: isize, field: &'static str) -> crate::Result<usize> {
    usize::try_from(value).map_err(|_| crate::Error::InvalidData(format!("negative {field}")))
}

#[derive(Debug, Clone, PartialEq)]
/// One variable: its name, captured value, and argument flag.
pub struct Variable {
    /// Binding name with remote-read truncation retained for display.
    name: CapturedPart<PythonString>,
    /// Captured value table, with explicit unavailable values.
    value: CapturedValue,
    /// Whether this fast-local slot precedes the code object's argument boundary.
    is_argument: bool,
}

impl Variable {
    #[must_use]
    pub fn new(name: CapturedPart<PythonString>, value: CapturedValue, is_argument: bool) -> Self {
        Self {
            name,
            value,
            is_argument,
        }
    }

    #[must_use]
    pub fn name(&self) -> &CapturedPart<PythonString> {
        &self.name
    }

    #[must_use]
    pub fn value(&self) -> &CapturedValue {
        &self.value
    }

    #[must_use]
    pub const fn is_argument(&self) -> bool {
        self.is_argument
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
/// Select compact or expanded, but still bounded, local previews.
pub enum LocalRenderMode {
    /// Compact values with dunder attributes and globals filtered.
    Normal,
    /// Larger bounded values with dunder attributes and globals included.
    Verbose,
}

/// Mode-dependent capture limits for one frame.
///
/// Normal mode keeps conservative values that yield a compact preview. Verbose
/// uses much larger but still finite values.
#[derive(Clone, Copy)]
pub(super) struct ValuePolicy {
    /// Codepoints or octets read for one scalar.
    max_value_chars: usize,
    /// Codepoints read for a binding, attribute, or dict-key name.
    pub(super) max_name_chars: usize,
    /// Children captured per container.
    max_container_items: usize,
    /// Attributes kept per object before the rest are omitted.
    max_object_attrs: usize,
    /// Attribute candidates scanned per object (dict entries + descriptors).
    max_scanned_attrs: usize,
    /// Output records reserved for one variable.
    max_occurrences: usize,
    /// Nesting depth expanded before eliding deeper values with `...`.
    max_depth: usize,
    /// Maximum bindings rendered for a mapping-backed namespace (module globals,
    /// class bodies) before the rest are omitted. Bounds a legitimately huge
    /// module so it cannot produce unbounded output.
    max_frame_bindings: usize,
    /// Maximum bindings scanned.
    max_scanned_frame_bindings: usize,
    /// The render mode this policy was created for.
    pub(super) render_mode: LocalRenderMode,
}

impl ValuePolicy {
    /// Conservative limits for `--locals` (normal mode): a compact preview.
    const NORMAL: Self = Self {
        max_value_chars: 256,
        max_name_chars: 96,
        max_container_items: 16,
        max_object_attrs: 10,
        max_scanned_attrs: 40,
        max_occurrences: 16_384,
        max_depth: 3,
        max_frame_bindings: 16 * 1024,
        max_scanned_frame_bindings: 64 * 1024,
        render_mode: LocalRenderMode::Normal,
    };

    /// Limits for `--locals=verbose`. The limits stay finite so corrupt lengths,
    /// pathological containers, and interpreter bookkeeping cannot exhaust
    /// memory or stall a dump. Depth stays at the normal cap, so a value nested
    /// past it still shows `...`.
    const VERBOSE: Self = Self {
        max_value_chars: 1 << 20, // 1 MiB of codepoints/octets
        max_name_chars: 64 * 1024,
        max_container_items: 16_384,
        max_object_attrs: 16_384,
        max_scanned_attrs: 65_536,
        max_occurrences: 131_072,
        max_depth: 3,
        max_frame_bindings: 64 * 1024,
        max_scanned_frame_bindings: 256 * 1024,
        render_mode: LocalRenderMode::Verbose,
    };

    /// The compact preview used to render each entry of a mapping-backed
    /// namespace (module globals, class bodies). Derived from the active policy
    /// but tightened so a single wide module cannot dominate the dump; verbose
    /// keeps the full policy so globals are shown like any other value.
    #[must_use]
    fn for_mapping_entries(self) -> Self {
        match self.render_mode {
            LocalRenderMode::Verbose => self,
            LocalRenderMode::Normal => Self {
                max_value_chars: 160,
                max_container_items: 8,
                max_object_attrs: 4,
                max_scanned_attrs: 16,
                max_depth: 2,
                ..self
            },
        }
    }

    #[must_use]
    pub(super) const fn for_mode(render_mode: LocalRenderMode) -> Self {
        match render_mode {
            LocalRenderMode::Verbose => Self::VERBOSE,
            LocalRenderMode::Normal => Self::NORMAL,
        }
    }

    pub(super) fn value_limits(self) -> CaptureLimits {
        CaptureLimits {
            work: if self.render_mode == LocalRenderMode::Verbose {
                128 << 20
            } else {
                32 << 20
            },
            storage: if self.render_mode == LocalRenderMode::Verbose {
                128 << 20
            } else {
                32 << 20
            },
            occurrences: self.max_occurrences,
        }
    }

    pub(super) fn frame_limits(self) -> CaptureLimits {
        match self.render_mode {
            LocalRenderMode::Normal => CaptureLimits::NORMAL_DUMP,
            LocalRenderMode::Verbose => CaptureLimits::VERBOSE_DUMP,
        }
    }

    fn object_attr_limits(self) -> object::ObjectAttrLimits {
        object::ObjectAttrLimits::new(
            self.max_object_attrs,
            self.max_scanned_attrs,
            self.max_name_chars,
        )
    }

    fn show_dunders(self) -> bool {
        match self.render_mode {
            LocalRenderMode::Normal => false,
            LocalRenderMode::Verbose => true,
        }
    }
}

/// Bitmask covering all subclass flag bits we check.
const SUBCLASS_MASK: u64 = PY_TPFLAGS_LONG_SUBCLASS
    | PY_TPFLAGS_LIST_SUBCLASS
    | PY_TPFLAGS_TUPLE_SUBCLASS
    | PY_TPFLAGS_BYTES_SUBCLASS
    | PY_TPFLAGS_UNICODE_SUBCLASS
    | PY_TPFLAGS_DICT_SUBCLASS;
/// Maximum codepoints read for a cached Python type name.
const MAX_TYPE_NAME_CHARS: usize = 96;

/// Capture bindings under the caller's shared ledger.
pub(super) struct ValueReader<'a, P: ProcessMemory> {
    handle: &'a P,
    adapter: PythonObjectReader<'a>,
    budget: &'a CaptureBudget,
}

impl<P: ProcessMemory> ValueReader<'_, P> {
    pub(super) fn capture(&mut self, addr: RemoteAddress) -> Result<CapturedValue, StopReason> {
        let policy = self.adapter.policy;
        self.budget.begin_value(policy.value_limits());
        // Object facts belong to one value capture. Type facts retain stack scope.
        self.adapter.object_attrs.clear_values();
        let result = capture(
            self.handle,
            &mut self.adapter,
            addr,
            CapturePolicy {
                max_depth: policy.max_depth,
                max_children: policy.max_container_items,
                max_attributes: policy.max_object_attrs,
            },
            self.budget,
        );
        self.budget.end_value();
        result
    }
}

/// Capture visible namespace entries and retain failed or incomplete coverage.
pub(super) fn read_mapping_bindings<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    mapping_addr: RemoteAddress,
    render_policy: &ValuePolicy,
    state: &mut ValueCache,
    budget: &CaptureBudget,
) -> crate::Result<(Vec<Variable>, MissingData)> {
    if !is_dict_like(handle, offsets, mapping_addr, budget)? {
        return Ok((Vec::new(), MissingData::Unverified(StopReason::InvalidData)));
    }
    let policy = render_policy.for_mapping_entries();
    let mut cursor = DictCursor::new(handle, offsets, mapping_addr)?
        .with_scan_limit(policy.max_scanned_frame_bindings);
    let mut reader = state.reader(handle, offsets, policy, &[], budget);
    let mut bindings = Vec::new();
    let omitted = loop {
        let entry = match cursor.next(handle, budget) {
            Ok(Some(entry)) => entry,
            Ok(None) => break <DictCursor as ChildReader<P>>::completion(&cursor),
            Err(_) => {
                break MissingData::Unverified(
                    budget.take_denial().unwrap_or(StopReason::ReadError),
                );
            }
        };
        let ChildAddresses::KeyValue { key, value } = entry else {
            continue;
        };
        let name = match type_object::read_name_identity(handle, offsets, key, budget) {
            Ok(Some(name)) => name,
            Ok(None) => continue, // Non-string keys are not namespace bindings.
            Err(_) => {
                break MissingData::Unverified(
                    budget.take_denial().unwrap_or(StopReason::ReadError),
                );
            }
        };
        if !policy.show_dunders() && object::is_dunder_name(&name) {
            continue;
        }
        // The lookahead applies the same visibility filter as stored entries.
        if bindings.len() == policy.max_frame_bindings {
            break MissingData::Unknown;
        }
        if bindings.len() == bindings.capacity() {
            let capacity = bindings
                .capacity()
                .saturating_mul(2)
                .max(4)
                .min(policy.max_frame_bindings);
            if !budget.reserve_storage(capacity.saturating_mul(std::mem::size_of::<Variable>())) {
                break MissingData::Unverified(StopReason::StorageLimit);
            }
            bindings.reserve_exact(capacity - bindings.len());
        }
        let name = name.into_prefix(policy.max_name_chars);
        if !budget.reserve_storage(name.value.len().saturating_mul(std::mem::size_of::<u32>())) {
            break MissingData::Unverified(StopReason::StorageLimit);
        }
        let value = match reader.capture(value) {
            Ok(value) => value,
            Err(reason) => break MissingData::Unverified(reason),
        };
        bindings.push(Variable::new(name, value, false));
    };
    Ok((bindings, omitted))
}

fn storage_error(_: StopReason) -> crate::Error {
    crate::Error::InvalidData("capture cache storage exhausted".into())
}

fn reserve_storage(budget: &CaptureBudget, bytes: usize) -> crate::Result<()> {
    if budget.reserve_storage(bytes) {
        Ok(())
    } else {
        Err(crate::Error::InvalidData(
            "capture storage exhausted".into(),
        ))
    }
}

fn is_dict_like<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
    budget: &CaptureBudget,
) -> crate::Result<bool> {
    let Some(type_addr) = read_object_type_addr(handle, offsets, addr)? else {
        return Ok(false);
    };
    classify_type(handle, offsets, type_addr, budget).map(|(kind, _)| kind == ValueKind::Dict)
}

/// Read remote Python objects for occurrence capture.
///
/// Object-address caches last for one frame. Type and descriptor metadata are
/// borrowed from [`ValueCache`] and therefore remain available across frames.
struct PythonObjectReader<'a> {
    /// Layout offsets for the target Python runtime.
    offsets: &'a PyDebugOffsets,
    /// Read and display limits shared by this frame's values.
    policy: ValuePolicy,
    budget: &'a CaptureBudget,
    /// Instance address to type address; `None` records an absent type pointer.
    object_type_cache: HashMap<RemoteAddress, Option<RemoteAddress>>,
    // Run the batch only after capture has reserved its first root record.
    prefetch_roots: Option<&'a [RemoteAddress]>,
    /// Stack-scoped metadata borrowed by target type-object address.
    type_metadata: &'a mut HashMap<RemoteAddress, CachedTypeMetadata>,
    /// Type-object address to detected pathlib flavor, including negative results.
    path_flavor_cache: HashMap<RemoteAddress, Option<paths::PathType>>,
    /// Per-value attributes backed by stack-scoped descriptor facts.
    object_attrs: object::ObjectAttrCache<'a>,
}

impl PythonObjectReader<'_> {
    /// Fetches type pointers for distinct, non-null roots in one vectored read.
    ///
    /// Failure leaves the cache empty so later reads use the normal path.
    fn prefetch_object_types<P: ProcessMemory>(&mut self, handle: &P, addrs: &[RemoteAddress]) {
        let allocation = addrs.len().saturating_mul(
            std::mem::size_of::<RemoteAddress>()
                + std::mem::size_of::<usize>()
                + std::mem::size_of::<RemoteRead<'_>>(),
        );
        if !self.budget.reserve_storage(allocation) {
            return;
        }
        let mut pending = addrs
            .iter()
            .copied()
            .filter(|addr| !addr.is_null())
            .collect::<Vec<_>>();
        pending.sort_unstable_by_key(|addr| addr.as_usize());
        pending.dedup();
        if pending.is_empty() {
            return;
        }

        let type_offset = self.offsets.pyobject.ob_type.as_usize();
        let mut type_bytes = vec![[0u8; std::mem::size_of::<usize>()]; pending.len()];
        let mut reads = Vec::with_capacity(pending.len());
        for (addr, buf) in pending.iter().zip(&mut type_bytes) {
            let Some(type_field) = addr.checked_add(type_offset) else {
                return;
            };
            reads.push(RemoteRead::new(type_field, buf));
        }
        if handle.read_vectored(&mut reads).is_err() {
            return;
        }

        if reserve_hash_entries(&mut self.object_type_cache, pending.len(), self.budget).is_err() {
            return;
        }
        for (addr, bytes) in pending.into_iter().zip(type_bytes) {
            let type_addr = RemoteAddress::new(usize::from_ne_bytes(bytes));
            self.object_type_cache
                .insert(addr, (!type_addr.is_null()).then_some(type_addr));
        }
    }

    /// Returns an object's type pointer, reading it once per frame.
    fn object_type_addr<P: ProcessMemory>(
        &mut self,
        handle: &P,
        addr: RemoteAddress,
    ) -> crate::Result<Option<RemoteAddress>> {
        if let Some(type_addr) = self.object_type_cache.get(&addr).copied() {
            return Ok(type_addr);
        }

        let type_addr = read_object_type_addr(handle, self.offsets, addr)?;
        reserve_hash_entries(&mut self.object_type_cache, 1, self.budget).map_err(storage_error)?;
        self.object_type_cache.insert(addr, type_addr);
        Ok(type_addr)
    }

    /// Returns the cached path implementation associated with a Python type.
    fn path_flavor_for<P: ProcessMemory>(
        &mut self,
        handle: &P,
        addr: RemoteAddress,
    ) -> crate::Result<Option<paths::PathType>> {
        let Some(type_addr) = self.object_type_addr(handle, addr)? else {
            return Ok(None);
        };
        if let Some(flavor) = self.path_flavor_cache.get(&type_addr).copied() {
            return Ok(flavor);
        }

        let flavor = paths::path_flavor_for_type(handle, self.offsets, type_addr, self.budget)?;
        reserve_hash_entries(&mut self.path_flavor_cache, 1, self.budget).map_err(storage_error)?;
        self.path_flavor_cache.insert(type_addr, flavor);
        Ok(flavor)
    }

    /// Returns classification and layout data, reading it once per type.
    fn type_metadata<P: ProcessMemory>(
        &mut self,
        handle: &P,
        type_addr: RemoteAddress,
    ) -> crate::Result<CachedTypeMetadata> {
        if let Some(metadata) = self.type_metadata.get(&type_addr) {
            reserve_storage(self.budget, metadata.type_name.value.len())?;
            return Ok(metadata.clone());
        }

        let type_info = TypeInfo::read_type(handle, self.offsets, type_addr)?;
        let (kind, type_name) =
            classify_type_from_info(handle, self.offsets, type_info, self.budget)?;
        let metadata = CachedTypeMetadata {
            kind,
            type_name,
            type_info,
        };
        reserve_hash_entries(self.type_metadata, 1, self.budget).map_err(storage_error)?;
        reserve_storage(self.budget, metadata.type_name.value.len())?;
        self.type_metadata.insert(type_addr, metadata.clone());
        Ok(metadata)
    }

    /// Resolves an object pointer to its cached type metadata.
    fn object_type_metadata<P: ProcessMemory>(
        &mut self,
        handle: &P,
        addr: RemoteAddress,
    ) -> crate::Result<Option<CachedTypeMetadata>> {
        self.object_type_addr(handle, addr)?
            .map(|type_addr| self.type_metadata(handle, type_addr))
            .transpose()
    }

    /// Capture semantic path data without display escapes.
    fn capture_path<P: ProcessMemory>(
        &mut self,
        handle: &P,
        addr: RemoteAddress,
        type_name: &CapturedPart<Vec<u8>>,
        max_chars: usize,
    ) -> crate::Result<Option<SimpleValue>> {
        match self.path_flavor_for(handle, addr)? {
            Some(flavor) => paths::read_path(
                handle,
                self.offsets,
                addr,
                type_name,
                flavor,
                max_chars,
                self.budget,
            ),
            None => Ok(None),
        }
    }

    /// Opens a cursor that combines slot and dictionary attributes.
    fn object_attr_cursor<P: ProcessMemory>(
        &mut self,
        handle: &P,
        addr: RemoteAddress,
        type_info: TypeInfo,
    ) -> crate::Result<Option<object::ObjectAttrCursor>> {
        object::ObjectAttrCursor::new(
            handle,
            self.offsets,
            addr,
            type_info,
            &mut self.object_attrs,
            self.policy.render_mode,
            self.policy.object_attr_limits(),
            self.budget,
        )
    }
}

impl<'a, P: ProcessMemory> ObjectReader<P> for PythonObjectReader<'a> {
    fn read_info(&mut self, handle: &P, addr: RemoteAddress) -> crate::Result<ObjectInfo> {
        if let Some(roots) = self.prefetch_roots.take() {
            self.prefetch_object_types(handle, roots);
        }
        if addr.is_null() {
            return Err(crate::Error::InvalidData("null Python value".into()));
        }

        let Some(CachedTypeMetadata {
            kind,
            mut type_name,
            type_info,
        }) = self.object_type_metadata(handle, addr)?
        else {
            return Err(crate::Error::InvalidData(
                "Python value has a null type".into(),
            ));
        };
        let can_have_children = match kind {
            ValueKind::List | ValueKind::Tuple | ValueKind::Dict | ValueKind::Set => true,
            ValueKind::Generic => {
                if type_info.flags & PY_TPFLAGS_TYPE_SUBCLASS != 0 {
                    type_name = read_type_name(
                        handle,
                        self.offsets,
                        addr,
                        MAX_TYPE_NAME_CHARS,
                        self.budget,
                    )
                    .unwrap_or(type_name);
                }
                self.path_flavor_for(handle, addr)?.is_none()
            }
            _ => false,
        };

        Ok(ObjectInfo {
            kind,
            type_name,
            can_have_children,
        })
    }

    fn open_children(
        &mut self,
        handle: &P,
        addr: RemoteAddress,
        info: &ObjectInfo,
    ) -> crate::Result<Option<Box<dyn ChildReader<P>>>> {
        let cursor_bytes = std::mem::size_of::<PtrSequenceCursor>()
            .max(std::mem::size_of::<DictCursor>())
            .max(std::mem::size_of::<SetCursor>())
            .max(std::mem::size_of::<object::ObjectAttrCursor>());
        reserve_storage(self.budget, cursor_bytes)?;
        let cursor: Option<Box<dyn ChildReader<P>>> = match info.kind {
            ValueKind::List => Some(Box::new(PtrSequenceCursor::list(
                handle,
                self.offsets,
                addr,
            )?)),
            ValueKind::Tuple => Some(Box::new(PtrSequenceCursor::tuple(
                handle,
                self.offsets,
                addr,
            )?)),
            ValueKind::Dict => Some(Box::new(DictCursor::new(handle, self.offsets, addr)?)),
            ValueKind::Set => Some(Box::new(SetCursor::new(handle, self.offsets, addr)?)),
            ValueKind::Generic => {
                let Some(metadata) = self.object_type_metadata(handle, addr)? else {
                    return Ok(None);
                };
                self.object_attr_cursor(handle, addr, metadata.type_info)?
                    .map(|cursor| Box::new(cursor) as Box<dyn ChildReader<P>>)
            }
            _ => None,
        };
        Ok(cursor)
    }

    fn read_scalar(
        &mut self,
        handle: &P,
        addr: RemoteAddress,
        info: &ObjectInfo,
    ) -> crate::Result<SimpleValue> {
        let max_units = self.policy.max_value_chars;
        match info.kind {
            ValueKind::None => Ok(SimpleValue::None),
            ValueKind::Bool => {
                read_py_long(handle, self.offsets, addr).map(|value| SimpleValue::Bool(value != 0))
            }
            ValueKind::Int => read_py_long(handle, self.offsets, addr).map(SimpleValue::Int),
            ValueKind::Float => float::read_scalar(handle, self.offsets, addr),
            ValueKind::String => {
                read_py_unicode_preview(handle, self.offsets, addr, max_units, self.budget)
                    .map(SimpleValue::Str)
            }
            ValueKind::Bytes => {
                read_py_bytes_preview(handle, self.offsets, addr, max_units).map(SimpleValue::Bytes)
            }
            _ => {
                if info.kind == ValueKind::Generic {
                    if let Some(value) =
                        self.capture_path(handle, addr, &info.type_name, max_units)?
                    {
                        return Ok(value);
                    }
                }
                if !self
                    .budget
                    .reserve_storage(info.type_name.value.len().max(6))
                {
                    return Err(crate::Error::InvalidData(
                        "type label exceeds capture storage".into(),
                    ));
                }
                Ok(SimpleValue::Addr {
                    type_name: if info.type_name.value.is_empty() {
                        CapturedPart::complete(b"object".to_vec())
                    } else {
                        info.type_name.clone()
                    },
                    addr: addr.as_usize(),
                })
            }
        }
    }
}

/// Classify a Python object by reading its type's tp_flags first, falling
/// back to tp_name only when flags are insufficient.  This avoids the extra
/// remote memory read for the type-name C string in the common case (int,
/// list, tuple, bytes, str, dict are all identifiable by their subclass
/// flag bits alone).
fn classify_type<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    type_ptr: RemoteAddress,
    budget: &CaptureBudget,
) -> crate::Result<(ValueKind, CapturedPart<Vec<u8>>)> {
    let type_info = TypeInfo::read_type(handle, offsets, type_ptr)?;
    classify_type_from_info(handle, offsets, type_info, budget)
}

fn classify_type_from_info<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    type_info: TypeInfo,
    budget: &CaptureBudget,
) -> crate::Result<(ValueKind, CapturedPart<Vec<u8>>)> {
    let type_ptr = type_info.addr;
    let flags = type_info.flags;

    let subclass_bits = flags & SUBCLASS_MASK;

    // Fast path: types identifiable purely by their subclass flag bit.
    // No tp_name read needed, saves one remote memory access per object.
    match subclass_bits {
        PY_TPFLAGS_LIST_SUBCLASS => {
            return Ok((ValueKind::List, CapturedPart::complete(Vec::new())))
        }
        PY_TPFLAGS_TUPLE_SUBCLASS => {
            return Ok((ValueKind::Tuple, CapturedPart::complete(Vec::new())))
        }
        PY_TPFLAGS_BYTES_SUBCLASS => {
            return Ok((ValueKind::Bytes, CapturedPart::complete(Vec::new())))
        }
        PY_TPFLAGS_UNICODE_SUBCLASS => {
            return Ok((ValueKind::String, CapturedPart::complete(Vec::new())));
        }
        PY_TPFLAGS_DICT_SUBCLASS => {
            return Ok((ValueKind::Dict, CapturedPart::complete(Vec::new())))
        }
        _ => {}
    }

    // Slow path: read tp_name for types that need it.
    // - LONG_SUBCLASS needs name to distinguish bool from int
    // - float, NoneType, set, frozenset have no subclass flag
    // - Generic/unknown types need the name for display
    let name = read_type_name(handle, offsets, type_ptr, MAX_TYPE_NAME_CHARS, budget)?;

    // Heap display names cannot establish a builtin layout.
    let static_type = flags & PY_TPFLAGS_HEAPTYPE == 0 && name.omitted == MissingData::None;
    if subclass_bits == PY_TPFLAGS_LONG_SUBCLASS {
        if flags & PY_TPFLAGS_HEAPTYPE == 0 && name.omitted.is_some() {
            return Err(crate::Error::InvalidData(
                "incomplete type identity cannot distinguish bool from int".into(),
            ));
        }
        let kind = if static_type && name.value == b"bool" {
            ValueKind::Bool
        } else {
            ValueKind::Int
        };
        return Ok((kind, name));
    }
    let kind = if static_type {
        match name.value.as_slice() {
            b"NoneType" => ValueKind::None,
            b"float" => ValueKind::Float,
            b"set" | b"frozenset" => ValueKind::Set,
            _ => ValueKind::Generic,
        }
    } else {
        ValueKind::Generic
    };
    Ok((kind, name))
}

/// CELL/FREE flags do not prove that MAKE_CELL has executed yet.
pub(super) fn cell_value<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    address: RemoteAddress,
    budget: &CaptureBudget,
) -> crate::Result<Option<RemoteAddress>> {
    let Some(info) = TypeInfo::read(handle, offsets, address)? else {
        return Err(crate::Error::InvalidData(
            "cell candidate has a null type".into(),
        ));
    };
    if info.flags & PY_TPFLAGS_HEAPTYPE != 0 {
        return Err(crate::Error::InvalidData(
            "initialized cell has a heap type".into(),
        ));
    }
    let name = read_type_name(handle, offsets, info.addr, 4, budget)?;
    if name.omitted != MissingData::None || name.value != b"cell" {
        return Err(crate::Error::InvalidData(
            "initialized cell has a different type".into(),
        ));
    }
    let payload_offset = offsets.pyobject.size.as_usize();
    if !info.contains_pointer_slot(payload_offset) {
        return Err(crate::Error::InvalidData(
            "cell payload exceeds object layout".into(),
        ));
    }
    let payload = handle.read_ptr(crate::types::checked_remote_add(address, payload_offset)?)?;
    Ok((!payload.is_null()).then_some(payload))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chronon_process::StructOffset;
    use chronon_test_support::MockProcess;

    #[test]
    fn scalar_classification_requires_supported_type_identity() {
        let mock = MockProcess::new(1);
        let mut offsets = crate::offsets::test_offsets();
        offsets.type_object.tp_name = StructOffset::new(24);
        offsets.type_object.tp_flags = StructOffset::new(40);
        offsets.type_object.tp_basicsize = Some(StructOffset::new(32));
        offsets.type_object.tp_dictoffset = Some(StructOffset::new(48));
        for (name, flags, expected) in [
            ("bool", PY_TPFLAGS_LONG_SUBCLASS | (1 << 9), ValueKind::Int),
            ("float", 1 << 9, ValueKind::Generic),
            ("NoneType", 1 << 9, ValueKind::Generic),
        ] {
            let mut ty = vec![0; 512];
            ty[24..32].copy_from_slice(&0x2000usize.to_ne_bytes());
            ty[32..40].copy_from_slice(&64isize.to_ne_bytes());
            ty[40..48].copy_from_slice(&flags.to_ne_bytes());
            mock.set_memory(0x1000, &ty);
            let mut bytes = vec![0; 128];
            bytes[..name.len()].copy_from_slice(name.as_bytes());
            mock.set_memory(0x2000, &bytes);
            let budget = CaptureBudget::new(CaptureLimits::NORMAL_DUMP);
            assert_eq!(
                classify_type(&mock, &offsets, RemoteAddress::new(0x1000), &budget)
                    .unwrap()
                    .0,
                expected
            );
            if name == "bool" {
                ty[40..48].copy_from_slice(&PY_TPFLAGS_LONG_SUBCLASS.to_ne_bytes());
                mock.set_memory(0x1000, &ty);
                mock.set_memory(0x2000, b"bool"); // No readable terminator.
                assert!(
                    classify_type(&mock, &offsets, RemoteAddress::new(0x1000), &budget).is_err()
                );
            }
        }
    }
}
