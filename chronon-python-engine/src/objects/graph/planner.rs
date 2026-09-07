use super::model::{NodeKind, NodeSummary, PlannedEdge, PlannedGraph, PlannedNode};
use super::quota::{TraversalQuota, TraversalQuotaState};
use super::traits::{CursorItem, GraphAdapter};
use crate::Result;
use chronon_process::{ProcessMemory, RemoteAddress};
use rustc_hash::FxHashSet as HashSet;

/// Maximum edge slots reserved from an untrusted remote child-count hint.
const MAX_EDGE_PREALLOCATION: usize = 256;

/// Deduplicated breadth-first frontier grouped by edge depth from the root.
struct Frontier {
    /// Pending target addresses indexed by edge depth from the root.
    by_depth: Vec<Vec<RemoteAddress>>,
    /// Every address ever enqueued, including those already processed.
    members: HashSet<RemoteAddress>,
}

impl Frontier {
    fn new() -> Self {
        Self {
            by_depth: Vec::new(),
            members: HashSet::default(),
        }
    }

    fn enqueue(&mut self, id: RemoteAddress, depth: usize) {
        if self.members.insert(id) {
            if self.by_depth.len() <= depth {
                self.by_depth.resize_with(depth + 1, Vec::new);
            }
            self.by_depth[depth].push(id);
        }
    }
}

/// Plans one bounded remote-object graph.
///
/// Quota counters stay with the planner across calls to [`Self::plan`]. Create
/// a new planner for each independent graph. Failed adapter reads also consume
/// counters, so a failed planner must not be retried as if it were empty.
pub(in crate::objects) struct GraphPlanner {
    /// Node, edge, depth, and per-container limits for this graph.
    quota: TraversalQuota,
    /// Quota already charged, including work before a failed read.
    state: TraversalQuotaState,
    /// Actual capacity currently allocated by every node's edge vector.
    ///
    /// This tracks allocator growth, which can exceed the requested reserve.
    allocated_edge_slots: usize,
}

impl GraphPlanner {
    #[must_use]
    pub(in crate::objects) const fn new(quota: TraversalQuota) -> Self {
        Self {
            quota,
            state: TraversalQuotaState::new(),
            allocated_edge_slots: 0,
        }
    }

    #[must_use]
    pub(in crate::objects) const fn visited_nodes(&self) -> usize {
        self.state.nodes
    }

    /// Plan each remote address once, breadth first by depth.
    ///
    /// Edges still consume quota when two parents share a node. Within a depth,
    /// salience lets small non-empty containers run before large or empty ones.
    /// Adapter errors abort the plan.
    pub(in crate::objects) fn plan<P: ProcessMemory, A: GraphAdapter<P>>(
        &mut self,
        handle: &P,
        adapter: &mut A,
        root: RemoteAddress,
    ) -> Result<PlannedGraph> {
        let mut graph = PlannedGraph::default();
        let mut frontier = Frontier::new();
        let mut current_depth = 0usize;

        let Some(root_id) = self.insert_or_truncate(handle, adapter, &mut graph, root)? else {
            return Ok(graph);
        };
        frontier.enqueue(root_id, 0);

        while let Some((item_id, depth)) =
            self.pop_frontier_item(&mut frontier, &graph, &mut current_depth)
        {
            self.expand_frontier_item(handle, adapter, &mut graph, &mut frontier, item_id, depth)?;
        }

        Ok(graph)
    }

    fn pop_frontier_item(
        &self,
        frontier: &mut Frontier,
        graph: &PlannedGraph,
        current_depth: &mut usize,
    ) -> Option<(RemoteAddress, usize)> {
        while *current_depth < frontier.by_depth.len()
            && frontier.by_depth[*current_depth].is_empty()
        {
            *current_depth += 1;
        }
        if *current_depth >= frontier.by_depth.len() {
            return None;
        }

        let idx =
            self.select_frontier_index(&frontier.by_depth[*current_depth], graph, *current_depth);
        let item_id = frontier.by_depth[*current_depth].swap_remove(idx);
        frontier.members.remove(&item_id);
        Some((item_id, *current_depth))
    }

