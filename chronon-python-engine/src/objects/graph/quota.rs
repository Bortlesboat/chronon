/// Hard limits that cap the breadth-first graph walk to prevent runaway
/// memory reads from deeply nested or corrupted objects.  Every counter is
/// checked before the planner issues a new remote read, so exceeding any
/// single limit causes the walk to stop and mark the remaining subtree as
/// truncated.
#[derive(Clone, Copy)]
pub(in crate::objects) struct TraversalQuota {
    pub(in crate::objects) max_nodes: usize,
    max_edges: usize,
    pub(in crate::objects) max_depth: usize,
    pub(super) max_children_per_container: usize,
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
    pub(super) nodes: usize,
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
