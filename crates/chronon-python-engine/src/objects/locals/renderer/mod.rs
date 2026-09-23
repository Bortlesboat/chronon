//! Internal local-value rendering for frame locals.
//!
//! This module classifies remote Python objects, plans bounded traversals for
//! container values, and renders repr-like summaries for `LocalsReader`.
//!
mod dict;
mod float;
mod object;
mod object_slots;
mod printers;
mod remote_array;
mod sequence;
mod set;
mod type_object;

use crate::objects::graph::{
    ChildCursor, CursorItem, GraphAdapter, GraphPlanner, NodeKind, NodeSummary, PreviewBuilder,
    TraversalQuota,
};
use crate::objects::reading::{read_py_bytes_preview, read_py_long};
use crate::objects::unicode::{read_py_unicode_preview, read_py_unicode_raw};
use crate::offsets::{
    PyDebugOffsets, PY_TPFLAGS_BYTES_SUBCLASS, PY_TPFLAGS_DICT_SUBCLASS, PY_TPFLAGS_LIST_SUBCLASS,
    PY_TPFLAGS_LONG_SUBCLASS, PY_TPFLAGS_TUPLE_SUBCLASS, PY_TPFLAGS_UNICODE_SUBCLASS,
};
use crate::preview::{AtomKind, Bounded, Preview, ScalarPreview, Sentinel};
use chronon_process::{ProcessMemory, RemoteAddress, RemoteRead};
use rustc_hash::FxHashMap as HashMap;

use dict::{read_dict_nentries_hint, DictCursor};
use sequence::{read_list_len, PtrSequenceCursor};
pub(super) use sequence::{read_tuple_items, read_tuple_len};
use set::{read_set_used_hint, SetCursor};
use type_object::{read_object_type_addr, read_type_name, TypeInfo};

#[derive(Clone)]
/// Classification data shared by every object with the same Python type.
struct CachedTypeMetadata {
    /// Renderer classification shared by instances of this type.
    kind: NodeKind,
    /// Bounded Python type name, or empty when subclass flags suffice.
    type_name: String,
    /// Target type address, flags, and layout facts used by object readers.
    type_info: TypeInfo,
}

#[derive(Default)]
/// Metadata retained while the frames of one thread stack are rendered.
///
/// Per-object caches still belong to each renderer. Only facts stable for a
/// Python type or descriptor type persist across frames.
pub(super) struct RenderState {
    /// Metadata keyed by target type-object address for this thread stack.
    type_metadata: HashMap<RemoteAddress, CachedTypeMetadata>,
    /// Descriptor type pointers and classifications shared across frame renders.
    descriptor_types: object_slots::DescriptorTypeCache,
}

impl RenderState {
    /// Creates a frame-scoped renderer backed by the stack-scoped caches.
    ///
    /// Root type pointers are fetched together before graph traversal begins.
    pub(super) fn renderer<'a, P: ProcessMemory>(
        &'a mut self,
        handle: &'a P,
        offsets: &'a PyDebugOffsets,
        policy: RenderPolicy,
        roots: &[RemoteAddress],
    ) -> Renderer<'a, P> {
        let quota = TraversalQuota::new(
            policy.max_nodes,
            policy.max_edges,
            policy.max_depth,
            policy.max_container_items,
            policy.max_scanned_attrs,
        );
        let mut adapter = PythonGraphAdapter {
            offsets,
            policy,
            object_type_cache: HashMap::default(),
            type_metadata: &mut self.type_metadata,
            path_flavor_cache: HashMap::default(),
            path_repr_cache: HashMap::default(),
            object_attrs: object::ObjectAttrCache::new(&mut self.descriptor_types),
        };
        adapter.prefetch_object_types(handle, roots);
        Renderer {
            handle,
            adapter,
            quota,
            frame_nodes: 0,
        }
    }
}
fn nonnegative_size(value: isize, field: &'static str) -> crate::Result<usize> {
    usize::try_from(value).map_err(|_| crate::Error::InvalidData(format!("negative {field}")))
}

