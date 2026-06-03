use chronon_process::RemoteAddress;
use std::borrow::Cow;
use std::collections::HashMap;

/// Delimiter and bracket configuration for rendering a container type.
#[derive(Debug, Clone)]
pub struct ContainerStyle {
    pub open: &'static str,
    pub close: &'static str,
    pub empty: Cow<'static, str>,
    pub prefix: Cow<'static, str>,
    pub suffix: &'static str,
    pub kv_separator: &'static str,
    /// When true, a trailing comma is appended after the last element when
    /// the container holds exactly one item (e.g. Python's `(42,)`).
    pub trailing_comma_singleton: bool,
}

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
/// expand children and for the formatter to choose delimiters, without
/// reading the full object content yet.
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
    /// Delimiter/bracket style for containers; `None` for scalars.
    pub container_style: Option<ContainerStyle>,
}

/// A single edge in the planned graph — either a one-child edge (list/tuple/set
/// element), a two-child edge (dict key-value pair), or a labeled one-child
/// edge (object attribute).
#[derive(Debug, Clone)]
pub struct PlannedEdge {
    pub label: Option<String>,
    pub first: NodeId,
    pub second: Option<NodeId>,
}

impl PlannedEdge {
    #[must_use]
    pub fn new(label: Option<String>, first: NodeId, second: Option<NodeId>) -> Self {
        debug_assert!(label.is_none() || second.is_none());
        Self {
            label,
            first,
            second,
        }
    }

    pub fn children(&self) -> impl Iterator<Item = NodeId> {
        std::iter::once(self.first).chain(self.second)
    }
}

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
/// from them, ready to be rendered by [`super::GraphFormatter`].
#[derive(Debug, Clone, Default)]
pub struct PlannedGraph {
    pub roots: Vec<NodeId>,
    pub nodes: HashMap<NodeId, PlannedNode>,
}
