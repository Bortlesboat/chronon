//! Internal local-value rendering for frame locals.
//!
//! This module classifies remote Python objects, plans bounded traversals for
//! container values, and renders repr-like summaries for `LocalsReader`.
//!
mod dict;
mod float;
mod list;
mod object;
mod object_slots;
mod printers;
mod set;
mod tuple;
mod type_object;

use crate::objects::graph::{
    ChildCursor, CursorItem, GraphAdapter, GraphPlanner, NodeId, NodeKind, NodeSummary,
    PreviewBuilder, TraversalQuota, TraversalQuotaState,
};
use crate::objects::reading::{
    read_py_bytes_preview, read_py_long, read_py_str_preview, read_py_str_raw,
};
use crate::offsets::{
    PyDebugOffsets, PY_TPFLAGS_BYTES_SUBCLASS, PY_TPFLAGS_DICT_SUBCLASS, PY_TPFLAGS_LIST_SUBCLASS,
    PY_TPFLAGS_LONG_SUBCLASS, PY_TPFLAGS_TUPLE_SUBCLASS, PY_TPFLAGS_UNICODE_SUBCLASS,
};
use crate::preview::{AtomKind, Bounded, Preview, ScalarPreview, Sentinel};
use chronon_process::{ProcessMemory, RemoteAddress};
use std::cell::RefCell;
use std::collections::HashMap;

use dict::{read_dict_nentries_hint, DictCursor};
use list::{read_list_len, ListCursor};
use set::{read_set_used_hint, SetCursor};
use tuple::{read_tuple_len, TupleCursor};
use type_object::{read_object_type_addr, read_type_name, TypeInfo};

