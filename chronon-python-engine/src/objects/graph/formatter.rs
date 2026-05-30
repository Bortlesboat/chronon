use super::model::{ContainerStyle, NodeId, PlannedGraph, PlannedNode};
use super::traits::GraphAdapter;
use chronon_process::ProcessMemory;
use std::collections::HashSet;

const ELLIPSIS: &str = "...";
const EDGE_SEP: &str = ", ";
const MIN_ANY_CHILD_BUDGET: usize = 6;
const MIN_CONTAINER_CHILD_BUDGET: usize = 8;

struct RenderCtx<'a, P, A> {
    handle: &'a P,
    adapter: &'a A,
    graph: &'a PlannedGraph,
}

pub struct GraphFormatter {
    max_depth: usize,
    max_chars: usize,
    active: HashSet<NodeId>,
}

impl GraphFormatter {
    #[must_use]
    pub fn new(max_depth: usize, max_chars: usize) -> Self {
        Self {
            max_depth,
            max_chars,
            active: HashSet::new(),
        }
    }

    pub fn render<P: ProcessMemory, A: GraphAdapter<P>>(
        &mut self,
        handle: &P,
        adapter: &A,
        graph: &PlannedGraph,
        root: NodeId,
    ) -> String {
        let ctx = RenderCtx {
            handle,
            adapter,
            graph,
        };
        self.render_node(&ctx, root, 0, self.max_chars)
    }

    fn render_node<P: ProcessMemory, A: GraphAdapter<P>>(
        &mut self,
        ctx: &RenderCtx<'_, P, A>,
        node_id: NodeId,
        depth: usize,
        max_chars: usize,
    ) -> String {
        if max_chars <= ELLIPSIS.len() {
            return ELLIPSIS[..max_chars].to_string();
        }
        if depth > self.max_depth {
            return cap_to_chars(ELLIPSIS.to_string(), max_chars);
        }
        if !self.active.insert(node_id) {
            return cap_to_chars("<recursion>".to_string(), max_chars);
        }

        let out = if let Some(node) = ctx.graph.nodes.get(&node_id) {
            if let Some(style) = &node.summary.container_style {
                self.render_container(ctx, node, style, depth, max_chars)
            } else {
                ctx.adapter
                    .render_scalar(ctx.handle, node_id.as_remote(), &node.summary, max_chars)
                    .unwrap_or_else(|_| "<?>".to_string())
            }
        } else {
            ELLIPSIS.to_string()
        };

        self.active.remove(&node_id);
        cap_to_chars(out, max_chars)
    }

    fn render_container<P: ProcessMemory, A: GraphAdapter<P>>(
        &mut self,
        ctx: &RenderCtx<'_, P, A>,
        node: &PlannedNode,
        style: &ContainerStyle,
        depth: usize,
        max_chars: usize,
    ) -> String {
        if node.edges.is_empty() && !node.truncated {
            return cap_to_chars(style.empty.to_string(), max_chars);
        }

        let prefix_len = chars_count(style.prefix);
        let suffix_len = chars_count(style.suffix);
        let open_len = chars_count(style.open);
        let close_len = chars_count(style.close);
        let kv_sep_len = chars_count(style.kv_separator);

        let mut out = String::from(style.open);
        let mut remaining =
            max_chars.saturating_sub(prefix_len + suffix_len + open_len + close_len);
        let mut first_edge = true;
        let total_items = node.edges.len();
        let mut rendered_items = 0usize;
        let mut omitted_for_budget = false;

        'edges: for edge in &node.edges {
            if remaining <= ELLIPSIS.len() || remaining < MIN_ANY_CHILD_BUDGET {
                omitted_for_budget = true;
                break;
            }

            let comma = if first_edge { "" } else { EDGE_SEP };
            let comma_len = chars_count(comma);
            if remaining <= comma_len {
                omitted_for_budget = true;
                break;
            }
            let edge_budget = remaining - comma_len;

            // Render all children in this edge, joined by kv_separator.
            let mut rendered = String::new();
            let mut child_budget = edge_budget;
            for (i, child) in edge.children().enumerate() {
                if i > 0 {
                    if child_budget < kv_sep_len + MIN_ANY_CHILD_BUDGET {
                        omitted_for_budget = true;
                        break 'edges;
                    }
                    child_budget -= kv_sep_len;
                    rendered.push_str(style.kv_separator);
                }
                if child_budget < MIN_ANY_CHILD_BUDGET {
                    omitted_for_budget = true;
                    break 'edges;
                }
                if is_container_node(ctx.graph, child) && child_budget < MIN_CONTAINER_CHILD_BUDGET
                {
                    omitted_for_budget = true;
                    break 'edges;
                }
                let child_s = self.render_node(ctx, child, depth + 1, child_budget);
                if child_s.is_empty() {
                    omitted_for_budget = true;
                    break 'edges;
                }
                child_budget = child_budget.saturating_sub(chars_count(&child_s));
                rendered.push_str(&child_s);
            }

            let rendered_len = chars_count(&rendered);
            if rendered_len > edge_budget {
                omitted_for_budget = true;
                break;
            }

            if !first_edge {
                out.push_str(EDGE_SEP);
            }
            out.push_str(&rendered);
            remaining = remaining.saturating_sub(comma_len + rendered_len);
            first_edge = false;
            rendered_items += 1;
        }

