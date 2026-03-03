use super::model::{NodeId, NodeKind, PlannedEdge, PlannedGraph, PlannedNode};
use super::quota::{TraversalQuota, TraversalQuotaState};
use super::traits::{CursorItem, GraphAdapter};
use chronon_process::{ProcessMemory, RemoteAddress, Result};
use std::collections::HashSet;

pub struct GraphPlanner {
    quota: TraversalQuota,
    state: TraversalQuotaState,
}

impl GraphPlanner {
    #[must_use]
    pub const fn with_state(quota: TraversalQuota, state: TraversalQuotaState) -> Self {
        Self { quota, state }
    }

    #[must_use]
    pub const fn state(&self) -> TraversalQuotaState {
        self.state
    }

    pub fn plan<P: ProcessMemory, A: GraphAdapter<P>>(
        &mut self,
        handle: &P,
        adapter: &A,
        root: RemoteAddress,
    ) -> Result<PlannedGraph> {
        let mut graph = PlannedGraph::default();
        let mut frontier_by_depth: Vec<Vec<NodeId>> = Vec::new();
        let mut in_frontier = HashSet::new();
        let mut current_depth = 0usize;

        let Some(root_id) = self.insert_or_truncate(handle, adapter, &mut graph, root)? else {
            return Ok(graph);
        };
        graph.roots.push(root_id);
        self.enqueue_frontier(&mut frontier_by_depth, &mut in_frontier, root_id, 0);

        while let Some((item_id, depth)) =
            self.pop_frontier_item(&mut frontier_by_depth, &graph, &mut current_depth)
        {
            in_frontier.remove(&item_id);
            self.expand_frontier_item(
                handle,
                adapter,
                &mut graph,
                &mut frontier_by_depth,
                &mut in_frontier,
                item_id,
                depth,
            )?;
        }

        Ok(graph)
    }

    fn pop_frontier_item(
        &self,
        frontier_by_depth: &mut [Vec<NodeId>],
        graph: &PlannedGraph,
        current_depth: &mut usize,
    ) -> Option<(NodeId, usize)> {
        while *current_depth < frontier_by_depth.len()
            && frontier_by_depth[*current_depth].is_empty()
        {
            *current_depth += 1;
        }
        if *current_depth >= frontier_by_depth.len() {
            return None;
        }

        let idx =
            self.select_frontier_index(&frontier_by_depth[*current_depth], graph, *current_depth);
        let item_id = frontier_by_depth[*current_depth].swap_remove(idx);
        Some((item_id, *current_depth))
    }

    fn expand_frontier_item<P: ProcessMemory, A: GraphAdapter<P>>(
        &mut self,
        handle: &P,
        adapter: &A,
        graph: &mut PlannedGraph,
        frontier_by_depth: &mut Vec<Vec<NodeId>>,
        in_frontier: &mut HashSet<NodeId>,
        parent_id: NodeId,
        depth: usize,
    ) -> Result<()> {
        if !self.should_expand_node(graph, parent_id, depth) {
            self.mark_expanded(graph, parent_id);
            return Ok(());
        }

        let summary = graph
            .nodes
            .get(&parent_id)
            .map(|n| n.summary.clone())
            .expect("parent exists when selected from frontier");

        let Some(mut cursor) = adapter.open_children(handle, parent_id.as_remote(), &summary)?
        else {
            self.mark_expanded(graph, parent_id);
            return Ok(());
        };

        let mut emitted_from_parent = 0usize;
        loop {
            if emitted_from_parent >= self.quota.max_children_per_container {
                self.mark_truncated(graph, parent_id);
                break;
            }

            let Some(cursor_item) = cursor.next(handle)? else {
                break;
            };

            if !self.state.try_take_edge(&self.quota) {
                self.mark_truncated(graph, parent_id);
                break;
            }

            let added = self.process_cursor_item(
                handle,
                adapter,
                graph,
                frontier_by_depth,
                in_frontier,
                parent_id,
                depth,
                cursor_item,
            )?;
            if !added {
                break;
            }
            emitted_from_parent += 1;
        }

        self.mark_expanded(graph, parent_id);
        Ok(())
    }