    /// Read one selected node and add its visible children to the frontier.
    fn expand_frontier_item<P: ProcessMemory, A: GraphAdapter<P>>(
        &mut self,
        handle: &P,
        adapter: &mut A,
        graph: &mut PlannedGraph,
        frontier: &mut Frontier,
        parent_id: RemoteAddress,
        depth: usize,
    ) -> Result<()> {
        if !self.should_expand_node(graph, parent_id, depth) {
            self.mark_expanded(graph, parent_id);
            return Ok(());
        }

        let summary = &graph
            .nodes
            .get(&parent_id)
            .ok_or_else(|| {
                crate::Error::InvalidData(format!(
                    "planner frontier references missing node NodeId({})",
                    parent_id.as_usize()
                ))
            })?
            .summary;
        let max_children = self.max_children_for_summary(summary);

        let Some(mut cursor) = adapter.open_children(handle, parent_id, summary)? else {
            self.mark_expanded(graph, parent_id);
            return Ok(());
        };

        self.reserve_parent_edges(graph, parent_id, max_children);

        let mut emitted_from_parent = 0usize;
        loop {
            if emitted_from_parent >= max_children {
                self.mark_truncated(graph, parent_id);
                break;
            }

            let Some(cursor_item) = cursor.next(handle)? else {
                if cursor.is_incomplete() {
                    self.mark_truncated(graph, parent_id);
                }
                break;
            };

            if !self.state.try_take_edge(&self.quota) {
                self.mark_truncated(graph, parent_id);
                break;
            }

            // A key-value edge can consume two node slots. If either slot is
            // unavailable, the parent is incomplete and expansion stops.
            let (edge, first_id, second_id) = match cursor_item {
                CursorItem::Value(addr) => {
                    let Some(id) =
                        self.try_insert_child(handle, adapter, graph, parent_id, addr)?
                    else {
                        break;
                    };
                    (PlannedEdge::Value(id), id, None)
                }
                CursorItem::KeyValue { key, value } => {
                    let Some(key_id) =
                        self.try_insert_child(handle, adapter, graph, parent_id, key)?
                    else {
                        break;
                    };
                    let Some(value_id) =
                        self.try_insert_child(handle, adapter, graph, parent_id, value)?
                    else {
                        break;
                    };
                    (
                        PlannedEdge::KeyValue {
                            key: key_id,
                            value: value_id,
                        },
                        key_id,
                        Some(value_id),
                    )
                }
                CursorItem::Attribute { label, value } => {
                    let Some(id) =
                        self.try_insert_child(handle, adapter, graph, parent_id, value)?
                    else {
                        break;
                    };
                    (PlannedEdge::Attribute { label, value: id }, id, None)
                }
            };

            self.push_parent_edge(graph, parent_id, edge);

            self.enqueue_container_child(graph, frontier, first_id, depth + 1);
            if let Some(id) = second_id {
                self.enqueue_container_child(graph, frontier, id, depth + 1);
            }
            emitted_from_parent += 1;
        }

        self.mark_expanded(graph, parent_id);
        Ok(())
    }

    /// Reserve from an untrusted child hint without requesting more than 256
    /// slots for one node or more than the remaining global edge allowance.
    fn reserve_parent_edges(
        &mut self,
        graph: &mut PlannedGraph,
        parent_id: RemoteAddress,
        max_children: usize,
    ) {
        let Some(parent) = graph.nodes.get_mut(&parent_id) else {
            return;
        };
        let expected_children = parent
            .summary
            .child_count_hint
            .unwrap_or_default()
            .min(max_children)
            .min(MAX_EDGE_PREALLOCATION);
        debug_assert!(parent.edges.is_empty());
        let available = self
            .quota
            .max_edges
            .saturating_sub(self.allocated_edge_slots);
        let previous_capacity = parent.edges.capacity();
        parent.edges.reserve(expected_children.min(available));
        self.allocated_edge_slots = self
            .allocated_edge_slots
            .saturating_add(parent.edges.capacity() - previous_capacity);
    }

