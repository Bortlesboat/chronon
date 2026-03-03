use super::model::NodeSummary;
use chronon_process::{ProcessMemory, RemoteAddress, Result};

#[derive(Debug, Clone, Copy)]
pub enum CursorItem {
    Item(RemoteAddress),
    DictPair {
        key: RemoteAddress,
        value: RemoteAddress,
    },
}

pub trait ChildCursor<P: ProcessMemory> {
    fn next(&mut self, handle: &P) -> Result<Option<CursorItem>>;
}

pub trait GraphAdapter<P: ProcessMemory> {
    fn summarize(&self, handle: &P, addr: RemoteAddress) -> Result<NodeSummary>;

    fn open_children(
        &self,
        handle: &P,
        addr: RemoteAddress,
        summary: &NodeSummary,
    ) -> Result<Option<Box<dyn ChildCursor<P>>>>;

    fn render_scalar(
        &self,
        handle: &P,
        addr: RemoteAddress,
        summary: &NodeSummary,
        max_chars: usize,
    ) -> Result<String>;
}
