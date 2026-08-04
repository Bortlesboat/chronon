use crate::preview::Bounded;
use chronon_process::RemoteAddress;
use std::collections::HashMap;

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
    /// The Python `tp_name` of the object (may be empty when the type was
    /// identified purely by flag bits).
    pub(in crate::objects) type_name: String,
    /// Estimated child count (e.g. `ob_size` for tuples), used by the planner
    /// to decide how many edges to budget.  `None` for scalars.
    pub(in crate::objects) child_count_hint: Option<usize>,
    /// True when this node is a container/object whose children the planner
    /// should expand; false for scalars. The CLI derives the actual brackets
    /// from `kind` + `type_name`.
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
    pub(in crate::objects) nodes: HashMap<RemoteAddress, PlannedNode>,
}
