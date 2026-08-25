//! Frame list types for efficient stack representation.

use std::borrow::Cow;
use std::iter::FusedIterator;
use std::rc::Rc;

use crate::native::{HybridFrame, NativeFrame, UnresolvedFrameIdentity};
use chronon_python_engine::FrameInfo;

#[inline]
fn add_size_hints(a: (usize, Option<usize>), b: (usize, Option<usize>)) -> (usize, Option<usize>) {
    let lo = a.0 + b.0;
    let hi = a.1.zip(b.1).map(|(x, y)| x + y);
    (lo, hi)
}

fn prepend<T: Clone>(head: T, tail: &[T]) -> Vec<T> {
    std::iter::once(head).chain(tail.iter().cloned()).collect()
}

/// Private inner representation of a frame list.
///
/// This enum is not exposed to users - they interact only through the
/// opaque `FrameList` struct and its iteration methods.
#[derive(Debug, Clone)]
enum FrameListInner {
    /// Owned vector of frames (no caching)
    Owned(Vec<FrameInfo>),
    /// Cached frames with optional fresh frames on top
    Cached {
        /// Fresh frames read from memory (top of stack)
        fresh: Vec<FrameInfo>,
        /// Cached tail from frame cache (Rc for O(1) clone)
        tail: Rc<Vec<FrameInfo>>,
        /// Start index into tail (frames before this were stale)
        start_idx: usize,
    },
    /// Hybrid stack containing both Python and native frames
    Hybrid(Vec<HybridFrame>),
    /// Native-only stack, kept in its original allocation
    Native(Vec<NativeFrame>),
}

/// An opaque collection of stack frames.
///
/// This type efficiently represents Python stack traces, supporting:
/// - Owned frames (newly read from memory)
/// - Cached frames (from the frame cache, O(1) clone)
/// - Hybrid frames (Python + native frames from hybrid unwinding)
/// - Native-only frames in their symbolizer-owned allocation
///
/// Users iterate over frames using the provided methods rather than
/// pattern matching on internal representation.
#[derive(Debug, Clone)]
pub struct FrameList {
    inner: FrameListInner,
}

/// Reference to a frame in a `FrameList`.
///
/// Used when iterating over hybrid stacks to distinguish Python
/// frames from native frames.
pub enum FrameRef<'a> {
    /// A Python frame with source information
    Python(&'a FrameInfo),
    /// A native (C/system) frame
    Native(&'a NativeFrame),
}

impl<'a> FrameRef<'a> {
    /// Check if this is a native frame.
    #[inline]
    #[must_use]
    pub fn is_native(&self) -> bool {
        matches!(self, FrameRef::Native(_))
    }

    /// Get the function name for this frame.
    #[must_use]
    pub fn func_name(&self) -> &'a str {
        match self {
            FrameRef::Python(f) => f.func_name.as_ref(),
            FrameRef::Native(f) => f.symbol().map_or("<unknown>", |s| s.name.as_ref()),
        }
    }

    /// Get the display name for this frame.
    ///
    /// Unsymbolized native frames use their program counter so callers do not
    /// collapse distinct frames into a shared unknown label.
    #[must_use]
    pub fn display_name(&self) -> Cow<'a, str> {
        match self {
            FrameRef::Python(f) => Cow::Borrowed(f.func_name.as_ref()),
            FrameRef::Native(f) => f.symbol().map_or_else(
                || match f.unresolved_identity() {
                    UnresolvedFrameIdentity::ModuleOffset { offset, .. } => {
                        let module = f.module_name().unwrap_or("<unknown>");
                        Cow::Owned(format!("<{module}+0x{offset:x}>"))
                    }
                    UnresolvedFrameIdentity::Address(pc) => Cow::Owned(format!("<0x{pc:x}>")),
                },
                |s| Cow::Borrowed(s.name.as_ref()),
            ),
        }
    }

    /// Get the native module, or `<unknown>` for unsymbolized and Python frames.
    #[must_use]
    pub fn module_or_unknown(&self) -> &'a str {
        match self {
            FrameRef::Python(_) => "<unknown>",
            FrameRef::Native(f) => f.module_name().unwrap_or("<unknown>"),
        }
    }

    /// Get the Python frame if this is a Python frame.
    #[must_use]
    pub fn as_python(&self) -> Option<&'a FrameInfo> {
        match self {
            FrameRef::Python(f) => Some(f),
            FrameRef::Native(_) => None,
        }
    }
}