        let omitted = node.truncated || omitted_for_budget || rendered_items < total_items;
        if omitted && remaining > ELLIPSIS.len() {
            if !first_edge && remaining >= EDGE_SEP.len() + ELLIPSIS.len() {
                out.push_str(EDGE_SEP);
            }
            out.push_str(ELLIPSIS);
        } else if style.trailing_comma_singleton && rendered_items == 1 && !omitted {
            out.push(',');
        }

        out.push_str(style.close);

        if !style.prefix.is_empty() || !style.suffix.is_empty() {
            out = format!("{}{out}{}", style.prefix, style.suffix);
        }

        cap_to_chars(out, max_chars)
    }
}

fn chars_count(s: &str) -> usize {
    if s.is_ascii() {
        s.len()
    } else {
        s.chars().count()
    }
}

fn cap_to_chars(s: String, max_chars: usize) -> String {
    if chars_count(&s) <= max_chars {
        return s;
    }
    if max_chars <= ELLIPSIS.len() {
        return ELLIPSIS[..max_chars].to_string();
    }
    let mut out = String::new();
    for ch in s.chars().take(max_chars.saturating_sub(ELLIPSIS.len())) {
        out.push(ch);
    }
    out.push_str(ELLIPSIS);
    out
}

fn is_container_node(graph: &PlannedGraph, node: NodeId) -> bool {
    graph
        .nodes
        .get(&node)
        .map(|n| n.summary.container_style.is_some())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects::graph::model::{NodeKind, NodeSummary, PlannedEdge, PlannedNode};
    use crate::objects::graph::traits::{ChildCursor, GraphAdapter};
    use chronon_process::{ProcessMemory, RemoteAddress};
    use std::collections::HashMap;

    /// Minimal adapter that renders each scalar as its node address in decimal.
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
                container_style: None,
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

        fn render_scalar(
            &self,
            _handle: &P,
            addr: RemoteAddress,
            _summary: &NodeSummary,
            _max_chars: usize,
        ) -> chronon_process::Result<String> {
            Ok(addr.as_usize().to_string())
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
                    container_style: None,
                },
                edges: vec![],
                truncated: false,
                expanded: false,
            },
        )
    }

    fn container_node(
        id: usize,
        style: ContainerStyle,
        child_ids: &[usize],
        truncated: bool,
    ) -> (NodeId, PlannedNode) {
        let edges = child_ids
            .iter()
            .map(|&c| PlannedEdge {
                first: NodeId(c),
                second: None,
            })
            .collect();
        (
            NodeId(id),
            PlannedNode {
                summary: NodeSummary {
                    kind: NodeKind::Tuple,
                    type_name: String::new(),
                    child_count_hint: Some(child_ids.len()),
                    container_style: Some(style),
                },
                edges,
                truncated,
                expanded: true,
            },
        )
    }

    fn tuple_style() -> ContainerStyle {
        ContainerStyle {
            open: "(",
            close: ")",
            empty: "()",
            prefix: "",
            suffix: "",
            kv_separator: "",
            trailing_comma_singleton: true,
        }
    }

    fn list_style() -> ContainerStyle {
        ContainerStyle {
            open: "[",
            close: "]",
            empty: "[]",
            prefix: "",
            suffix: "",
            kv_separator: "",
            trailing_comma_singleton: false,
        }
    }

    fn mock() -> chronon_process::MockProcess {
        chronon_process::MockProcess::new(0)
    }

    #[test]
    fn single_element_tuple_has_trailing_comma() {
        let handle = mock();
        let (root_id, root_node) = container_node(100, tuple_style(), &[1], false);
        let (child_id, child_node) = scalar_node(1);
        let mut nodes = HashMap::new();
        nodes.insert(root_id, root_node);
        nodes.insert(child_id, child_node);
        let graph = PlannedGraph {
            roots: vec![root_id],
            nodes,
        };

        let mut fmt = GraphFormatter::new(4, 256);
        let result = fmt.render(&handle, &StubAdapter, &graph, root_id);
        assert_eq!(result, "(1,)");
    }

    #[test]
    fn multi_element_tuple_no_trailing_comma() {
        let handle = mock();
        let (root_id, root_node) = container_node(100, tuple_style(), &[1, 2, 3], false);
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

        let mut fmt = GraphFormatter::new(4, 256);
        let result = fmt.render(&handle, &StubAdapter, &graph, root_id);
        assert_eq!(result, "(1, 2, 3)");
    }

    #[test]
    fn empty_tuple_renders_parens() {
        let handle = mock();
        let (root_id, root_node) = container_node(100, tuple_style(), &[], false);
        let mut nodes = HashMap::new();
        nodes.insert(root_id, root_node);
        let graph = PlannedGraph {
            roots: vec![root_id],
            nodes,
        };

        let mut fmt = GraphFormatter::new(4, 256);
        let result = fmt.render(&handle, &StubAdapter, &graph, root_id);
        assert_eq!(result, "()");
    }

    #[test]
    fn single_element_list_no_trailing_comma() {
        let handle = mock();
        let (root_id, root_node) = container_node(100, list_style(), &[1], false);
        let (child_id, child_node) = scalar_node(1);
        let mut nodes = HashMap::new();
        nodes.insert(root_id, root_node);
        nodes.insert(child_id, child_node);
        let graph = PlannedGraph {
            roots: vec![root_id],
            nodes,
        };

        let mut fmt = GraphFormatter::new(4, 256);
        let result = fmt.render(&handle, &StubAdapter, &graph, root_id);
        assert_eq!(result, "[1]");
    }

    #[test]
    fn truncated_single_element_tuple_no_trailing_comma() {
        // When the container is truncated (more items than shown), we get
        // "..." instead of a trailing comma, even for tuples.
        let handle = mock();
        let (root_id, root_node) = container_node(100, tuple_style(), &[1], true);
        let (child_id, child_node) = scalar_node(1);
        let mut nodes = HashMap::new();
        nodes.insert(root_id, root_node);
        nodes.insert(child_id, child_node);
        let graph = PlannedGraph {
            roots: vec![root_id],
            nodes,
        };

        let mut fmt = GraphFormatter::new(4, 256);
        let result = fmt.render(&handle, &StubAdapter, &graph, root_id);
        assert!(
            result.contains("..."),
            "truncated tuple should show ellipsis, got: {result}"
        );
        assert!(
            !result.ends_with(",)"),
            "truncated tuple should not have trailing comma, got: {result}"
        );
    }
}
