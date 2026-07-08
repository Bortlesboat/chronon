use chronon_process::RemoteAddress;
use std::collections::HashMap;

use crate::preview::Bounded;

/// Opaque handle for a node in the planned object graph, derived from its
/// remote address so that identity is stable across planning and rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NodeId(pub usize);

impl NodeId {
    #[must_use]
    pub fn as_remote(self) -> RemoteAddress {
        RemoteAddress::new(self.0)
    }
}

impl From<RemoteAddress> for NodeId {
    fn from(value: RemoteAddress) -> Self {
        Self(value.as_usize())
    }
}

/// Coarse type classification used to select the right renderer and cursor
/// for a remote Python object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKind {
    None,
    Bool,
    Int,
    Float,
    String,
    Bytes,
    List,
    Tuple,
    Dict,
    Set,
    Generic,
}

impl NodeKind {
    #[must_use]
    pub const fn is_container(self) -> bool {
        matches!(self, Self::List | Self::Tuple | Self::Dict | Self::Set)
    }
}

/// Summary produced by [`GraphAdapter::summarize`] for a single remote object.
///
/// Captures just enough information for the planner to decide whether to
/// expand children, without reading the full object content yet.
#[derive(Debug, Clone)]
pub struct NodeSummary {
    /// Coarse type tag that drives renderer dispatch.
    pub kind: NodeKind,
    /// The Python `tp_name` of the object (may be empty when the type was
    /// identified purely by flag bits).
    pub type_name: String,
    /// Estimated child count (e.g. `ob_size` for tuples), used by the planner
    /// to decide how many edges to budget.  `None` for scalars.
    pub child_count_hint: Option<usize>,
    /// True when this node is a container/object whose children the planner
    /// should expand; false for scalars. The CLI derives the actual brackets
    /// from `kind` + `type_name`.
    pub is_expandable: bool,
}

/// An object-graph edge before or after remote addresses are resolved to node ids.
#[derive(Debug, Clone)]
pub enum GraphEdge<T> {
    Value(T),
    KeyValue { key: T, value: T },
    Attribute { label: Bounded<String>, value: T },
}

impl<T> GraphEdge<T> {
    #[must_use]
    pub fn single(value: T) -> Self {
        Self::Value(value)
    }

    #[must_use]
    pub fn pair(key: T, value: T) -> Self {
        Self::KeyValue { key, value }
    }

    #[must_use]
    pub fn labeled(label: Bounded<String>, value: T) -> Self {
        Self::Attribute { label, value }
    }
}

pub type PlannedEdge = GraphEdge<NodeId>;

/// A node in the planned graph with its pre-computed edges and truncation state.
#[derive(Debug, Clone)]
pub struct PlannedNode {
    pub summary: NodeSummary,
    /// Child edges discovered during planning (bounded by quota).
    pub edges: Vec<PlannedEdge>,
    /// True when not all children are represented, either because the planner
    /// hit a quota limit or because the cursor intentionally withheld items.
    pub truncated: bool,
    /// True when this node was fully expanded (children were planned).
    pub expanded: bool,
}

/// The complete planned object graph: a set of roots and the nodes reachable
/// from them, ready to be turned into a [`crate::preview::Preview`] tree by
/// [`super::PreviewBuilder`].
#[derive(Debug, Clone, Default)]
pub struct PlannedGraph {
    pub roots: Vec<NodeId>,
    pub nodes: HashMap<NodeId, PlannedNode>,
}
