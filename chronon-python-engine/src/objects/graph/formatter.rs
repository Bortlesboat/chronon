use super::model::{NodeId, NodeKind, PlannedEdge, PlannedGraph};
use super::traits::GraphAdapter;
use chronon_process::ProcessMemory;
use std::collections::HashSet;

const ELLIPSIS: &str = "...";
const MIN_ANY_CHILD_BUDGET: usize = 6;
const MIN_CONTAINER_CHILD_BUDGET: usize = 8;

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
        self.render_node(handle, adapter, graph, root, 0, self.max_chars)
    }

    fn render_node<P: ProcessMemory, A: GraphAdapter<P>>(
        &mut self,
        handle: &P,
        adapter: &A,
        graph: &PlannedGraph,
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

        let out = if let Some(node) = graph.nodes.get(&node_id) {
            match node.summary.kind {
                NodeKind::List => {
                    self.render_sequence(handle, adapter, graph, node, "[", "]", depth, max_chars)
                }
                NodeKind::Tuple => {
                    self.render_sequence(handle, adapter, graph, node, "(", ")", depth, max_chars)
                }
                NodeKind::Set => self.render_set(handle, adapter, graph, node, depth, max_chars),
                NodeKind::Dict => self.render_dict(handle, adapter, graph, node, depth, max_chars),
                _ => adapter
                    .render_scalar(handle, node_id.as_remote(), &node.summary, max_chars)
                    .unwrap_or_else(|_| "<?>".to_string()),
            }
        } else {
            ELLIPSIS.to_string()
        };

        self.active.remove(&node_id);
        cap_to_chars(out, max_chars)
    }

    fn render_sequence<P: ProcessMemory, A: GraphAdapter<P>>(
        &mut self,
        handle: &P,
        adapter: &A,
        graph: &PlannedGraph,
        node: &super::model::PlannedNode,
        open: &str,
        close: &str,
        depth: usize,
        max_chars: usize,
    ) -> String {
        let mut out = String::from(open);
        let mut remaining = max_chars.saturating_sub(chars_count(open) + chars_count(close));
        let mut first = true;
        let total_items = node
            .edges
            .iter()
            .filter(|e| matches!(e, PlannedEdge::Item(_)))
            .count();
        let mut rendered_items = 0usize;
        let mut omitted_for_budget = false;

        for edge in &node.edges {
            let PlannedEdge::Item(child) = edge else {
                continue;
            };
            if remaining <= ELLIPSIS.len() {
                omitted_for_budget = true;
                break;
            }
            if remaining < MIN_ANY_CHILD_BUDGET {
                omitted_for_budget = true;
                break;
            }
            if !first {
                if remaining < 2 {
                    omitted_for_budget = true;
                    break;
                }
                out.push_str(", ");
                remaining -= 2;
            }
            if is_container_node(graph, *child) && remaining < MIN_CONTAINER_CHILD_BUDGET {
                omitted_for_budget = true;
                break;
            }
            let child_s = self.render_node(handle, adapter, graph, *child, depth + 1, remaining);
            if child_s.is_empty() {
                omitted_for_budget = true;
                break;
            }
            let child_len = chars_count(&child_s);
            out.push_str(&child_s);
            remaining = remaining.saturating_sub(child_len);
            first = false;
            rendered_items += 1;
        }

        let omitted = node.truncated || omitted_for_budget || rendered_items < total_items;
        if omitted && remaining > ELLIPSIS.len() {
            if !first && remaining >= 5 {
                out.push_str(", ");
            }
            out.push_str(ELLIPSIS);
        }

        out.push_str(close);
        cap_to_chars(out, max_chars)
    }

    fn render_set<P: ProcessMemory, A: GraphAdapter<P>>(
        &mut self,
        handle: &P,
        adapter: &A,
        graph: &PlannedGraph,
        node: &super::model::PlannedNode,
        depth: usize,
        max_chars: usize,
    ) -> String {
        let is_frozenset = node.summary.type_name == "frozenset";
        if node.edges.is_empty() && !node.truncated {
            return if is_frozenset {
                cap_to_chars("frozenset()".to_string(), max_chars)
            } else {
                cap_to_chars("set()".to_string(), max_chars)
            };
        }

        if is_frozenset {
            let body =
                self.render_sequence(handle, adapter, graph, node, "{", "}", depth, max_chars);
            return cap_to_chars(format!("frozenset({body})"), max_chars);
        }

        self.render_sequence(handle, adapter, graph, node, "{", "}", depth, max_chars)
    }

    fn render_dict<P: ProcessMemory, A: GraphAdapter<P>>(
        &mut self,
        handle: &P,
        adapter: &A,
        graph: &PlannedGraph,
        node: &super::model::PlannedNode,
        depth: usize,
        max_chars: usize,
    ) -> String {
        let mut out = String::from("{");
        let mut remaining = max_chars.saturating_sub(2);
        let mut first = true;
        let total_items = node
            .edges
            .iter()
            .filter(|e| matches!(e, PlannedEdge::DictPair { .. }))
            .count();
        let mut rendered_items = 0usize;
        let mut omitted_for_budget = false;

        for edge in &node.edges {
            let PlannedEdge::DictPair { key, value } = edge else {
                continue;
            };
            if remaining <= ELLIPSIS.len() {
                omitted_for_budget = true;
                break;
            }
            if remaining < MIN_ANY_CHILD_BUDGET {
                omitted_for_budget = true;
                break;
            }
            let sep = if first { "" } else { ", " };
            let sep_len = chars_count(sep);
            if remaining <= sep_len {
                omitted_for_budget = true;
                break;
            }
            // Reserve separator budget up-front so key/value rendering sees
            // exactly the remaining pair budget.
            let pair_budget = remaining - sep_len;
            if pair_budget < (MIN_ANY_CHILD_BUDGET + 2) {
                omitted_for_budget = true;
                break;
            }

            let key_s = self.render_node(handle, adapter, graph, *key, depth + 1, pair_budget);
            let key_len = chars_count(&key_s);
            if key_s.is_empty() || key_len + 2 >= pair_budget {
                omitted_for_budget = true;
                break;
            }

            let value_budget = pair_budget - key_len - 2;
            if is_container_node(graph, *value) && value_budget < MIN_CONTAINER_CHILD_BUDGET {
                omitted_for_budget = true;
                break;
            }
            if value_budget < MIN_ANY_CHILD_BUDGET {
                omitted_for_budget = true;
                break;
            }
            let val_s = self.render_node(handle, adapter, graph, *value, depth + 1, value_budget);
            if val_s.is_empty() {
                omitted_for_budget = true;
                break;
            }
            let pair = format!("{key_s}: {val_s}");
            let pair_len = chars_count(&pair);
            if pair_len > pair_budget {
                omitted_for_budget = true;
                break;
            }

            if !first {
                out.push_str(", ");
            }
            out.push_str(&pair);
            // Deduct both separator and rendered pair. `pair_len` is validated
            // above to fit within `pair_budget`.
            remaining = remaining.saturating_sub(sep_len + pair_len);
            first = false;
            rendered_items += 1;
        }

        let omitted = node.truncated || omitted_for_budget || rendered_items < total_items;
        if omitted && remaining > ELLIPSIS.len() {
            if !first && remaining >= 5 {
                out.push_str(", ");
            }
            out.push_str(ELLIPSIS);
        }

        out.push('}');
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
        .map(|n| n.summary.kind.is_container())
        .unwrap_or(false)
}
