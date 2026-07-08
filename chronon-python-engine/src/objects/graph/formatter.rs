use super::model::{NodeId, PlannedEdge, PlannedGraph, PlannedNode};
use super::traits::GraphAdapter;
use crate::preview::{Edge as PreviewEdge, Omitted, Preview, ScalarPreview, Sentinel};
use crate::NodeKind;
use chronon_process::ProcessMemory;
use std::collections::HashSet;

struct BuildCtx<'a, P, A> {
    handle: &'a P,
    adapter: &'a A,
    graph: &'a PlannedGraph,
}

/// Maps a planned object graph into a [`Preview`] tree, emitting every planned
/// child and recording per-container *planner* omission (children not read).
pub struct PreviewBuilder {
    max_depth: usize,
    active: HashSet<NodeId>,
}

impl PreviewBuilder {
    #[must_use]
    pub fn new(max_depth: usize) -> Self {
        Self {
            max_depth,
            active: HashSet::new(),
        }
    }

    pub fn build<P: ProcessMemory, A: GraphAdapter<P>>(
        &mut self,
        handle: &P,
        adapter: &A,
        graph: &PlannedGraph,
        root: NodeId,
    ) -> Preview {
        let ctx = BuildCtx {
            handle,
            adapter,
            graph,
        };
        self.build_node(&ctx, root, 0)
    }

    fn build_node<P: ProcessMemory, A: GraphAdapter<P>>(
        &mut self,
        ctx: &BuildCtx<'_, P, A>,
        node_id: NodeId,
        depth: usize,
    ) -> Preview {
        if depth > self.max_depth {
            return Preview::Scalar(ScalarPreview::Sentinel(Sentinel::Unknown));
        }
        if !self.active.insert(node_id) {
            return Preview::Scalar(ScalarPreview::Sentinel(Sentinel::Recursion));
        }

        let out = if let Some(node) = ctx.graph.nodes.get(&node_id) {
            if node.summary.is_expandable {
                self.build_composite(ctx, node, depth)
            } else {
                let scalar = ctx
                    .adapter
                    .build_scalar(ctx.handle, node_id.as_remote(), &node.summary)
                    .unwrap_or(ScalarPreview::Sentinel(Sentinel::Unknown));
                Preview::Scalar(scalar)
            }
        } else {
            // Node was dropped by a quota limit before it could be summarized.
            Preview::Scalar(ScalarPreview::Sentinel(Sentinel::Unknown))
        };

        self.active.remove(&node_id);
        out
    }

    fn build_composite<P: ProcessMemory, A: GraphAdapter<P>>(
        &mut self,
        ctx: &BuildCtx<'_, P, A>,
        node: &PlannedNode,
        depth: usize,
    ) -> Preview {
        let items = node
            .edges
            .iter()
            .map(|edge| self.build_edge(ctx, edge, depth))
            .collect();
        Preview::Composite {
            kind: node.summary.kind,
            type_name: node.summary.type_name.clone(),
            items,
            omitted: planner_omitted(node),
        }
    }

    fn build_edge<P: ProcessMemory, A: GraphAdapter<P>>(
        &mut self,
        ctx: &BuildCtx<'_, P, A>,
        edge: &super::model::PlannedEdge,
        depth: usize,
    ) -> PreviewEdge {
        let child_depth = depth + 1;
        match edge {
            PlannedEdge::Value(value) => {
                PreviewEdge::Value(self.build_node(ctx, *value, child_depth))
            }
            PlannedEdge::KeyValue { key, value } => PreviewEdge::KeyValue {
                key: self.build_node(ctx, *key, child_depth),
                value: self.build_node(ctx, *value, child_depth),
            },
            PlannedEdge::Attribute { label, value } => PreviewEdge::Attr {
                label: label.clone(),
                value: self.build_node(ctx, *value, child_depth),
            },
        }
    }
}