impl FrameList {
    /// Create a frame list from an owned vector of frames.
    ///
    /// This is primarily used internally by the frame walking code and for testing.
    #[inline]
    #[must_use]
    pub fn owned(frames: Vec<FrameInfo>) -> Self {
        FrameList {
            inner: FrameListInner::Owned(frames),
        }
    }

    /// Wrap shared frames without copying them.
    #[inline]
    #[must_use]
    pub(crate) fn from_cache(cached: Rc<Vec<FrameInfo>>) -> Self {
        FrameList {
            inner: FrameListInner::Cached {
                fresh: Vec::new(),
                tail: cached,
                start_idx: 0,
            },
        }
    }

    /// Create a frame list with fresh frames and a shared tail.
    ///
    /// # Panics
    ///
    /// Panics in debug builds if `cached_start_idx > cached_tail.len()`.
    #[inline]
    #[must_use]
    pub(crate) fn chain(
        fresh: Vec<FrameInfo>,
        cached_tail: Rc<Vec<FrameInfo>>,
        cached_start_idx: usize,
    ) -> Self {
        debug_assert!(
            cached_start_idx <= cached_tail.len(),
            "cached_start_idx ({}) must be <= cached_tail.len() ({})",
            cached_start_idx,
            cached_tail.len()
        );
        FrameList {
            inner: FrameListInner::Cached {
                fresh,
                tail: cached_tail,
                start_idx: cached_start_idx,
            },
        }
    }

    /// Create a frame list from a hybrid stack (Python + native frames).
    ///
    /// This is primarily used internally by the hybrid unwinder.
    #[inline]
    #[must_use]
    pub fn from_hybrid(hybrid: Vec<HybridFrame>) -> Self {
        FrameList {
            inner: FrameListInner::Hybrid(hybrid),
        }
    }

    #[inline]
    #[must_use]
    pub(crate) fn from_native(native: Vec<NativeFrame>) -> Self {
        FrameList {
            inner: FrameListInner::Native(native),
        }
    }

    /// Return a copy with a synthetic Python frame at the leaf of the stack.
    ///
    /// Stack-order iterators yield this frame first; flamegraph-order iterators
    /// yield it last. The original list and any shared frame-cache tail remain
    /// unchanged.
    #[must_use]
    pub fn with_leaf_frame(&self, frame: FrameInfo) -> Self {
        let inner = match &self.inner {
            FrameListInner::Owned(frames) => FrameListInner::Owned(prepend(frame, frames)),
            FrameListInner::Cached {
                fresh,
                tail,
                start_idx,
            } => FrameListInner::Cached {
                fresh: prepend(frame, fresh),
                tail: Rc::clone(tail),
                start_idx: *start_idx,
            },
            FrameListInner::Hybrid(stack) => {
                FrameListInner::Hybrid(prepend(HybridFrame::Python(frame), stack))
            }
            FrameListInner::Native(stack) => {
                let mut hybrid = Vec::with_capacity(stack.len() + 1);
                hybrid.push(HybridFrame::Python(frame));
                hybrid.extend(stack.iter().cloned().map(HybridFrame::Native));
                FrameListInner::Hybrid(hybrid)
            }
        };
        Self { inner }
    }