fn nonnegative_size(value: isize, field: &'static str) -> chronon_process::Result<usize> {
    usize::try_from(value)
        .map_err(|_| chronon_process::Error::InvalidData(format!("negative {field}")))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalBinding {
    pub name: Bounded<String>,
    pub value: Preview,
    pub kind: NodeKind,
    pub is_argument: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum LocalRenderMode {
    #[default]
    Normal,
    Verbose,
}

/// The single source of truth for every render limit, selected once per frame
/// from the [`LocalRenderMode`] and threaded through every reader — scalar and
/// name lengths, container/object/scanned/slot breadth, graph node/edge budgets,
/// and depth — so no reader keeps its own separate limit.
///
/// Normal mode keeps conservative values that yield a compact preview. Verbose
/// uses much larger — but still finite — values.
#[derive(Debug, Clone, Copy)]
pub struct RenderPolicy {
    /// Codepoints/octets read for a single scalar value (str/bytes/repr).
    pub max_value_chars: usize,
    /// Codepoints read for a binding, attribute, or dict-key name.
    pub max_name_chars: usize,
    /// Codepoints read for a type's `tp_name` (a fixed-buffer C-string read).
    pub max_type_name: usize,
    /// Children rendered per container (list/tuple/dict/set).
    pub max_container_items: usize,
    /// Attributes emitted per object before it is elided with `...`.
    pub max_object_attrs: usize,
    /// Attribute candidates scanned per object (dict entries + descriptors).
    pub max_scanned_attrs: usize,
    /// Slotted attributes read per object.
    pub max_slot_attrs: usize,
    /// Nodes visited while planning a single value's graph.
    pub max_nodes: usize,
    /// Edges visited while planning a single value's graph.
    pub max_edges: usize,
    /// Nesting depth expanded before eliding deeper values with `...`.
    pub max_depth: usize,
    /// Total nodes budgeted across every value in one frame. Once exhausted, the
    /// remaining bindings are dropped and the frame is flagged truncated so the
    /// CLI shows a "more locals omitted" marker.
    pub max_frame_nodes: usize,
    /// Maximum bindings rendered for a mapping-backed namespace (module globals,
    /// class bodies) before the rest are omitted. Bounds a legitimately huge
    /// module so it cannot produce unbounded output.
    pub max_frame_bindings: usize,
    /// Maximum bindings scanned.
    pub max_scanned_frame_bindings: usize,
    /// The render mode this policy was created for.
    pub render_mode: LocalRenderMode,
}

impl RenderPolicy {
    /// Conservative limits for `--locals` (normal mode): a compact preview.
    const NORMAL: Self = Self {
        max_value_chars: 256,
        max_name_chars: 96,
        max_type_name: 96,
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

    /// Limits for `--locals=verbose`: much larger, but every one still finite so
    /// a corrupt length, a pathological container, or the interpreter's own
    /// bookkeeping graph cannot exhaust memory or stall the dump. Depth stays at
    /// the normal cap so a value nested past it still shows `...`.
    const VERBOSE: Self = Self {
        max_value_chars: 1 << 20, // 1 MiB of codepoints/octets
        max_name_chars: 64 * 1024,
        max_type_name: 96,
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
    pub const fn for_mode(render_mode: LocalRenderMode) -> Self {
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

    pub fn show_dunders(self) -> bool {
        match self.render_mode {
            LocalRenderMode::Normal => false,
            LocalRenderMode::Verbose => true,
        }
    }
}

impl Default for RenderPolicy {
    fn default() -> Self {
        Self::NORMAL
    }
}

/// Bitmask covering all subclass flag bits we check.
const SUBCLASS_MASK: u64 = PY_TPFLAGS_LONG_SUBCLASS
    | PY_TPFLAGS_LIST_SUBCLASS
    | PY_TPFLAGS_TUPLE_SUBCLASS
    | PY_TPFLAGS_BYTES_SUBCLASS
    | PY_TPFLAGS_UNICODE_SUBCLASS
    | PY_TPFLAGS_DICT_SUBCLASS;

pub struct Renderer<'a, P: ProcessMemory> {
    pub handle: &'a P,
    pub offsets: &'a PyDebugOffsets,
    pub policy: RenderPolicy,
    quota: TraversalQuota,
    quota_state: TraversalQuotaState,
    frame_nodes: usize,
    object_type_cache: RefCell<HashMap<RemoteAddress, Option<RemoteAddress>>>,
    scalar_printer_cache: RefCell<HashMap<RemoteAddress, Option<printers::ScalarPrinter>>>,
    scalar_repr_cache: RefCell<HashMap<RemoteAddress, Option<ScalarPreview>>>,
    slot_attrs_cache: RefCell<HashMap<RemoteAddress, object_slots::SlotAttrRead>>,
}

impl<'a, P: ProcessMemory> Renderer<'a, P> {
    pub fn new(handle: &'a P, offsets: &'a PyDebugOffsets, policy: RenderPolicy) -> Self {
        let quota = TraversalQuota::new(
            policy.max_nodes,
            policy.max_edges,
            policy.max_depth,
            policy.max_container_items,
            policy.max_scanned_attrs,
        );
        Self {
            handle,
            offsets,
            policy,
            quota,
            quota_state: TraversalQuotaState::new(),
            frame_nodes: 0,
            object_type_cache: RefCell::new(HashMap::new()),
            scalar_printer_cache: RefCell::new(HashMap::new()),
            scalar_repr_cache: RefCell::new(HashMap::new()),
            slot_attrs_cache: RefCell::new(HashMap::new()),
        }
    }

    pub fn reset_quota_state(&mut self) {
        self.quota_state = TraversalQuotaState::new();
    }

    /// Whether the per-frame node budget has been spent. Callers stop rendering
    /// further bindings once this is true and flag the frame truncated so the CLI
    /// shows a "more locals omitted" marker.
    #[must_use]
    pub fn frame_budget_exhausted(&self) -> bool {
        self.frame_nodes >= self.policy.max_frame_nodes
    }

    pub fn render(&mut self, addr: RemoteAddress) -> (NodeKind, Preview) {
        if addr.is_null() {
            return (
                NodeKind::None,
                Preview::Scalar(ScalarPreview::Atom {
                    text: "None".to_string(),
                    kind: AtomKind::Constant,
                }),
            );
        }

        let adapter = PythonGraphAdapter {
            offsets: self.offsets,
            policy: self.policy,
            object_type_cache: &self.object_type_cache,
            scalar_printer_cache: &self.scalar_printer_cache,
            scalar_repr_cache: &self.scalar_repr_cache,
            slot_attrs_cache: &self.slot_attrs_cache,
        };
        // Cap this value's node budget to what the frame has left, so one huge
        // value cannot overrun the per-frame total.
        let mut quota = self.quota;
        quota.max_nodes = quota
            .max_nodes
            .min(self.policy.max_frame_nodes.saturating_sub(self.frame_nodes));
        let mut planner = GraphPlanner::with_state(quota, self.quota_state);
        let graph = match planner.plan(self.handle, &adapter, addr) {
            Ok(g) => g,
            Err(_) => {
                self.quota_state = planner.state();
                self.frame_nodes = self.frame_nodes.saturating_add(self.quota_state.nodes);
                return (
                    NodeKind::Generic,
                    Preview::Scalar(ScalarPreview::Sentinel(Sentinel::Unknown)),
                );
            }
        };
        self.quota_state = planner.state();
        self.frame_nodes = self.frame_nodes.saturating_add(self.quota_state.nodes);
        let root = graph
            .roots
            .first()
            .copied()
            .unwrap_or_else(|| NodeId::from(addr));

        let kind = graph
            .nodes
            .get(&root)
            .map(|n| n.summary.kind)
            .unwrap_or(NodeKind::Generic);

        let mut builder = PreviewBuilder::new(self.quota.max_depth);
        let preview = builder.build(self.handle, &adapter, &graph, root);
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
) -> chronon_process::Result<(Vec<LocalBinding>, bool)> {
    // We only know how to walk CPython dict storage here. Other mapping types
    // could execute Python code for iteration, so they intentionally degrade to
    // "no locals" instead of guessing at their internals.
    if !is_dict_like(handle, offsets, mapping_addr) {
        return Ok((Vec::new(), false));
    }

    // Each mapping entry is rendered with the compact per-entry policy so one
    // wide module cannot dominate the dump; the per-entry policy also carries the
    // name-length cap, per-frame node budget, and binding count.
    let policy = render_policy.for_mapping_entries();
    let max_bindings = policy.max_frame_bindings;

    let mut cursor = DictCursor::new(handle, offsets, mapping_addr)?
        .with_scan_limit(policy.max_scanned_frame_bindings);
    let mut renderer = Renderer::new(handle, offsets, policy);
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

        let Ok(name) = read_py_str_raw(handle, offsets, name_addr, policy.max_name_chars) else {
            continue;
        };
        if !policy.show_dunders() && object::is_dunder_name(&name) {
            continue;
        }

        renderer.reset_quota_state();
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
    let max_type_name = RenderPolicy::NORMAL.max_type_name;
    classify_type(handle, offsets, max_type_name, type_addr)
        .map(|(kind, _)| kind == NodeKind::Dict)
        .unwrap_or(false)
}

struct PythonGraphAdapter<'a> {
    offsets: &'a PyDebugOffsets,
    policy: RenderPolicy,
    object_type_cache: &'a RefCell<HashMap<RemoteAddress, Option<RemoteAddress>>>,
    scalar_printer_cache: &'a RefCell<HashMap<RemoteAddress, Option<printers::ScalarPrinter>>>,
    scalar_repr_cache: &'a RefCell<HashMap<RemoteAddress, Option<ScalarPreview>>>,
    slot_attrs_cache: &'a RefCell<HashMap<RemoteAddress, object_slots::SlotAttrRead>>,
}

impl PythonGraphAdapter<'_> {
    fn object_type_addr<P: ProcessMemory>(
        &self,
        handle: &P,
        addr: RemoteAddress,
    ) -> chronon_process::Result<Option<RemoteAddress>> {
        if let Some(type_addr) = self.object_type_cache.borrow().get(&addr).copied() {
            return Ok(type_addr);
        }

        let type_addr = read_object_type_addr(handle, self.offsets, addr)?;
        self.object_type_cache.borrow_mut().insert(addr, type_addr);
        Ok(type_addr)
    }

    fn scalar_printer_for<P: ProcessMemory>(
        &self,
        handle: &P,
        addr: RemoteAddress,
        type_name: &str,
    ) -> chronon_process::Result<Option<printers::ScalarPrinter>> {
        let Some(type_addr) = self.object_type_addr(handle, addr)? else {
            return Ok(None);
        };
        if let Some(printer) = self.scalar_printer_cache.borrow().get(&type_addr).copied() {
            return Ok(printer);
        }

        let printer =
            printers::scalar_printer_for_type(handle, self.offsets, type_addr, type_name)?;
        self.scalar_printer_cache
            .borrow_mut()
            .insert(type_addr, printer);
        Ok(printer)
    }

    fn scalar_repr_for<P: ProcessMemory>(
        &self,
        handle: &P,
        addr: RemoteAddress,
        type_name: &str,
        max_chars: usize,
    ) -> chronon_process::Result<Option<ScalarPreview>> {
        if let Some(cached) = self.scalar_repr_cache.borrow().get(&addr).cloned() {
            return Ok(cached);
        }

        let repr = match self.scalar_printer_for(handle, addr, type_name)? {
            Some(printer) => printer.render(handle, self.offsets, addr, type_name, max_chars)?,
            None => None,
        };
        self.scalar_repr_cache
            .borrow_mut()
            .insert(addr, repr.clone());
        Ok(repr)
    }
}

impl<'a, P: ProcessMemory> GraphAdapter<P> for PythonGraphAdapter<'a> {
    fn summarize(&self, handle: &P, addr: RemoteAddress) -> chronon_process::Result<NodeSummary> {
        if addr.is_null() {
            return Ok(NodeSummary {
                kind: NodeKind::None,
                type_name: "NoneType".to_string(),
                child_count_hint: Some(0),
                is_expandable: false,
            });
        }

        let Some(type_addr) = self.object_type_addr(handle, addr)? else {
            return Ok(NodeSummary {
                kind: NodeKind::None,
                type_name: String::new(),
                child_count_hint: Some(0),
                is_expandable: false,
            });
        };
        let (kind, mut type_name) =
            classify_type(handle, self.offsets, self.policy.max_type_name, type_addr)?;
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
                    .scalar_repr_for(handle, addr, &type_name, self.policy.max_value_chars)
                    .ok()
                    .flatten()
                    .is_some()
                {
                    (None, false)
                } else if let Some(attr_count) = object::read_attr_count_hint(
                    handle,
                    self.offsets,
                    addr,
                    self.slot_attrs_cache,
                    self.policy.object_attr_limits(),
                )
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
                        &type_name,
                        self.policy.max_type_name,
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
        &self,
        handle: &P,
        addr: RemoteAddress,
        summary: &NodeSummary,
    ) -> chronon_process::Result<Option<Box<dyn ChildCursor<P>>>> {
        let cursor: Option<Box<dyn ChildCursor<P>>> = match summary.kind {
            NodeKind::List => Some(Box::new(ListCursor::new(handle, self.offsets, addr)?)),
            NodeKind::Tuple => Some(Box::new(TupleCursor::new(handle, self.offsets, addr)?)),
            NodeKind::Dict => Some(Box::new(DictCursor::new(handle, self.offsets, addr)?)),
            NodeKind::Set => Some(Box::new(SetCursor::new(handle, self.offsets, addr)?)),
            NodeKind::Generic => object::ObjectAttrCursor::new(
                handle,
                self.offsets,
                addr,
                self.slot_attrs_cache,
                self.policy.render_mode,
                self.policy.object_attr_limits(),
            )?
            .map(|cursor| Box::new(cursor) as Box<dyn ChildCursor<P>>),
            _ => None,
        };
        Ok(cursor)
    }

    fn build_scalar(
        &self,
        handle: &P,
        addr: RemoteAddress,
        summary: &NodeSummary,
    ) -> chronon_process::Result<ScalarPreview> {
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
            NodeKind::String => {
                read_py_str_preview(handle, self.offsets, addr, max_units).map(ScalarPreview::Str)
            }
            NodeKind::Bytes => read_py_bytes_preview(handle, self.offsets, addr, max_units)
                .map(ScalarPreview::Bytes),
            NodeKind::Generic
            | NodeKind::List
            | NodeKind::Tuple
            | NodeKind::Dict
            | NodeKind::Set => {
                if summary.kind == NodeKind::Generic {
                    if let Some(repr) = self
                        .scalar_repr_for(handle, addr, &summary.type_name, max_units)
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
    max_type_name: usize,
    type_ptr: RemoteAddress,
) -> chronon_process::Result<(NodeKind, String)> {
    let type_info = TypeInfo::read_type(handle, offsets, type_ptr)?;
    let flags = type_info.flags;

    let subclass_bits = flags & SUBCLASS_MASK;

    // Fast path: types identifiable purely by their subclass flag bit.
    // No tp_name read needed — saves one remote memory access per object.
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
    let name = read_type_name(handle, offsets, type_ptr, max_type_name)?;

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
