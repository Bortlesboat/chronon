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
    ChildCursor, GraphAdapter, GraphPlanner, NodeId, NodeKind, NodeSummary, PreviewBuilder,
    TraversalQuota, TraversalQuotaState,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalBinding {
    pub name: Bounded<String>,
    pub value: Preview,
    pub kind: NodeKind,
    pub is_argument: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum LocalRenderMode {
    #[default]
    Normal,
    Verbose,
}

/// Default number of object attributes shown by normal local rendering before
/// the object is elided with `...`.
pub const DEFAULT_MAX_OBJECT_ATTRS: usize = 10;
const OBJECT_ATTR_SCAN_BUDGET_MULTIPLIER: usize = 4;
const DEFAULT_MAX_OBJECT_ATTR_CANDIDATES: usize =
    DEFAULT_MAX_OBJECT_ATTRS * OBJECT_ATTR_SCAN_BUDGET_MULTIPLIER;
const DEFAULT_MAX_TYPE_NAME: usize = 96;
// Verbose keeps value/name length bounded — just far above norma mode — while
// leaving container breadth and object-attribute counts uncapped, since every
// cursor iterates one element at a time with no count-sized allocation.
const VERBOSE_MAX_VALUE_CHARS: usize = 1 << 20; // 1 MiB of codepoints/octets
const VERBOSE_MAX_NAME_CHARS: usize = 64 * 1024;
// Mapping-backed module globals can be legitimately wide. Keep only a high
// safety cap on the number of bindings while rendering each value as a compact
// preview so a huge module still cannot produce unbounded output.
const MAPPING_BINDING_SAFETY_LIMIT: usize = 16 * 1024;
const MAPPING_SCAN_SAFETY_LIMIT: usize = MAPPING_BINDING_SAFETY_LIMIT * 4;
const MAPPING_PREVIEW_NAME_CHARS: usize = 96;
const MAPPING_PREVIEW_LIMITS: RenderLimits = RenderLimits {
    max_value_chars: 160,
    max_container_items: 8,
    max_object_attrs: 4,
    max_object_attr_candidates: 16,
    max_render_depth: 2,
    max_type_name: DEFAULT_MAX_TYPE_NAME,
};

#[derive(Debug, Clone, Copy)]
pub struct RenderLimits {
    pub max_value_chars: usize,
    pub max_container_items: usize,
    pub max_object_attrs: usize,
    pub max_object_attr_candidates: usize,
    pub max_render_depth: usize,
    pub max_type_name: usize,
}

impl Default for RenderLimits {
    fn default() -> Self {
        Self {
            max_value_chars: 256,
            max_container_items: 16,
            max_object_attrs: DEFAULT_MAX_OBJECT_ATTRS,
            max_object_attr_candidates: DEFAULT_MAX_OBJECT_ATTR_CANDIDATES,
            max_render_depth: 3,
            max_type_name: DEFAULT_MAX_TYPE_NAME,
        }
    }
}

impl RenderLimits {
    #[must_use]
    pub fn verbose() -> Self {
        let default = Self::default();
        Self {
            max_value_chars: VERBOSE_MAX_VALUE_CHARS,
            max_container_items: usize::MAX,
            max_object_attrs: usize::MAX,
            max_object_attr_candidates: usize::MAX,
            max_render_depth: default.max_render_depth,
            max_type_name: default.max_type_name,
        }
    }

    #[must_use]
    pub fn for_mode(render_mode: LocalRenderMode) -> Self {
        match render_mode {
            LocalRenderMode::Verbose => Self::verbose(),
            LocalRenderMode::Normal => Self::default(),
        }
    }

    fn object_attr_limits(self) -> object::ObjectAttrLimits {
        object::ObjectAttrLimits::new(self.max_object_attrs, self.max_object_attr_candidates)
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
    pub limits: RenderLimits,
    render_mode: LocalRenderMode,
    quota: TraversalQuota,
    quota_state: TraversalQuotaState,
    object_type_cache: RefCell<HashMap<RemoteAddress, Option<RemoteAddress>>>,
    scalar_printer_cache: RefCell<HashMap<RemoteAddress, Option<printers::ScalarPrinter>>>,
    scalar_repr_cache: RefCell<HashMap<RemoteAddress, Option<ScalarPreview>>>,
    slot_attrs_cache: RefCell<HashMap<RemoteAddress, object_slots::SlotAttrRead>>,
}

impl<'a, P: ProcessMemory> Renderer<'a, P> {
    pub fn new(
        handle: &'a P,
        offsets: &'a PyDebugOffsets,
        limits: RenderLimits,
        render_mode: LocalRenderMode,
    ) -> Self {
        let quota = match render_mode {
            LocalRenderMode::Verbose => TraversalQuota::breadth_unbounded(limits.max_render_depth),
            LocalRenderMode::Normal => TraversalQuota::from_render_limits(
                limits.max_container_items,
                limits
                    .max_object_attrs
                    .max(limits.max_object_attr_candidates),
                limits.max_render_depth,
            ),
        };
        Self {
            handle,
            offsets,
            limits,
            render_mode,
            quota,
            quota_state: TraversalQuotaState::new(),
            object_type_cache: RefCell::new(HashMap::new()),
            scalar_printer_cache: RefCell::new(HashMap::new()),
            scalar_repr_cache: RefCell::new(HashMap::new()),
            slot_attrs_cache: RefCell::new(HashMap::new()),
        }
    }

    pub fn reset_quota_state(&mut self) {
        self.quota_state = TraversalQuotaState::new();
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
            limits: self.limits,
            render_mode: self.render_mode,
            object_type_cache: &self.object_type_cache,
            scalar_printer_cache: &self.scalar_printer_cache,
            scalar_repr_cache: &self.scalar_repr_cache,
            slot_attrs_cache: &self.slot_attrs_cache,
        };
        let mut planner = GraphPlanner::with_state(self.quota, self.quota_state);
        let graph = match planner.plan(self.handle, &adapter, addr) {
            Ok(g) => g,
            Err(_) => {
                self.quota_state = planner.state();
                return (
                    NodeKind::Generic,
                    Preview::Scalar(ScalarPreview::Sentinel(Sentinel::Unknown)),
                );
            }
        };
        self.quota_state = planner.state();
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
    render_mode: LocalRenderMode,
) -> chronon_process::Result<(Vec<LocalBinding>, bool)> {
    // We only know how to walk CPython dict storage here. Other mapping types
    // could execute Python code for iteration, so they intentionally degrade to
    // "no locals" instead of guessing at their internals.
    if !is_dict_like(handle, offsets, mapping_addr) {
        return Ok((Vec::new(), false));
    }

    let (limits, name_chars) = match render_mode {
        LocalRenderMode::Verbose => (RenderLimits::verbose(), VERBOSE_MAX_NAME_CHARS),
        LocalRenderMode::Normal => (MAPPING_PREVIEW_LIMITS, MAPPING_PREVIEW_NAME_CHARS),
    };

    let mut cursor =
        DictCursor::new(handle, offsets, mapping_addr)?.with_scan_limit(MAPPING_SCAN_SAFETY_LIMIT);
    let mut renderer = Renderer::new(handle, offsets, limits, render_mode);
    let mut bindings = Vec::new();
    let mut omitted = false;

    while bindings.len() < MAPPING_BINDING_SAFETY_LIMIT {
        let Some(entry) = cursor.next(handle)? else {
            omitted = cursor.is_incomplete();
            break;
        };
        let Some(value_addr) = entry.second else {
            continue;
        };

        let Ok(name) = read_py_str_raw(handle, offsets, entry.first, name_chars) else {
            continue;
        };
        if render_mode == LocalRenderMode::Normal && object::is_dunder_name(&name) {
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

    if bindings.len() == MAPPING_BINDING_SAFETY_LIMIT {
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
    classify_type(handle, offsets, DEFAULT_MAX_TYPE_NAME, type_addr)
        .map(|(kind, _)| kind == NodeKind::Dict)
        .unwrap_or(false)
}

struct PythonGraphAdapter<'a> {
    offsets: &'a PyDebugOffsets,
    limits: RenderLimits,
    render_mode: LocalRenderMode,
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
            classify_type(handle, self.offsets, self.limits.max_type_name, type_addr)?;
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
                    .scalar_repr_for(handle, addr, &type_name, self.limits.max_value_chars)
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
                    self.limits.object_attr_limits(),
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
                        self.limits.max_type_name,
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
                self.render_mode,
                self.limits.object_attr_limits(),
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
        let max_units = self.limits.max_value_chars;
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
    let name = read_type_name(handle, offsets, type_ptr, max_type_name).unwrap_or_default();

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