#[derive(Debug, Clone, PartialEq)]
/// One rendered local or namespace binding.
pub struct LocalBinding {
    /// Binding name with remote-read truncation retained for display.
    pub name: Bounded<String>,
    /// Bounded value tree or an unknown sentinel after a read failure.
    pub value: Preview,
    /// Classification used to choose the value's display form.
    pub kind: NodeKind,
    /// Whether this fast-local slot precedes the code object's argument boundary.
    pub is_argument: bool,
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

/// Mode-dependent render limits shared by the readers for one frame.
///
/// Normal mode keeps conservative values that yield a compact preview. Verbose
/// uses much larger but still finite values.
#[derive(Clone, Copy)]
pub(super) struct RenderPolicy {
    /// Codepoints/octets read for a single scalar value (str/bytes/repr).
    max_value_chars: usize,
    /// Codepoints read for a binding, attribute, or dict-key name.
    pub(super) max_name_chars: usize,
    /// Children rendered per container (list/tuple/dict/set).
    max_container_items: usize,
    /// Attributes emitted per object before it is elided with `...`.
    max_object_attrs: usize,
    /// Attribute candidates scanned per object (dict entries + descriptors).
    max_scanned_attrs: usize,
    /// Slotted attributes read per object.
    max_slot_attrs: usize,
    /// Nodes visited while planning a single value's graph.
    max_nodes: usize,
    /// Edges visited while planning a single value's graph.
    max_edges: usize,
    /// Nesting depth expanded before eliding deeper values with `...`.
    max_depth: usize,
    /// Total nodes budgeted across every value in one frame. Once exhausted, the
    /// remaining bindings are dropped and the frame is flagged truncated so the
    /// CLI shows a "more locals omitted" marker.
    max_frame_nodes: usize,
    /// Maximum bindings rendered for a mapping-backed namespace (module globals,
    /// class bodies) before the rest are omitted. Bounds a legitimately huge
    /// module so it cannot produce unbounded output.
    max_frame_bindings: usize,
    /// Maximum bindings scanned.
    max_scanned_frame_bindings: usize,
    /// The render mode this policy was created for.
    pub(super) render_mode: LocalRenderMode,
}

impl RenderPolicy {
    /// Conservative limits for `--locals` (normal mode): a compact preview.
    const NORMAL: Self = Self {
        max_value_chars: 256,
        max_name_chars: 96,
        max_container_items: 16,
        max_object_attrs: 10,
        max_scanned_attrs: 40,
        max_slot_attrs: 64,
        max_nodes: 16_384,
        max_edges: 32_768,
        max_depth: 3,
        max_frame_nodes: 262_144,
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
        max_slot_attrs: 16_384,
        max_nodes: 131_072,
        max_edges: 262_144,
        max_depth: 3,
        max_frame_nodes: 2_097_152,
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

    fn object_attr_limits(self) -> object::ObjectAttrLimits {
        object::ObjectAttrLimits::new(
            self.max_object_attrs,
            self.max_scanned_attrs,
            self.max_slot_attrs,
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

/// Renders all bindings for one frame under a shared node budget.
///
/// Each call to [`Self::render`] adds to the frame total. Create a new renderer
/// for the next frame.
pub(super) struct Renderer<'a, P: ProcessMemory> {
    /// Target memory reader borrowed for this frame render.
    handle: &'a P,
    /// Object readers and caches reused during planning and formatting.
    adapter: PythonGraphAdapter<'a>,
    /// Per-value limits, reduced by the remaining frame budget before planning.
    quota: TraversalQuota,
    /// Nodes charged across all values attempted in this frame.
    frame_nodes: usize,
}

impl<'a, P: ProcessMemory> Renderer<'a, P> {
    /// Whether the per-frame node budget has been spent. Callers stop rendering
    /// further bindings once this is true and flag the frame truncated so the CLI
    /// shows a "more locals omitted" marker.
    #[must_use]
    pub(super) fn frame_budget_exhausted(&self) -> bool {
        self.frame_nodes >= self.adapter.policy.max_frame_nodes
    }

    /// Render one root while charging its visited nodes to the shared frame cap.
    ///
    /// Any planning error becomes a generic unknown preview after retaining the
    /// nodes already charged by the failed attempt. Formatting scalar failures
    /// also become unknown previews through [`PreviewBuilder`].
    pub(super) fn render(&mut self, addr: RemoteAddress) -> (NodeKind, Preview) {
        if addr.is_null() {
            return (
                NodeKind::None,
                Preview::Scalar(ScalarPreview::Atom {
                    text: "None".to_string(),
                    kind: AtomKind::Constant,
                }),
            );
        }

        // Cap this value's node budget to what the frame has left, so one huge
        // value cannot overrun the per-frame total.
        let mut quota = self.quota;
        quota.max_nodes = quota.max_nodes.min(
            self.adapter
                .policy
                .max_frame_nodes
                .saturating_sub(self.frame_nodes),
        );
        let mut planner = GraphPlanner::new(quota);
        let graph = match planner.plan(self.handle, &mut self.adapter, addr) {
            Ok(g) => g,
            Err(_) => {
                self.frame_nodes = self.frame_nodes.saturating_add(planner.visited_nodes());
                return (
                    NodeKind::Generic,
                    Preview::Scalar(ScalarPreview::Sentinel(Sentinel::Unknown)),
                );
            }
        };
        self.frame_nodes = self.frame_nodes.saturating_add(planner.visited_nodes());
        let root = addr;

        let kind = graph
            .nodes
            .get(&root)
            .map(|n| n.summary.kind)
            .unwrap_or(NodeKind::Generic);

        let mut builder = PreviewBuilder::new(self.quota.max_depth);
        let preview = builder.build(self.handle, &mut self.adapter, &graph, root);
        (kind, preview)
    }
}

/// Render a mapping's entries as bindings, returning whether the mapping held
/// more entries than were rendered (so the caller can flag the result as
/// truncated).
pub(super) fn render_mapping_bindings<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    mapping_addr: RemoteAddress,
    render_policy: &RenderPolicy,
    state: &mut RenderState,
) -> crate::Result<(Vec<LocalBinding>, bool)> {
    // We only know how to walk CPython dict storage here. Other mapping types
    // could execute Python code for iteration, so they intentionally degrade to
    // "no locals" instead of guessing at their internals.
    if !is_dict_like(handle, offsets, mapping_addr) {
        return Ok((Vec::new(), false));
    }

    // Each mapping entry is rendered with the compact per-entry policy so one
    // wide module cannot dominate the dump; the per-entry policy also includes the
    // name-length cap, per-frame node budget, and binding count.
    let policy = render_policy.for_mapping_entries();
    let max_bindings = policy.max_frame_bindings;

    let mut cursor = DictCursor::new(handle, offsets, mapping_addr)?
        .with_scan_limit(policy.max_scanned_frame_bindings);
    let mut renderer = state.renderer(handle, offsets, policy, &[]);
    let mut bindings = Vec::new();
    let mut omitted = false;

    while bindings.len() < max_bindings {
        // Stop once the frame's total node budget is spent; the remaining entries
        // are omitted and flagged so the CLI shows a truncation marker.
        if renderer.frame_budget_exhausted() {
            omitted = true;
            break;
        }

        let Some(entry) = cursor.next(handle)? else {
            omitted = cursor.is_incomplete();
            break;
        };
        let CursorItem::KeyValue {
            key: name_addr,
            value: value_addr,
        } = entry
        else {
            continue;
        };

        let Ok(name) = read_py_unicode_raw(handle, offsets, name_addr, policy.max_name_chars)
        else {
            continue;
        };
        if !policy.show_dunders() && object::is_dunder_name(&name) {
            continue;
        }

        let (kind, value) = renderer.render(value_addr);
        bindings.push(LocalBinding {
            name: Bounded::complete(name),
            value,
            kind,
            is_argument: false,
        });
    }

    if bindings.len() == max_bindings {
        omitted = cursor.next(handle)?.is_some() || cursor.is_incomplete();
    }

    Ok((bindings, omitted))
}

fn is_dict_like<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
) -> bool {
    let Ok(Some(type_addr)) = read_object_type_addr(handle, offsets, addr) else {
        return false;
    };
    classify_type(handle, offsets, type_addr)
        .map(|(kind, _)| kind == NodeKind::Dict)
        .unwrap_or(false)
}

/// Adapts remote Python objects to the generic graph traversal interface.
///
/// Object-address caches last for one frame. Type and descriptor metadata are
/// borrowed from [`RenderState`] and therefore remain available across frames.
struct PythonGraphAdapter<'a> {
    /// Layout offsets for the target Python runtime.
    offsets: &'a PyDebugOffsets,
    /// Read and display limits shared by this frame's values.
    policy: RenderPolicy,
    /// Instance address to type address; `None` records an absent type pointer.
    object_type_cache: HashMap<RemoteAddress, Option<RemoteAddress>>,
    /// Stack-scoped metadata borrowed by target type-object address.
    type_metadata: &'a mut HashMap<RemoteAddress, CachedTypeMetadata>,
    /// Type-object address to detected pathlib flavor, including negative results.
    path_flavor_cache: HashMap<RemoteAddress, Option<printers::PathFlavor>>,
    /// Instance address to bounded path preview reused within this frame.
    path_repr_cache: HashMap<RemoteAddress, Option<ScalarPreview>>,
    /// Frame-scoped slot values backed by stack-scoped descriptor facts.
    object_attrs: object::ObjectAttrCache<'a>,
}

impl PythonGraphAdapter<'_> {
    /// Fetches type pointers for distinct, non-null roots in one vectored read.
    ///
    /// Failure leaves the cache empty so later reads use the normal path.
    fn prefetch_object_types<P: ProcessMemory>(&mut self, handle: &P, addrs: &[RemoteAddress]) {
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

        self.object_type_cache.reserve(pending.len());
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
        self.object_type_cache.insert(addr, type_addr);
        Ok(type_addr)
    }