/// The planner-side omission for a container node: how many children the planner
/// chose not to read. Counted when the container's size is known and exceeds
/// what was planned, bare `Unknown` when it is truncated without a usable size
/// (e.g. a depth cutoff), and `None` when everything was planned.
fn planner_omitted(node: &PlannedNode) -> Omitted {
    if !node.truncated {
        return Omitted::None;
    }
    if node.summary.kind == NodeKind::Generic {
        return Omitted::Unknown;
    }
    let planned = node.edges.len();
    match node.summary.child_count_hint {
        Some(total) if total > planned => Omitted::Count(total - planned),
        _ => Omitted::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects::graph::model::{NodeKind, NodeSummary, PlannedEdge, PlannedNode};
    use crate::objects::graph::traits::{ChildCursor, GraphAdapter};
    use crate::preview::AtomKind;
    use chronon_process::{ProcessMemory, RemoteAddress};
    use std::collections::HashMap;

    /// Minimal adapter that builds each scalar as its node address in decimal.
    struct StubAdapter;

    impl<P: ProcessMemory> GraphAdapter<P> for StubAdapter {
        fn summarize(
            &self,
            _handle: &P,
            _addr: RemoteAddress,
        ) -> chronon_process::Result<NodeSummary> {
            Ok(NodeSummary {
                kind: NodeKind::Int,
                type_name: String::new(),
                child_count_hint: None,
                is_expandable: false,
            })
        }

        fn open_children(
            &self,
            _handle: &P,
            _addr: RemoteAddress,
            _summary: &NodeSummary,
        ) -> chronon_process::Result<Option<Box<dyn ChildCursor<P>>>> {
            Ok(None)
        }

        fn build_scalar(
            &self,
            _handle: &P,
            addr: RemoteAddress,
            _summary: &NodeSummary,
        ) -> chronon_process::Result<ScalarPreview> {
            Ok(ScalarPreview::Atom {
                text: addr.as_usize().to_string(),
                kind: AtomKind::Number,
            })
        }
    }

    fn scalar_node(id: usize) -> (NodeId, PlannedNode) {
        (
            NodeId(id),
            PlannedNode {
                summary: NodeSummary {
                    kind: NodeKind::Int,
                    type_name: String::new(),
                    child_count_hint: None,
                    is_expandable: false,
                },
                edges: vec![],
                truncated: false,
                expanded: false,
            },
        )
    }

    fn container_node(
        id: usize,
        kind: NodeKind,
        child_ids: &[usize],
        truncated: bool,
    ) -> (NodeId, PlannedNode) {
        let edges = child_ids
            .iter()
            .map(|&c| PlannedEdge::Value(NodeId(c)))
            .collect();
        (
            NodeId(id),
            PlannedNode {
                summary: NodeSummary {
                    kind,
                    type_name: String::new(),
                    child_count_hint: Some(child_ids.len()),
                    is_expandable: true,
                },
                edges,
                truncated,
                expanded: true,
            },
        )
    }

    fn mock() -> chronon_process::MockProcess {
        chronon_process::MockProcess::new(0)
    }

    fn atom_text(pv: &Preview) -> &str {
        match pv {
            Preview::Scalar(ScalarPreview::Atom { text, .. }) => text,
            other => panic!("expected atom, got {other:?}"),
        }
    }

    fn build(graph: &PlannedGraph, root: NodeId) -> Preview {
        let handle = mock();
        PreviewBuilder::new(4).build(&handle, &StubAdapter, graph, root)
    }

    #[test]
    fn maps_container_children_into_edges() {
        let (root_id, root_node) = container_node(100, NodeKind::Tuple, &[1, 2, 3], false);
        let mut nodes = HashMap::new();
        nodes.insert(root_id, root_node);
        for id in [1, 2, 3] {
            let (nid, node) = scalar_node(id);
            nodes.insert(nid, node);
        }
        let graph = PlannedGraph {
            roots: vec![root_id],
            nodes,
        };

        let Preview::Composite {
            kind,
            items,
            omitted,
            ..
        } = build(&graph, root_id)
        else {
            panic!("expected composite");
        };
        assert_eq!(kind, NodeKind::Tuple);
        assert_eq!(omitted, Omitted::None);
        assert_eq!(items.len(), 3);
        let texts: Vec<&str> = items
            .iter()
            .map(|e| match e {
                PreviewEdge::Value(v) => atom_text(v),
                other => panic!("expected value edge, got {other:?}"),
            })
            .collect();
        assert_eq!(texts, ["1", "2", "3"]);
    }

    #[test]
    fn empty_container_has_no_items_and_no_omission() {
        let (root_id, root_node) = container_node(100, NodeKind::Tuple, &[], false);
        let mut nodes = HashMap::new();
        nodes.insert(root_id, root_node);
        let graph = PlannedGraph {
            roots: vec![root_id],
            nodes,
        };

        let Preview::Composite { items, omitted, .. } = build(&graph, root_id) else {
            panic!("expected composite");
        };
        assert!(items.is_empty());
        assert_eq!(omitted, Omitted::None);
    }

    #[test]
    fn truncated_container_reports_counted_planner_omission() {
        // child_count_hint says 5 total; only 1 child planned -> Count(4).
        let (root_id, mut root_node) = container_node(100, NodeKind::Tuple, &[1], true);
        root_node.summary.child_count_hint = Some(5);
        let (child_id, child_node) = scalar_node(1);
        let mut nodes = HashMap::new();
        nodes.insert(root_id, root_node);
        nodes.insert(child_id, child_node);
        let graph = PlannedGraph {
            roots: vec![root_id],
            nodes,
        };

        let Preview::Composite { omitted, .. } = build(&graph, root_id) else {
            panic!("expected composite");
        };
        assert_eq!(omitted, Omitted::Count(4));
    }

    #[test]
    fn truncated_without_usable_hint_is_unknown() {
        let (root_id, mut root_node) = container_node(100, NodeKind::Tuple, &[1], true);
        root_node.summary.child_count_hint = None;
        let (child_id, child_node) = scalar_node(1);
        let mut nodes = HashMap::new();
        nodes.insert(root_id, root_node);
        nodes.insert(child_id, child_node);
        let graph = PlannedGraph {
            roots: vec![root_id],
            nodes,
        };

        let Preview::Composite { omitted, .. } = build(&graph, root_id) else {
            panic!("expected composite");
        };
        assert_eq!(omitted, Omitted::Unknown);
    }

    #[test]
    fn missing_child_node_becomes_unknown_sentinel() {
        // Root references child id 1, but the graph has no such node (quota drop).
        let (root_id, root_node) = container_node(100, NodeKind::Tuple, &[1], false);
        let mut nodes = HashMap::new();
        nodes.insert(root_id, root_node);
        let graph = PlannedGraph {
            roots: vec![root_id],
            nodes,
        };

        let Preview::Composite { items, .. } = build(&graph, root_id) else {
            panic!("expected composite");
        };
        assert_eq!(items.len(), 1);
        match &items[0] {
            PreviewEdge::Value(Preview::Scalar(ScalarPreview::Sentinel(Sentinel::Unknown))) => {}
            other => panic!("expected unknown sentinel, got {other:?}"),
        }
    }
}
