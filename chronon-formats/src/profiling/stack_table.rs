//! Tree-based stack storage (prefix tree).
//!
//! Stores stacks as (prefix, frame) pairs for efficient prefix sharing.
//! This is the samply/Firefox Profiler approach.

use rustc_hash::{FxBuildHasher, FxHashMap};

use super::FrameId;

/// Index into the stack table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct StackId(u32);

impl StackId {
    /// Sentinel for "no stack" / empty stack / root.
    pub const NONE: StackId = StackId(u32::MAX);

    /// Get the index into the stack table.
    #[inline]
    #[must_use]
    pub fn index(self) -> usize {
        self.0 as usize
    }

    /// Check if this is the NONE sentinel.
    #[inline]
    #[must_use]
    pub fn is_none(self) -> bool {
        self.0 == u32::MAX
    }

    /// Create a new `StackId` from a raw index.
    #[inline]
    pub(crate) fn new(index: usize) -> Self {
        debug_assert!(index < usize::try_from(u32::MAX).expect("u32 fits in usize"));
        StackId(u32::try_from(index).expect("stack index must fit into u32"))
    }
}

impl std::fmt::Display for StackId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.is_none() {
            write!(f, "StackId(NONE)")
        } else {
            write!(f, "StackId({})", self.0)
        }
    }
}

impl From<usize> for StackId {
    fn from(val: usize) -> Self {
        Self::new(val)
    }
}

/// A stack node in the prefix tree.
///
/// Each node represents a single frame. The full stack is reconstructed by
/// following prefix pointers back to the root.
///
/// Example: Stack [main -> foo -> bar] (bar is leaf/innermost)
/// - StackId(0): prefix=NONE, frame=main   (root)
/// - StackId(1): prefix=0, frame=foo
/// - StackId(2): prefix=1, frame=bar       (leaf, sample points here)
#[derive(Debug, Clone, Copy)]
pub struct StackNode {
    /// Parent stack (caller), or NONE if this is the root frame.
    pub prefix: StackId,
    /// Frame at this position in the stack.
    pub frame: FrameId,
}

/// Stack table storing (prefix, frame) pairs.
///
/// Enables O(1) stack lookup and efficient sharing of common prefixes.
pub struct StackTable {
    /// Map from (prefix, frame) -> `StackId` for deduplication.
    map: FxHashMap<(StackId, FrameId), StackId>,
    /// Stack nodes in insertion order.
    nodes: Vec<StackNode>,
}

impl StackTable {
    /// Create a new stack table with default capacity.
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(8192)
    }

    /// Create a new stack table with the specified capacity.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            map: FxHashMap::with_capacity_and_hasher(capacity, FxBuildHasher),
            nodes: Vec::with_capacity(capacity),
        }
    }

    /// Get or create a stack node for (prefix, frame).
    ///
    /// Returns the `StackId` for this stack.
    #[inline]
    pub fn intern(&mut self, prefix: StackId, frame: FrameId) -> StackId {
        let key = (prefix, frame);
        if let Some(&id) = self.map.get(&key) {
            return id;
        }
        let id = StackId::new(self.nodes.len());
        self.map.insert(key, id);
        self.nodes.push(StackNode { prefix, frame });
        id
    }

    /// Build a full stack from a sequence of frame IDs.
    ///
    /// Frames should be in flamegraph order (outermost/root first, innermost/leaf last).
    /// Returns the `StackId` of the leaf node.
    #[inline]
    pub fn intern_stack(&mut self, frames: impl Iterator<Item = FrameId>) -> StackId {
        let mut stack_id = StackId::NONE;
        for frame_id in frames {
            stack_id = self.intern(stack_id, frame_id);
        }
        stack_id
    }

    /// Build a full stack from a slice of frame IDs.
    ///
    /// Frames should be in flamegraph order (outermost/root first, innermost/leaf last).
    #[inline]
    pub fn intern_stack_slice(&mut self, frames: &[FrameId]) -> StackId {
        self.intern_stack(frames.iter().copied())
    }

    #[inline]
    #[must_use]
    pub fn get(&self, id: StackId) -> Option<&StackNode> {
        self.nodes.get(id.index())
    }

    /// Reconstruct full frame list from leaf to root.
    ///
    /// Returns frames in stack order (innermost first, outermost last).
    #[must_use]
    pub fn reconstruct_stack(&self, leaf_id: StackId) -> Vec<FrameId> {
        let mut frames = Vec::new();
        let mut current = leaf_id;
        while let Some(node) = self.get(current) {
            frames.push(node.frame);
            current = node.prefix;
        }
        frames // innermost first, outermost last
    }

    /// Reconstruct full frame list in flamegraph order (outermost first).
    #[must_use]
    pub fn reconstruct_stack_flamegraph_order(&self, leaf_id: StackId) -> Vec<FrameId> {
        let mut frames = self.reconstruct_stack(leaf_id);
        frames.reverse();
        frames
    }

    /// Get the depth of a stack (number of frames).
    #[must_use]
    pub fn stack_depth(&self, leaf_id: StackId) -> usize {
        let mut depth = 0;
        let mut current = leaf_id;
        while let Some(node) = self.get(current) {
            depth += 1;
            current = node.prefix;
        }
        depth
    }

    /// Number of unique stack nodes.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Check if the table is empty.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Iterate over all stack nodes with their IDs.
    pub fn iter(&self) -> impl Iterator<Item = (StackId, &StackNode)> {
        self.nodes
            .iter()
            .enumerate()
            .map(|(i, n)| (StackId::new(i), n))
    }
}