    /// Returns the cached path implementation associated with a Python type.
    fn path_flavor_for<P: ProcessMemory>(
        &mut self,
        handle: &P,
        addr: RemoteAddress,
        type_name: &str,
    ) -> crate::Result<Option<printers::PathFlavor>> {
        let Some(type_addr) = self.object_type_addr(handle, addr)? else {
            return Ok(None);
        };
        if let Some(flavor) = self.path_flavor_cache.get(&type_addr).copied() {
            return Ok(flavor);
        }

        let flavor = printers::path_flavor_for_type(handle, self.offsets, type_addr, type_name)?;
        self.path_flavor_cache.insert(type_addr, flavor);
        Ok(flavor)
    }

    /// Returns classification and layout data, reading it once per type.
    fn type_metadata<P: ProcessMemory>(
        &mut self,
        handle: &P,
        type_addr: RemoteAddress,
    ) -> crate::Result<CachedTypeMetadata> {
        if let Some(metadata) = self.type_metadata.get(&type_addr).cloned() {
            return Ok(metadata);
        }

        let type_info = TypeInfo::read_type(handle, self.offsets, type_addr)?;
        let (kind, type_name) = classify_type_from_info(handle, self.offsets, type_info)?;
        let metadata = CachedTypeMetadata {
            kind,
            type_name,
            type_info,
        };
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

    /// Returns a path preview, rendering it once per object in the frame.
    fn path_repr_for<P: ProcessMemory>(
        &mut self,
        handle: &P,
        addr: RemoteAddress,
        type_name: &str,
        max_chars: usize,
    ) -> crate::Result<Option<ScalarPreview>> {
        if let Some(cached) = self.path_repr_cache.get(&addr).cloned() {
            return Ok(cached);
        }

        let repr = match self.path_flavor_for(handle, addr, type_name)? {
            Some(flavor) => {
                printers::render_path(handle, self.offsets, addr, type_name, flavor, max_chars)?
            }
            None => None,
        };
        self.path_repr_cache.insert(addr, repr.clone());
        Ok(repr)
    }

    /// Estimates an object's child count using its attribute sources.
    fn object_attr_count_hint<P: ProcessMemory>(
        &mut self,
        handle: &P,
        addr: RemoteAddress,
        type_info: TypeInfo,
    ) -> crate::Result<Option<usize>> {
        object::read_attr_count_hint(
            handle,
            self.offsets,
            addr,
            type_info,
            &mut self.object_attrs,
            self.policy.object_attr_limits(),
        )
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
        )
    }
}