    /// Get the number of frames in the list.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        match &self.inner {
            FrameListInner::Owned(v) => v.len(),
            FrameListInner::Cached {
                fresh,
                tail,
                start_idx,
            } => fresh.len() + (tail.len() - start_idx),
            FrameListInner::Hybrid(h) => h.len(),
            FrameListInner::Native(n) => n.len(),
        }
    }

    /// Check if the frame list is empty.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Iterate over Python frames in stack order (top to bottom).
    ///
    /// For hybrid stacks, this only returns Python frames (native frames are skipped).
    /// Use `iter_all()` to iterate over all frames including native.
    #[inline]
    #[must_use]
    pub(crate) fn iter(&self) -> FrameListIter<'_> {
        match &self.inner {
            FrameListInner::Owned(v) => FrameListIter::Owned(v.iter()),
            FrameListInner::Cached {
                fresh,
                tail,
                start_idx,
            } => FrameListIter::Cached {
                fresh_iter: fresh.iter(),
                cached_iter: tail[*start_idx..].iter(),
            },
            FrameListInner::Hybrid(h) => FrameListIter::Hybrid(h.iter()),
            FrameListInner::Native(_) => FrameListIter::Native,
        }
    }

    /// Iterate over all frames (Python + Native) in stack order (top to bottom).
    ///
    /// Returns `FrameRef` enum to distinguish Python from native frames.
    /// Python-only stacks yield Python frames; native-only stacks yield native frames.
    #[inline]
    #[must_use]
    pub fn iter_all(&self) -> impl DoubleEndedIterator<Item = FrameRef<'_>> + FusedIterator + '_ {
        match &self.inner {
            FrameListInner::Owned(v) => FrameListAllStackIter::Owned(v.iter()),
            FrameListInner::Cached {
                fresh,
                tail,
                start_idx,
            } => FrameListAllStackIter::Cached {
                fresh_iter: fresh.iter(),
                cached_iter: tail[*start_idx..].iter(),
                in_fresh: true,
            },
            FrameListInner::Hybrid(h) => FrameListAllStackIter::Hybrid(h.iter()),
            FrameListInner::Native(n) => FrameListAllStackIter::Native(n.iter()),
        }
    }

    /// Iterate over all frames (Python + Native) in flamegraph order (bottom to top).
    ///
    /// Returns `FrameRef` enum to distinguish Python from native frames.
    /// Python-only stacks yield Python frames; native-only stacks yield native frames.
    #[inline]
    pub fn iter_all_flamegraph_order(
        &self,
    ) -> impl DoubleEndedIterator<Item = FrameRef<'_>> + FusedIterator + '_ {
        self.iter_all().rev()
    }

    /// Convert to an owned Vec of Python frames.
    ///
    /// This copies frames if they are cached. For hybrid stacks, only
    /// Python frames are included (native frames are filtered out).
    #[must_use]
    pub(crate) fn into_vec(self) -> Vec<FrameInfo> {
        match self.inner {
            FrameListInner::Owned(v) => v,
            FrameListInner::Cached {
                mut fresh,
                tail,
                start_idx,
            } => {
                fresh.extend(tail[start_idx..].iter().cloned());
                fresh
            }
            FrameListInner::Hybrid(h) => h
                .into_iter()
                .filter_map(|f| match f {
                    HybridFrame::Python(pf) => Some(pf),
                    HybridFrame::Native(_) => None,
                })
                .collect(),
            FrameListInner::Native(_) => Vec::new(),
        }
    }
}

impl Default for FrameList {
    fn default() -> Self {
        Self {
            inner: FrameListInner::Owned(Vec::new()),
        }
    }
}

/// Iterator over Python frames in a `FrameList` (stack order: top to bottom).
pub enum FrameListIter<'a> {
    Owned(std::slice::Iter<'a, FrameInfo>),
    Cached {
        fresh_iter: std::slice::Iter<'a, FrameInfo>,
        cached_iter: std::slice::Iter<'a, FrameInfo>,
    },
    Hybrid(std::slice::Iter<'a, HybridFrame>),
    Native,
}

impl<'a> Iterator for FrameListIter<'a> {
    type Item = &'a FrameInfo;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            FrameListIter::Owned(iter) => iter.next(),
            FrameListIter::Cached {
                fresh_iter,
                cached_iter,
            } => fresh_iter.next().or_else(|| cached_iter.next()),
            FrameListIter::Hybrid(iter) => {
                // Skip native frames, only return Python frames
                loop {
                    match iter.next()? {
                        HybridFrame::Python(pf) => return Some(pf),
                        HybridFrame::Native(_) => {}
                    }
                }
            }
            FrameListIter::Native => None,
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            FrameListIter::Owned(iter) => iter.size_hint(),
            FrameListIter::Cached {
                fresh_iter,
                cached_iter,
            } => add_size_hints(fresh_iter.size_hint(), cached_iter.size_hint()),
            FrameListIter::Hybrid(iter) => {
                // Can't know exact count without iterating (some may be native)
                let (_, hi) = iter.size_hint();
                (0, hi)
            }
            FrameListIter::Native => (0, Some(0)),
        }
    }
}