impl Default for StackTable {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_intern_single() {
        let mut table = StackTable::new();

        let frame1 = FrameId::new(0);
        let frame2 = FrameId::new(1);

        // Single frame stack
        let stack1 = table.intern(StackId::NONE, frame1);
        assert!(!stack1.is_none());
        assert_eq!(table.len(), 1);

        // Same single frame - should return same ID
        let stack1_dup = table.intern(StackId::NONE, frame1);
        assert_eq!(stack1, stack1_dup);
        assert_eq!(table.len(), 1);

        // Different frame
        let stack2 = table.intern(StackId::NONE, frame2);
        assert_ne!(stack1, stack2);
        assert_eq!(table.len(), 2);
    }

    #[test]
    fn test_intern_stack() {
        let mut table = StackTable::new();

        let frames = [FrameId::new(0), FrameId::new(1), FrameId::new(2)];
        let stack_id = table.intern_stack(frames.iter().copied());

        // Reconstruct and verify
        let reconstructed = table.reconstruct_stack_flamegraph_order(stack_id);
        assert_eq!(reconstructed, frames);
    }

    #[test]
    fn test_prefix_sharing() {
        let mut table = StackTable::new();

        // Stack 1: [A, B, C]
        let frames1 = vec![FrameId::new(0), FrameId::new(1), FrameId::new(2)];
        let stack1 = table.intern_stack(frames1.iter().copied());
        let nodes_after_1 = table.len();

        // Stack 2: [A, B, D] - shares [A, B] prefix
        let frames2 = vec![FrameId::new(0), FrameId::new(1), FrameId::new(3)];
        let stack2 = table.intern_stack(frames2.iter().copied());
        let nodes_after_2 = table.len();

        // Should only add 1 new node (D), not 3
        assert_eq!(nodes_after_2 - nodes_after_1, 1);
        assert_ne!(stack1, stack2);

        // Both reconstruct correctly
        let r1 = table.reconstruct_stack_flamegraph_order(stack1);
        let r2 = table.reconstruct_stack_flamegraph_order(stack2);
        assert_eq!(r1, frames1);
        assert_eq!(r2, frames2);
    }

    #[test]
    fn test_stack_depth() {
        let mut table = StackTable::new();

        assert_eq!(table.stack_depth(StackId::NONE), 0);

        let frames = [FrameId::new(0), FrameId::new(1), FrameId::new(2)];
        let stack_id = table.intern_stack(frames.iter().copied());

        assert_eq!(table.stack_depth(stack_id), 3);
    }

    #[test]
    fn test_stack_id_display() {
        let id = StackId::from(42usize);
        assert_eq!(format!("{id}"), "StackId(42)");
        assert_eq!(format!("{}", StackId::NONE), "StackId(NONE)");
    }

    #[test]
    fn test_stack_id_from_usize() {
        let id = StackId::from(100usize);
        assert_eq!(id.index(), 100);
        assert!(!id.is_none());
    }
}
