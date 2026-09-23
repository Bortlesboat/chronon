use crate::preview::Bounded;
use chronon_process::RemoteAddress;
use rustc_hash::FxHashMap as HashMap;

/// Coarse type classification used to select the right renderer and cursor
/// for a remote Python object.
#[derive(Debug, Clone, Copy, PartialEq)]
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

/// Summary produced by `GraphAdapter::summarize` for a single remote object.
///
/// Captures just enough information for the planner to decide whether to
/// expand children, without reading the full object content yet.
pub(in crate::objects) struct NodeSummary {
    /// Coarse type tag that drives renderer dispatch.
    pub(in crate::objects) kind: NodeKind,
    /// Python `tp_name`, or empty when subclass flags provide enough type data.
    pub(in crate::objects) type_name: String,
    /// Untrusted child-count hint used for traversal order and bounded reserves.
    /// Scalars and containers without a usable count report `None`.
    pub(in crate::objects) child_count_hint: Option<usize>,
    /// Whether the planner should ask the adapter for a child cursor.
    pub(in crate::objects) is_expandable: bool,
}

/// An object-graph edge between remote Python objects.
pub(in crate::objects) enum GraphEdge {
    Value(RemoteAddress),
    KeyValue {
        key: RemoteAddress,
        value: RemoteAddress,
    },
    Attribute {
        label: Bounded<String>,
        value: RemoteAddress,
    },
}

impl GraphEdge {
    #[must_use]
    pub(in crate::objects) fn single(value: RemoteAddress) -> Self {
        Self::Value(value)
    }

    #[must_use]
    pub(in crate::objects) fn pair(key: RemoteAddress, value: RemoteAddress) -> Self {
        Self::KeyValue { key, value }
    }

    #[must_use]
    pub(in crate::objects) fn labeled(label: Bounded<String>, value: RemoteAddress) -> Self {
        Self::Attribute { label, value }
    }
}

pub(super) type PlannedEdge = GraphEdge;

/// A node in the planned graph with its pre-computed edges and truncation state.
pub(in crate::objects) struct PlannedNode {
    /// Classification captured before the node entered the frontier.
    pub(in crate::objects) summary: NodeSummary,
    /// Child edges discovered during planning (bounded by quota).
    pub(super) edges: Vec<PlannedEdge>,
    /// True when not all children are represented, either because the planner
    /// hit a quota limit or because the cursor intentionally withheld items.
    pub(super) truncated: bool,
    /// True when this node was fully expanded (children were planned).
    pub(super) expanded: bool,
}

/// The complete planned object graph, ready to be turned into a
/// [`crate::preview::Preview`] tree by
/// [`super::PreviewBuilder`].
#[derive(Default)]
pub(in crate::objects) struct PlannedGraph {
    /// Nodes keyed by the remote address used as their graph identity.
    pub(in crate::objects) nodes: HashMap<RemoteAddress, PlannedNode>,
}
