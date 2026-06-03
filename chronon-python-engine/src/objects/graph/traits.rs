use super::model::NodeSummary;
use chronon_process::{ProcessMemory, RemoteAddress, Result};

/// One item yielded by a [`ChildCursor`]: either a single element address
/// (lists, tuples, sets), a key-value pair of addresses (dicts), or a labeled
/// value address (object attributes).
#[derive(Debug, Clone)]
pub struct CursorItem {
    pub label: Option<String>,
    pub first: RemoteAddress,
    pub second: Option<RemoteAddress>,
}

impl CursorItem {
    #[must_use]
    pub fn single(addr: RemoteAddress) -> Self {
        Self {
            label: None,
            first: addr,
            second: None,
        }
    }

    #[must_use]
    pub fn pair(first: RemoteAddress, second: RemoteAddress) -> Self {
        Self {
            label: None,
            first,
            second: Some(second),
        }
    }

    #[must_use]
    pub fn labeled(label: String, value: RemoteAddress) -> Self {
        Self {
            label: Some(label),
            first: value,
            second: None,
        }
    }
}

/// Iterator-like trait for walking the children of a container object in
/// remote process memory.  Each call to [`next`](ChildCursor::next) reads
/// the next child (or key-value pair) from the remote address space.
pub trait ChildCursor<P: ProcessMemory> {
    fn next(&mut self, handle: &P) -> Result<Option<CursorItem>>;

    /// True when the cursor stopped without enumerating everything it knows may
    /// exist.
    ///
    /// This lets adapters report incomplete enumeration caused by filtering or
    /// scan limits, so the formatter can show an ellipsis just like it does for
    /// planner quota limits.
    fn is_incomplete(&self) -> bool {
        false
    }
}

/// Strategy interface that teaches the graph planner and formatter how to
/// inspect remote Python objects: classify them, open child iterators, and
/// render scalar values.
pub trait GraphAdapter<P: ProcessMemory> {
    /// Classify the object at `addr` and return a lightweight summary.
    fn summarize(&self, handle: &P, addr: RemoteAddress) -> Result<NodeSummary>;

    /// Return a cursor over the children of the container at `addr`, or
    /// `None` if the object is a scalar.
    fn open_children(
        &self,
        handle: &P,
        addr: RemoteAddress,
        summary: &NodeSummary,
    ) -> Result<Option<Box<dyn ChildCursor<P>>>>;

    /// Render a scalar object (int, float, str, ...) into at most `max_chars`
    /// characters of human-readable text.
    fn render_scalar(
        &self,
        handle: &P,
        addr: RemoteAddress,
        summary: &NodeSummary,
        max_chars: usize,
    ) -> Result<String>;
}