impl<'a> IntoIterator for &'a FrameList {
    type Item = &'a FrameInfo;
    type IntoIter = FrameListIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl DoubleEndedIterator for FrameListIter<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        match self {
            FrameListIter::Owned(iter) => iter.next_back(),
            FrameListIter::Cached {
                fresh_iter,
                cached_iter,
            } => cached_iter.next_back().or_else(|| fresh_iter.next_back()),
            FrameListIter::Hybrid(iter) => {
                // Skip native frames, only return Python frames
                loop {
                    match iter.next_back()? {
                        HybridFrame::Python(pf) => return Some(pf),
                        HybridFrame::Native(_) => {}
                    }
                }
            }
            FrameListIter::Native => None,
        }
    }
}

/// Iterator over all frames (Python + Native) in stack order (top to bottom).
enum FrameListAllStackIter<'a> {
    Owned(std::slice::Iter<'a, FrameInfo>),
    Cached {
        fresh_iter: std::slice::Iter<'a, FrameInfo>,
        cached_iter: std::slice::Iter<'a, FrameInfo>,
        in_fresh: bool,
    },
    Hybrid(std::slice::Iter<'a, HybridFrame>),
    Native(std::slice::Iter<'a, NativeFrame>),
}

impl<'a> Iterator for FrameListAllStackIter<'a> {
    type Item = FrameRef<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            FrameListAllStackIter::Owned(iter) => iter.next().map(FrameRef::Python),
            FrameListAllStackIter::Cached {
                fresh_iter,
                cached_iter,
                in_fresh,
            } => {
                if *in_fresh {
                    if let Some(frame) = fresh_iter.next() {
                        return Some(FrameRef::Python(frame));
                    }
                    *in_fresh = false;
                }
                cached_iter.next().map(FrameRef::Python)
            }
            FrameListAllStackIter::Hybrid(iter) => iter.next().map(|f| match f {
                HybridFrame::Python(pf) => FrameRef::Python(pf),
                HybridFrame::Native(nf) => FrameRef::Native(nf),
            }),
            FrameListAllStackIter::Native(iter) => iter.next().map(FrameRef::Native),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            FrameListAllStackIter::Owned(iter) => iter.size_hint(),
            FrameListAllStackIter::Cached {
                fresh_iter,
                cached_iter,
                ..
            } => add_size_hints(fresh_iter.size_hint(), cached_iter.size_hint()),
            FrameListAllStackIter::Hybrid(iter) => iter.size_hint(),
            FrameListAllStackIter::Native(iter) => iter.size_hint(),
        }
    }
}

impl<'a> DoubleEndedIterator for FrameListAllStackIter<'a> {
    fn next_back(&mut self) -> Option<Self::Item> {
        match self {
            FrameListAllStackIter::Owned(iter) => iter.next_back().map(FrameRef::Python),
            FrameListAllStackIter::Cached {
                fresh_iter,
                cached_iter,
                ..
            } => cached_iter
                .next_back()
                .or_else(|| fresh_iter.next_back())
                .map(FrameRef::Python),
            FrameListAllStackIter::Hybrid(iter) => iter.next_back().map(|frame| match frame {
                HybridFrame::Python(frame) => FrameRef::Python(frame),
                HybridFrame::Native(frame) => FrameRef::Native(frame),
            }),
            FrameListAllStackIter::Native(iter) => iter.next_back().map(FrameRef::Native),
        }
    }
}

// FusedIterator implementations - these iterators never return Some after returning None.
impl FusedIterator for FrameListIter<'_> {}
impl FusedIterator for FrameListAllStackIter<'_> {}

#[cfg(test)]
#[path = "list_tests.rs"]
mod tests;
