#[derive(Debug, Clone, Copy)]
pub struct TraversalQuota {
    pub max_nodes: usize,
    pub max_edges: usize,
    pub max_depth: usize,
    pub max_chars: usize,
    pub max_children_per_container: usize,
}

impl TraversalQuota {
    #[must_use]
    pub fn from_render_limits(
        max_container_items: usize,
        max_render_depth: usize,
        max_value_chars: usize,
    ) -> Self {
        let breadth = max_container_items.max(1);
        let depth = max_render_depth.saturating_add(1);
        let structural = breadth.saturating_mul(breadth).saturating_mul(depth);
        Self {
            // Keep structural quotas high enough for coherent subtrees while
            // capping worst-case remote reads for pathological breadth values.
            max_nodes: structural.clamp(128, 16_384),
            max_edges: structural.saturating_mul(2).clamp(256, 32_768),
            max_depth: max_render_depth,
            max_chars: max_value_chars,
            // Hard stop per container to avoid huge breadth fan-out.
            max_children_per_container: breadth,
        }
    }
}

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
