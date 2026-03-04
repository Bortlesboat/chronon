use super::model::NodeSummary;
use chronon_process::{ProcessMemory, RemoteAddress, Result};

#[derive(Debug, Clone, Copy)]
pub struct CursorItem {
    pub first: RemoteAddress,
    pub second: Option<RemoteAddress>,
}

impl CursorItem {
    #[must_use]
    pub fn single(addr: RemoteAddress) -> Self {
        Self {
            first: addr,
            second: None,
        }
    }

    #[must_use]
    pub fn pair(first: RemoteAddress, second: RemoteAddress) -> Self {
        Self {
            first,
            second: Some(second),
        }
    }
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
