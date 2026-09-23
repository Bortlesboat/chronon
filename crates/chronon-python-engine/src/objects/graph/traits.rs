use crate::preview::ScalarPreview;

use super::model::{GraphEdge, NodeSummary};
use crate::Result;
use chronon_process::{ProcessMemory, RemoteAddress};

/// One item yielded by a [`ChildCursor`]: either a single element address
/// (lists, tuples, sets), a key-value pair of addresses (dicts), or a labeled
/// value address (object attributes).
pub(in crate::objects) type CursorItem = GraphEdge;

/// Iterator-like trait for walking the children of a container object in
/// remote process memory. Each call to [`next`](ChildCursor::next) advances to
/// the next child or key-value pair. Implementations may buffer remote reads;
/// an error leaves the cursor state implementation-defined and aborts planning.
pub(in crate::objects) trait ChildCursor<P: ProcessMemory> {
    /// Read and return the next child edge.
    fn next(&mut self, handle: &P) -> Result<Option<CursorItem>>;

    /// True when the cursor stopped without enumerating everything it knows may
    /// exist (e.g. filtering or scan limits), so the formatter shows an ellipsis
    /// just as it does for planner quota limits.
    fn is_incomplete(&self) -> bool {
        false
    }
}

/// Strategy interface that teaches the graph planner and formatter how to
/// inspect remote Python objects: classify them, open child iterators, and
/// render scalar values. Methods take `&mut self` so one frame-scoped adapter
/// can share remote-memory and type caches between planning and formatting.
pub(in crate::objects) trait GraphAdapter<P: ProcessMemory> {
    /// Classify the object at `addr` and return a lightweight summary.
    fn summarize(&mut self, handle: &P, addr: RemoteAddress) -> Result<NodeSummary>;

    /// Return a cursor over the children of the container at `addr`, or
    /// `None` if the object is a scalar.
    fn open_children(
        &mut self,
        handle: &P,
        addr: RemoteAddress,
        summary: &NodeSummary,
    ) -> Result<Option<Box<dyn ChildCursor<P>>>>;

    /// Build a scalar object (int, float, str, ...) into a [`ScalarPreview`] of
    /// raw data. Any memory bound (e.g. how many codepoints of a string to read)
    /// is the adapter's own concern via its limits. The display width is the
    /// CLI's, not the engine's.
    fn build_scalar(
        &mut self,
        handle: &P,
        addr: RemoteAddress,
        summary: &NodeSummary,
    ) -> Result<ScalarPreview>;
}