    /// Adds an edge and records any capacity growth performed by the vector.
    fn push_parent_edge(
        &mut self,
        graph: &mut PlannedGraph,
        parent_id: RemoteAddress,
        edge: PlannedEdge,
    ) {
        let Some(parent) = graph.nodes.get_mut(&parent_id) else {
            return;
        };
        let previous_capacity = parent.edges.capacity();
        parent.edges.push(edge);
        self.allocated_edge_slots = self
            .allocated_edge_slots
            .saturating_add(parent.edges.capacity() - previous_capacity);
    }

    fn try_insert_child<P: ProcessMemory, A: GraphAdapter<P>>(
        &mut self,
        handle: &P,
        adapter: &mut A,
        graph: &mut PlannedGraph,
        parent_id: RemoteAddress,
        addr: RemoteAddress,
    ) -> Result<Option<RemoteAddress>> {
        match self.insert_or_truncate(handle, adapter, graph, addr)? {
            Some(id) => Ok(Some(id)),
            None => {
                self.mark_truncated(graph, parent_id);
                Ok(None)
            }
        }
    }

    fn enqueue_container_child(
        &self,
        graph: &mut PlannedGraph,
        frontier: &mut Frontier,
        child_id: RemoteAddress,
        depth: usize,
    ) {
        let Some(node) = graph.nodes.get(&child_id) else {
            return;
        };
        if !node.summary.is_expandable || node.expanded {
            return;
        }
        let child_count_hint = node.summary.child_count_hint;
        if depth >= self.quota.max_depth {
            // Container reached the depth limit. Mark it truncated unless we know
            // it is empty, so the formatter shows "..." instead of an empty marker.
            if child_count_hint != Some(0) {
                self.mark_truncated(graph, child_id);
            }
            return;
        }
        frontier.enqueue(child_id, depth);
    }

    fn should_expand_node(
        &self,
        graph: &PlannedGraph,
        node_id: RemoteAddress,
        depth: usize,
    ) -> bool {
        let Some(node) = graph.nodes.get(&node_id) else {
            return false;
        };
        !node.expanded && node.summary.is_expandable && depth < self.quota.max_depth
    }

    fn mark_truncated(&self, graph: &mut PlannedGraph, node_id: RemoteAddress) {
        if let Some(node) = graph.nodes.get_mut(&node_id) {
            node.truncated = true;
        }
    }

    fn mark_expanded(&self, graph: &mut PlannedGraph, node_id: RemoteAddress) {
        if let Some(node) = graph.nodes.get_mut(&node_id) {
            node.expanded = true;
        }
    }

    fn insert_or_truncate<P: ProcessMemory, A: GraphAdapter<P>>(
        &mut self,
        handle: &P,
        adapter: &mut A,
        graph: &mut PlannedGraph,
        addr: RemoteAddress,
    ) -> Result<Option<RemoteAddress>> {
        let id = addr;
        if graph.nodes.contains_key(&id) {
            return Ok(Some(id));
        }
        if !self.state.try_take_node(&self.quota) {
            return Ok(None);
        }
        let summary = adapter.summarize(handle, addr)?;
        graph.nodes.insert(
            id,
            PlannedNode {
                summary,
                edges: Vec::new(),
                truncated: false,
                expanded: false,
            },
        );
        Ok(Some(id))
    }

    fn select_frontier_index(
        &self,
        frontier: &[RemoteAddress],
        graph: &PlannedGraph,
        depth: usize,
    ) -> usize {
        if frontier.is_empty() {
            return 0;
        }

        let mut best_idx = 0usize;
        let mut best_score = i32::MIN;

        for (idx, item_id) in frontier.iter().enumerate() {
            let Some(node) = graph.nodes.get(item_id) else {
                continue;
            };
            let score = salience_score(&node.summary, depth);
            if score > best_score {
                best_score = score;
                best_idx = idx;
            }
        }

        best_idx
    }

