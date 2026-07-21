/// Hard limits that cap the breadth-first graph walk to prevent runaway
/// memory reads from deeply nested or corrupted objects.  Every counter is
/// checked before the planner issues a new remote read, so exceeding any
/// single limit causes the walk to stop and mark the remaining subtree as
/// truncated.
#[derive(Debug, Clone, Copy)]
pub struct TraversalQuota {
    pub max_nodes: usize,
    pub max_edges: usize,
    pub max_depth: usize,
    pub max_children_per_container: usize,
    pub max_children_per_object: usize,
}

impl TraversalQuota {
    /// Build a quota directly from explicit per-value limits. Callers that own a
    /// render policy pass its fields straight through, so the graph walk is
    /// bounded by the same numbers as the rest of rendering.
    #[must_use]
    pub const fn new(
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
/// [`TraversalQuota`] on each step.  Carried across multiple `render()`
/// calls within the same frame so that one huge local cannot starve later
/// locals of their budget.
#[derive(Debug, Clone, Copy)]
pub struct TraversalQuotaState {
    pub nodes: usize,
    pub edges: usize,
}

impl TraversalQuotaState {
    #[must_use]
    pub const fn new() -> Self {
        Self { nodes: 0, edges: 0 }
    }

    #[must_use]
    pub fn try_take_node(&mut self, quota: &TraversalQuota) -> bool {
        if self.nodes >= quota.max_nodes {
            return false;
        }
        self.nodes += 1;
        true
    }

    #[must_use]
    pub fn try_take_edge(&mut self, quota: &TraversalQuota) -> bool {
        if self.edges >= quota.max_edges {
            return false;
        }
        self.edges += 1;
        true
    }
}