    fn process_cursor_item<P: ProcessMemory, A: GraphAdapter<P>>(
        &mut self,
        handle: &P,
        adapter: &A,
        graph: &mut PlannedGraph,
        frontier_by_depth: &mut Vec<Vec<NodeId>>,
        in_frontier: &mut HashSet<NodeId>,
        parent_id: NodeId,
        depth: usize,
        cursor_item: CursorItem,
    ) -> Result<bool> {
        match cursor_item {
            CursorItem::Item(child_addr) => {
                let Some(child_id) =
                    self.try_insert_child(handle, adapter, graph, parent_id, child_addr)?
                else {
                    return Ok(false);
                };

                if let Some(parent) = graph.nodes.get_mut(&parent_id) {
                    parent.edges.push(PlannedEdge::Item(child_id));
                }
                self.enqueue_container_child(
                    graph,
                    frontier_by_depth,
                    in_frontier,
                    child_id,
                    depth + 1,
                );
            }
            CursorItem::DictPair { key, value } => {
                let Some(key_id) = self.try_insert_child(handle, adapter, graph, parent_id, key)?
                else {
                    return Ok(false);
                };
                let Some(value_id) =
                    self.try_insert_child(handle, adapter, graph, parent_id, value)?
                else {
                    return Ok(false);
                };

                if let Some(parent) = graph.nodes.get_mut(&parent_id) {
                    parent.edges.push(PlannedEdge::DictPair {
                        key: key_id,
                        value: value_id,
                    });
                }

                for child_id in [key_id, value_id] {
                    self.enqueue_container_child(
                        graph,
                        frontier_by_depth,
                        in_frontier,
                        child_id,
                        depth + 1,
                    );
                }
            }
        }
        Ok(true)
    }

    fn try_insert_child<P: ProcessMemory, A: GraphAdapter<P>>(
        &mut self,
        handle: &P,
        adapter: &A,
        graph: &mut PlannedGraph,
        parent_id: NodeId,
        addr: RemoteAddress,
    ) -> Result<Option<NodeId>> {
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
        graph: &PlannedGraph,
        frontier_by_depth: &mut Vec<Vec<NodeId>>,
        in_frontier: &mut HashSet<NodeId>,
        child_id: NodeId,
        depth: usize,
    ) {
        if depth >= self.quota.max_depth {
            return;
        }
        let Some(child_node) = graph.nodes.get(&child_id) else {
            return;
        };
        if child_node.summary.kind.is_container() && !child_node.expanded {
            self.enqueue_frontier(frontier_by_depth, in_frontier, child_id, depth);
        }
    }

    fn should_expand_node(&self, graph: &PlannedGraph, node_id: NodeId, depth: usize) -> bool {
        let Some(node) = graph.nodes.get(&node_id) else {
            return false;
        };
        !node.expanded && node.summary.kind.is_container() && depth < self.quota.max_depth
    }

    fn mark_truncated(&self, graph: &mut PlannedGraph, node_id: NodeId) {
        if let Some(node) = graph.nodes.get_mut(&node_id) {
            node.truncated = true;
        }
    }

    fn mark_expanded(&self, graph: &mut PlannedGraph, node_id: NodeId) {
        if let Some(node) = graph.nodes.get_mut(&node_id) {
            node.expanded = true;
        }
    }

    fn insert_or_truncate<P: ProcessMemory, A: GraphAdapter<P>>(
        &mut self,
        handle: &P,
        adapter: &A,
        graph: &mut PlannedGraph,
        addr: RemoteAddress,
    ) -> Result<Option<NodeId>> {
        let id = NodeId::from(addr);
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

    fn enqueue_frontier(
        &self,
        frontier_by_depth: &mut Vec<Vec<NodeId>>,
        in_frontier: &mut HashSet<NodeId>,
        id: NodeId,
        depth: usize,
    ) {
        if in_frontier.insert(id) {
            if frontier_by_depth.len() <= depth {
                frontier_by_depth.resize_with(depth + 1, Vec::new);
            }
            frontier_by_depth[depth].push(id);
        }
    }

    fn select_frontier_index(
        &self,
        frontier: &[NodeId],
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
            let score = salience_score(node.summary.kind, node.summary.child_count_hint, depth);
            if score > best_score {
                best_score = score;
                best_idx = idx;
            }
        }

        best_idx
    }
}

fn salience_score(kind: NodeKind, child_count_hint: Option<usize>, depth: usize) -> i32 {
    let mut score = 0i32;
    if kind.is_container() {
        score += 3;
    } else {
        score += 2;
    }

    if let Some(count) = child_count_hint {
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