    fn max_children_for_summary(&self, summary: &NodeSummary) -> usize {
        match summary.kind {
            NodeKind::Generic => self.quota.max_children_per_object,
            _ => self.quota.max_children_per_container,
        }
    }
}

fn salience_score(summary: &NodeSummary, depth: usize) -> i32 {
    // Prefer useful bounded expansions: non-empty containers, then scalars.
    // Empty and very large containers yield to other nodes at the same depth.
    let mut score = 0i32;
    if summary.is_expandable {
        score += 3;
    } else {
        score += 2;
    }

    if let Some(count) = summary.child_count_hint {
        if count == 0 {
            score -= 3;
        } else if (1..=32).contains(&count) {
            score += 2;
        } else if count > 256 {
            score -= 2;
        }
    }

    score - depth as i32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects::graph::model::{NodeKind, PlannedNode};
    use crate::objects::graph::traits::{ChildCursor, CursorItem};
    use crate::preview::ScalarPreview;
    use chronon_process::ProcessMemory;
    use chronon_test_support::MockProcess;

    const ROOT_ADDR: usize = 1;

    struct EmptyCursor(bool);

    impl<P: ProcessMemory> ChildCursor<P> for EmptyCursor {
        fn next(&mut self, _handle: &P) -> crate::Result<Option<CursorItem>> {
            Ok(None)
        }

        fn is_incomplete(&self) -> bool {
            self.0
        }
    }

    struct StubAdapter(bool);

    impl<P: ProcessMemory> GraphAdapter<P> for StubAdapter {
        fn summarize(&mut self, _handle: &P, addr: RemoteAddress) -> crate::Result<NodeSummary> {
            Ok(if addr.as_usize() == ROOT_ADDR {
                NodeSummary {
                    kind: NodeKind::Generic,
                    type_name: "Object".to_string(),
                    child_count_hint: Some(1),
                    is_expandable: true,
                }
            } else {
                NodeSummary {
                    kind: NodeKind::Int,
                    type_name: String::new(),
                    child_count_hint: None,
                    is_expandable: false,
                }
            })
        }

        fn open_children(
            &mut self,
            _handle: &P,
            addr: RemoteAddress,
            _summary: &NodeSummary,
        ) -> crate::Result<Option<Box<dyn ChildCursor<P>>>> {
            Ok((addr.as_usize() == ROOT_ADDR)
                .then(|| Box::new(EmptyCursor(self.0)) as Box<dyn ChildCursor<P>>))
        }

        fn build_scalar(
            &mut self,
            _handle: &P,
            _addr: RemoteAddress,
            _summary: &NodeSummary,
        ) -> crate::Result<ScalarPreview> {
            Ok(ScalarPreview::Atom {
                text: String::new(),
                kind: crate::preview::AtomKind::Number,
            })
        }
    }

    fn plan_with_incomplete_cursor(incomplete: bool) -> PlannedGraph {
        let handle = MockProcess::new(0);
        let mut adapter = StubAdapter(incomplete);
        let quota = TraversalQuota::new(16_384, 32_768, 3, 16, 16);
        let mut planner = GraphPlanner::new(quota);
        planner
            .plan(&handle, &mut adapter, RemoteAddress::new(ROOT_ADDR))
            .expect("planner should succeed")
    }

    fn root_node(graph: &PlannedGraph) -> &PlannedNode {
        graph
            .nodes
            .get(&RemoteAddress::new(ROOT_ADDR))
            .expect("root node should exist")
    }

    #[test]
    fn incomplete_empty_cursor_marks_parent_truncated() {
        // GIVEN
        let incomplete = true;

        // WHEN
        let graph = plan_with_incomplete_cursor(incomplete);

        // THEN
        assert!(root_node(&graph).truncated);
        assert!(root_node(&graph).expanded);
    }

    #[test]
    fn clean_empty_cursor_does_not_mark_parent_truncated() {
        // GIVEN
        let incomplete = false;

        // WHEN
        let graph = plan_with_incomplete_cursor(incomplete);

        // THEN
        assert!(!root_node(&graph).truncated);
        assert!(root_node(&graph).expanded);
    }
}
