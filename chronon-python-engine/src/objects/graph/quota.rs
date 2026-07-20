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
    #[must_use]
    pub const fn breadth_unbounded(max_depth: usize) -> Self {
        Self {
            max_nodes: usize::MAX,
            max_edges: usize::MAX,
            max_depth,
            max_children_per_container: usize::MAX,
            max_children_per_object: usize::MAX,
        }
    }

    #[must_use]
    pub fn from_render_limits(
        max_container_items: usize,
        max_object_items: usize,
        max_render_depth: usize,
    ) -> Self {
        let breadth = max_container_items.max(1);
        let object_breadth = max_object_items.max(1);
        let structural_breadth = breadth.max(object_breadth);
        let depth = max_render_depth.saturating_add(1);
        let structural = structural_breadth
            .saturating_mul(structural_breadth)
            .saturating_mul(depth);
        Self {
            // Keep structural quotas high enough for coherent subtrees while
            // capping worst-case remote reads for pathological breadth values.
            max_nodes: structural.clamp(128, 16_384),
            max_edges: structural.saturating_mul(2).clamp(256, 32_768),
            max_depth: max_render_depth,
            // Hard stop per container to avoid huge breadth fan-out.
            max_children_per_container: breadth,
            max_children_per_object: object_breadth,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn breadth_unbounded_caps_depth_but_not_breadth() {
        let quota = TraversalQuota::breadth_unbounded(3);
        assert_eq!(quota.max_depth, 3);
        assert_eq!(quota.max_children_per_container, usize::MAX);
        assert_eq!(quota.max_children_per_object, usize::MAX);
        assert_eq!(quota.max_nodes, usize::MAX);
        assert_eq!(quota.max_edges, usize::MAX);
    }

    #[test]
    fn breadth_unbounded_never_refuses_a_node_or_edge() {
        let quota = TraversalQuota::breadth_unbounded(3);
        let mut state = TraversalQuotaState::new();
        // Far past the normal node/edge clamp (16_384 / 32_768): breadth is the
        // dimension verbose must not cap, so the counters keep granting.
        for _ in 0..100_000 {
            assert!(state.try_take_node(&quota));
            assert!(state.try_take_edge(&quota));
        }
    }
}
