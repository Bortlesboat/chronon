use chronon_process::RemoteAddress;
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct ContainerStyle {
    pub open: &'static str,
    pub close: &'static str,
    pub empty: &'static str,
    pub prefix: &'static str,
    pub suffix: &'static str,
    pub kv_separator: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NodeId(pub usize);

impl NodeId {
    #[must_use]
    pub fn as_remote(self) -> RemoteAddress {
        RemoteAddress::new(self.0)
    }
}

impl From<RemoteAddress> for NodeId {
    fn from(value: RemoteAddress) -> Self {
        Self(value.as_usize())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKind {
    None,
    Bool,
    Int,
    Float,
    String,
    Bytes,
    List,
    Tuple,
    Dict,
    Set,
    Generic,
}

impl NodeKind {
    #[must_use]
    pub const fn is_container(self) -> bool {
        matches!(self, Self::List | Self::Tuple | Self::Dict | Self::Set)
    }
}

#[derive(Debug, Clone)]
pub struct NodeSummary {
    pub kind: NodeKind,
    pub type_name: String,
    pub child_count_hint: Option<usize>,
    pub container_style: Option<ContainerStyle>,
}

#[derive(Debug, Clone, Copy)]
pub struct PlannedEdge {
    pub first: NodeId,
    pub second: Option<NodeId>,
}

impl PlannedEdge {
    pub fn children(&self) -> impl Iterator<Item = NodeId> {
        std::iter::once(self.first).chain(self.second)
    }
}

#[derive(Debug, Clone)]
pub struct PlannedNode {
    pub summary: NodeSummary,
    pub edges: Vec<PlannedEdge>,
    pub truncated: bool,
    pub expanded: bool,
}

#[derive(Debug, Clone, Default)]
pub struct PlannedGraph {
    pub roots: Vec<NodeId>,
    pub nodes: HashMap<NodeId, PlannedNode>,
}