impl<'a, P: ProcessMemory> GraphAdapter<P> for PythonGraphAdapter<'a> {
    fn summarize(&mut self, handle: &P, addr: RemoteAddress) -> crate::Result<NodeSummary> {
        if addr.is_null() {
            return Ok(NodeSummary {
                kind: NodeKind::None,
                type_name: "NoneType".to_string(),
                child_count_hint: Some(0),
                is_expandable: false,
            });
        }

        let Some(CachedTypeMetadata {
            kind,
            mut type_name,
            type_info,
        }) = self.object_type_metadata(handle, addr)?
        else {
            return Ok(NodeSummary {
                kind: NodeKind::None,
                type_name: String::new(),
                child_count_hint: Some(0),
                is_expandable: false,
            });
        };
        let (child_count_hint, is_expandable) = match kind {
            NodeKind::List => (read_list_len(handle, self.offsets, addr).ok(), true),
            NodeKind::Tuple => (read_tuple_len(handle, self.offsets, addr).ok(), true),
            NodeKind::Dict => (
                read_dict_nentries_hint(handle, self.offsets, addr).ok(),
                true,
            ),
            NodeKind::Set => (read_set_used_hint(handle, self.offsets, addr).ok(), true),
            NodeKind::Generic => {
                if self
                    .path_repr_for(handle, addr, &type_name, self.policy.max_value_chars)
                    .ok()
                    .flatten()
                    .is_some()
                {
                    (None, false)
                } else if let Some(attr_count) = self
                    .object_attr_count_hint(handle, addr, type_info)
                    .ok()
                    .flatten()
                    .filter(|count| *count > 0)
                {
                    // Resolve the display name (metaclass/type-subclass aware) into
                    // `type_name` so the CLI can label the object without another read.
                    type_name = object::display_name(
                        handle,
                        self.offsets,
                        addr,
                        type_info,
                        &type_name,
                        MAX_TYPE_NAME_CHARS,
                    )
                    .unwrap_or_else(|_| type_name.clone());
                    (Some(attr_count), true)
                } else {
                    (None, false)
                }
            }
            _ => (None, false),
        };

        Ok(NodeSummary {
            kind,
            type_name,
            child_count_hint,
            is_expandable,
        })
    }

