/// Hard limits that cap the breadth-first graph walk to prevent runaway work
/// on deeply nested or corrupted objects. Node and edge counters are checked
/// before the planner records another item. Cursor adapters apply their own
/// bounds to buffered remote reads.
#[derive(Clone, Copy)]
pub(in crate::objects) struct TraversalQuota {
    /// Distinct remote addresses summarized for one value.
    pub(in crate::objects) max_nodes: usize,
    /// Child edges emitted across the entire graph.
    pub(super) max_edges: usize,
    /// Expanded edge depth from the root at depth zero.
    pub(in crate::objects) max_depth: usize,
    /// Positional or key-value entries emitted from one built-in container.
    pub(super) max_children_per_container: usize,
    /// Attributes emitted from one generic object.
    pub(super) max_children_per_object: usize,
}

impl TraversalQuota {
    /// Build a quota directly from explicit per-value limits. Callers that own a
    /// render policy pass its fields straight through, so the graph walk is
    /// bounded by the same numbers as the rest of rendering.
    #[must_use]
    pub(in crate::objects) const fn new(
        max_nodes: usize,
        max_edges: usize,
        max_depth: usize,
        max_children_per_container: usize,
        max_children_per_object: usize,
    ) -> Self {
        Self {
            max_nodes,
            max_edges,
            max_depth,
            max_children_per_container,
            max_children_per_object,
        }
    }
}

/// Running counters consumed during a graph walk, checked against
/// [`TraversalQuota`] on each step.
pub(super) struct TraversalQuotaState {
    /// Distinct nodes accepted so far.
    pub(super) nodes: usize,
    /// Edges accepted so far. A key-value pair is one edge but may add two nodes.
    edges: usize,
}

impl TraversalQuotaState {
    #[must_use]
    pub(super) const fn new() -> Self {
        Self { nodes: 0, edges: 0 }
    }

    #[must_use]
    pub(super) fn try_take_node(&mut self, quota: &TraversalQuota) -> bool {
        if self.nodes >= quota.max_nodes {
            return false;
        }
        self.nodes += 1;
        true
    }

    #[must_use]
    pub(super) fn try_take_edge(&mut self, quota: &TraversalQuota) -> bool {
        if self.edges >= quota.max_edges {
            return false;
        }
        self.edges += 1;
        true
    }
}