    fn open_children(
        &mut self,
        handle: &P,
        addr: RemoteAddress,
        summary: &NodeSummary,
    ) -> crate::Result<Option<Box<dyn ChildCursor<P>>>> {
        let cursor: Option<Box<dyn ChildCursor<P>>> = match summary.kind {
            NodeKind::List => Some(Box::new(PtrSequenceCursor::list(
                handle,
                self.offsets,
                addr,
            )?)),
            NodeKind::Tuple => Some(Box::new(PtrSequenceCursor::tuple(
                handle,
                self.offsets,
                addr,
            )?)),
            NodeKind::Dict => Some(Box::new(DictCursor::new(handle, self.offsets, addr)?)),
            NodeKind::Set => Some(Box::new(SetCursor::new(handle, self.offsets, addr)?)),
            NodeKind::Generic => {
                let Some(metadata) = self.object_type_metadata(handle, addr)? else {
                    return Ok(None);
                };
                self.object_attr_cursor(handle, addr, metadata.type_info)?
                    .map(|cursor| Box::new(cursor) as Box<dyn ChildCursor<P>>)
            }
            _ => None,
        };
        Ok(cursor)
    }

    fn build_scalar(
        &mut self,
        handle: &P,
        addr: RemoteAddress,
        summary: &NodeSummary,
    ) -> crate::Result<ScalarPreview> {
        let max_units = self.policy.max_value_chars;
        match summary.kind {
            NodeKind::None => Ok(ScalarPreview::Atom {
                text: "None".to_string(),
                kind: AtomKind::Constant,
            }),
            NodeKind::Bool => {
                read_py_long(handle, self.offsets, addr).map(|v| ScalarPreview::Atom {
                    text: if v != 0 { "True" } else { "False" }.to_string(),
                    kind: AtomKind::Constant,
                })
            }
            NodeKind::Int => {
                read_py_long(handle, self.offsets, addr).map(|v| ScalarPreview::Atom {
                    text: v.to_string(),
                    kind: AtomKind::Number,
                })
            }
            NodeKind::Float => float::build_scalar(handle, self.offsets, addr),
            NodeKind::String => read_py_unicode_preview(handle, self.offsets, addr, max_units)
                .map(ScalarPreview::Str),
            NodeKind::Bytes => read_py_bytes_preview(handle, self.offsets, addr, max_units)
                .map(ScalarPreview::Bytes),
            NodeKind::Generic
            | NodeKind::List
            | NodeKind::Tuple
            | NodeKind::Dict
            | NodeKind::Set => {
                if summary.kind == NodeKind::Generic {
                    if let Some(repr) = self
                        .path_repr_for(handle, addr, &summary.type_name, max_units)
                        .ok()
                        .flatten()
                    {
                        return Ok(repr);
                    }
                }
                let name = if summary.type_name.is_empty() {
                    "object"
                } else {
                    summary.type_name.as_str()
                };
                Ok(ScalarPreview::Addr {
                    type_name: name.to_string(),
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
) -> crate::Result<(NodeKind, String)> {
    let type_info = TypeInfo::read_type(handle, offsets, type_ptr)?;
    classify_type_from_info(handle, offsets, type_info)
}

fn classify_type_from_info<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    type_info: TypeInfo,
) -> crate::Result<(NodeKind, String)> {
    let type_ptr = type_info.addr;
    let flags = type_info.flags;

    let subclass_bits = flags & SUBCLASS_MASK;

    // Fast path: types identifiable purely by their subclass flag bit.
    // No tp_name read needed, saves one remote memory access per object.
    match subclass_bits {
        PY_TPFLAGS_LIST_SUBCLASS => return Ok((NodeKind::List, String::new())),
        PY_TPFLAGS_TUPLE_SUBCLASS => return Ok((NodeKind::Tuple, String::new())),
        PY_TPFLAGS_BYTES_SUBCLASS => return Ok((NodeKind::Bytes, String::new())),
        PY_TPFLAGS_UNICODE_SUBCLASS => return Ok((NodeKind::String, String::new())),
        PY_TPFLAGS_DICT_SUBCLASS => return Ok((NodeKind::Dict, String::new())),
        _ => {}
    }

    // Slow path: read tp_name for types that need it.
    // - LONG_SUBCLASS needs name to distinguish bool from int
    // - float, NoneType, set, frozenset have no subclass flag
    // - Generic/unknown types need the name for display
    let name = read_type_name(handle, offsets, type_ptr, MAX_TYPE_NAME_CHARS)?;

    if subclass_bits == PY_TPFLAGS_LONG_SUBCLASS {
        let kind = if name == "bool" {
            NodeKind::Bool
        } else {
            NodeKind::Int
        };
        return Ok((kind, name));
    }

    let kind = match name.as_str() {
        "NoneType" => NodeKind::None,
        "bool" => NodeKind::Bool,
        "float" => NodeKind::Float,
        "set" | "frozenset" => NodeKind::Set,
        "int" => NodeKind::Int,
        "list" => NodeKind::List,
        "tuple" => NodeKind::Tuple,
        "dict" => NodeKind::Dict,
        "bytes" => NodeKind::Bytes,
        "str" => NodeKind::String,
        _ => NodeKind::Generic,
    };
    Ok((kind, name))
}
