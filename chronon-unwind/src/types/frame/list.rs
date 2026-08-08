//! Frame list types for efficient stack representation.

use std::borrow::Cow;
use std::iter::FusedIterator;
use std::rc::Rc;

use crate::native::{HybridFrame, NativeFrame};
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
}

/// An opaque collection of stack frames.
///
/// This type efficiently represents Python stack traces, supporting:
/// - Owned frames (newly read from memory)
/// - Cached frames (from the frame cache, O(1) clone)
/// - Hybrid frames (Python + native frames from hybrid unwinding)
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
            FrameRef::Native(f) => f.symbol.as_ref().map_or("<unknown>", |s| s.name.as_ref()),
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
            FrameRef::Native(f) => f.symbol.as_ref().map_or_else(
                || Cow::Owned(format!("<0x{:x}>", f.pc)),
                |s| Cow::Borrowed(s.name.as_ref()),
            ),
        }
    }

    /// Get the native module, or `<unknown>` for unsymbolized and Python frames.
    #[must_use]
    pub fn module_or_unknown(&self) -> &'a str {
        match self {
            FrameRef::Python(_) => "<unknown>",
            FrameRef::Native(f) => f.symbol.as_ref().map_or("<unknown>", |s| s.module.as_ref()),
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
        }
    }

    /// Iterate over all frames (Python + Native) in stack order (top to bottom).
    ///
    /// Returns `FrameRef` enum to distinguish Python from native frames.
    /// For non-hybrid stacks, all frames are Python.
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
        }
    }

    /// Iterate over all frames (Python + Native) in flamegraph order (bottom to top).
    ///
    /// Returns `FrameRef` enum to distinguish Python from native frames.
    /// For non-hybrid stacks, all frames are Python.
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
        }
    }
}

// FusedIterator implementations - these iterators never return Some after returning None.
impl FusedIterator for FrameListIter<'_> {}
impl FusedIterator for FrameListAllStackIter<'_> {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::{NativeSymbol, NativeSymbolFlags, SourceLocation};
    use chronon_python_engine::LocationInfo;

    /// Helper to create a test `FrameInfo`.
    fn make_frame(func: &str, file: &str, line: i32) -> FrameInfo {
        FrameInfo {
            file_name: file.into(),
            location: LocationInfo {
                lineno: line,
                end_lineno: line,
                column: 0,
                end_column: 0,
            },
            func_name: func.into(),
            opcode: None,
            is_entry: false,
            basename_start: chronon_process::basename_start(file),
        }
    }

    #[test]
    fn test_frame_list_from_cache() {
        let cached = Rc::new(vec![
            make_frame("cached1", "cache.py", 1),
            make_frame("cached2", "cache.py", 2),
        ]);
        let list = FrameList::from_cache(Rc::clone(&cached));

        // Should have length of cached vec
        assert_eq!(list.len(), 2);
        assert!(!list.is_empty());
    }

    #[test]
    fn test_frame_list_chain() {
        let fresh_frames = vec![make_frame("fresh1", "new.py", 10)];
        let cached = Rc::new(vec![
            make_frame("cached1", "cache.py", 1),
            make_frame("cached2", "cache.py", 2),
            make_frame("cached3", "cache.py", 3),
        ]);

        let list = FrameList::chain(fresh_frames, Rc::clone(&cached), 1);

        // fresh (1) + cached[1..] (2) = 3
        assert_eq!(list.len(), 3);
    }

    #[test]
    fn test_frame_list_len_chain() {
        let fresh = vec![make_frame("fresh", "new.py", 1)];
        let cached = Rc::new(vec![
            make_frame("cached1", "cache.py", 1),
            make_frame("cached2", "cache.py", 2),
        ]);

        let list = FrameList::chain(fresh, cached, 0);
        // 1 fresh + 2 cached = 3
        assert_eq!(list.len(), 3);
    }

    #[test]
    fn test_frame_list_len_chain_with_offset() {
        let fresh = vec![make_frame("fresh", "new.py", 1)];
        let cached = Rc::new(vec![
            make_frame("cached1", "cache.py", 1),
            make_frame("cached2", "cache.py", 2),
            make_frame("cached3", "cache.py", 3),
            make_frame("cached4", "cache.py", 4),
        ]);

        // Start from index 2, so only cached3 and cached4 are included
        let list = FrameList::chain(fresh, cached, 2);
        // 1 fresh + 2 cached = 3
        assert_eq!(list.len(), 3);
    }

    #[test]
    fn test_frame_list_iter_owned() {
        let list = FrameList::owned(vec![
            make_frame("first", "test.py", 1),
            make_frame("second", "test.py", 2),
            make_frame("third", "test.py", 3),
        ]);

        let names: Vec<&str> = list.iter().map(|f| f.func_name.as_ref()).collect();
        assert_eq!(names, vec!["first", "second", "third"]);
    }

    #[test]
    fn test_frame_list_iter_chain() {
        let fresh = vec![
            make_frame("fresh1", "new.py", 1),
            make_frame("fresh2", "new.py", 2),
        ];
        let cached = Rc::new(vec![
            make_frame("cached1", "cache.py", 10),
            make_frame("cached2", "cache.py", 20),
        ]);

        let list = FrameList::chain(fresh, cached, 0);

        // Chain iterator yields fresh first, then cached
        let names: Vec<&str> = list.iter().map(|f| f.func_name.as_ref()).collect();
        assert_eq!(names, vec!["fresh1", "fresh2", "cached1", "cached2"]);
    }

    #[test]
    fn test_frame_list_iter_size_hint() {
        let fresh = vec![make_frame("f1", "new.py", 1)];
        let cached = Rc::new(vec![
            make_frame("c1", "cache.py", 1),
            make_frame("c2", "cache.py", 2),
        ]);

        let list = FrameList::chain(fresh, cached, 0);
        let iter = list.iter();

        let (lo, hi) = iter.size_hint();
        assert_eq!(lo, 3);
        assert_eq!(hi, Some(3));
    }

    #[test]
    fn test_frame_list_iter_double_ended() {
        let fresh = vec![make_frame("fresh", "new.py", 1)];
        let cached = Rc::new(vec![
            make_frame("cached1", "cache.py", 10),
            make_frame("cached2", "cache.py", 20),
        ]);

        let list = FrameList::chain(fresh, cached, 0);
        let mut iter = list.iter();

        // next_back should yield from cached first (in reverse)
        assert_eq!(iter.next_back().unwrap().func_name.as_ref(), "cached2");
        assert_eq!(iter.next_back().unwrap().func_name.as_ref(), "cached1");
        assert_eq!(iter.next_back().unwrap().func_name.as_ref(), "fresh");
        assert!(iter.next_back().is_none());
    }

    #[test]
    fn test_frame_list_into_vec_owned() {
        let frames = vec![make_frame("a", "test.py", 1), make_frame("b", "test.py", 2)];
        let list = FrameList::owned(frames);

        let result = list.into_vec();
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].func_name.as_ref(), "a");
        assert_eq!(result[1].func_name.as_ref(), "b");
    }

    #[test]
    fn test_frame_list_into_vec_chain() {
        let fresh = vec![make_frame("fresh", "new.py", 1)];
        let cached = Rc::new(vec![
            make_frame("cached1", "cache.py", 10),
            make_frame("cached2", "cache.py", 20),
        ]);

        let list = FrameList::chain(fresh, cached, 0);
        let result = list.into_vec();

        assert_eq!(result.len(), 3);
        assert_eq!(result[0].func_name.as_ref(), "fresh");
        assert_eq!(result[1].func_name.as_ref(), "cached1");
        assert_eq!(result[2].func_name.as_ref(), "cached2");
    }

    #[test]
    fn test_frame_list_iter_all_flamegraph_order_owned() {
        let list = FrameList::owned(vec![
            make_frame("top", "test.py", 1),
            make_frame("bottom", "test.py", 2),
        ]);

        let refs: Vec<_> = list.iter_all_flamegraph_order().collect();
        assert_eq!(refs.len(), 2);

        // All should be Python frames
        assert!(matches!(refs[0], FrameRef::Python(_)));
        assert!(matches!(refs[1], FrameRef::Python(_)));

        // Check names in flamegraph order
        assert_eq!(refs[0].display_name(), "bottom");
        assert_eq!(refs[1].display_name(), "top");
    }

    #[test]
    fn leaf_frame_extends_owned_stack_without_changing_original() {
        // GIVEN
        let list = FrameList::owned(vec![
            make_frame("top", "test.py", 1),
            make_frame("bottom", "test.py", 2),
        ]);

        // WHEN
        let extended = list.with_leaf_frame(FrameInfo::synthetic("syscall: read(/tmp/input)"));

        // THEN
        assert_eq!(
            list.iter_all()
                .map(|frame| frame.func_name())
                .collect::<Vec<_>>(),
            ["top", "bottom"]
        );
        assert_eq!(
            extended
                .iter_all()
                .map(|frame| frame.func_name())
                .collect::<Vec<_>>(),
            ["syscall: read(/tmp/input)", "top", "bottom"]
        );
        assert_eq!(
            extended
                .iter_all_flamegraph_order()
                .map(|frame| frame.func_name())
                .collect::<Vec<_>>(),
            ["bottom", "top", "syscall: read(/tmp/input)"]
        );
    }

    #[test]
    fn leaf_frame_does_not_copy_or_pollute_shared_cache_tail() {
        // GIVEN
        let cached = Rc::new(vec![make_frame("cached", "test.py", 1)]);
        let list = FrameList::chain(Vec::new(), Rc::clone(&cached), 0);

        // WHEN
        let extended = list.with_leaf_frame(FrameInfo::synthetic("syscall:futex"));

        // THEN
        assert!(Rc::ptr_eq(
            &cached,
            match &extended.inner {
                FrameListInner::Cached { tail, .. } => tail,
                _ => panic!("expected cached frame list"),
            }
        ));
        assert_eq!(cached.len(), 1);
        assert_eq!(list.len(), 1);
        assert_eq!(extended.len(), 2);
        assert_eq!(
            extended
                .iter_all_flamegraph_order()
                .map(|frame| frame.func_name())
                .collect::<Vec<_>>(),
            ["cached", "syscall:futex"]
        );
    }

    #[test]
    fn leaf_frame_preserves_hybrid_native_frames() {
        // GIVEN
        let native = NativeFrame {
            pc: 0x1234,
            sp: 0x5678,
            symbol: None,
            is_python_runtime: false,
            kind: crate::native::NativeFrameKind::Native,
        };
        let list = FrameList::from_hybrid(vec![
            HybridFrame::Python(make_frame("python", "test.py", 1)),
            HybridFrame::Native(native),
        ]);

        // WHEN
        let extended = list.with_leaf_frame(FrameInfo::synthetic("syscall: read(/tmp/input)"));
        let frames: Vec<_> = extended.iter_all().collect();

        // THEN
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0].func_name(), "syscall: read(/tmp/input)");
        assert!(matches!(frames[1], FrameRef::Python(_)));
        assert!(frames[2].is_native());
        assert_eq!(
            extended
                .iter_all_flamegraph_order()
                .last()
                .map(|frame| frame.func_name()),
            Some("syscall: read(/tmp/input)")
        );
    }

    #[test]
    fn test_frame_list_all_iter_size_hint_for_chain() {
        let fresh = vec![make_frame("fresh", "new.py", 1)];
        let cached = Rc::new(vec![
            make_frame("cached_bottom", "cache.py", 10),
            make_frame("cached_middle", "cache.py", 20),
        ]);
        let list = FrameList::chain(fresh, cached, 0);

        assert_eq!(list.iter_all_flamegraph_order().size_hint(), (3, Some(3)));
        assert_eq!(list.iter_all().size_hint(), (3, Some(3)));
        assert_eq!(
            list.iter_all_flamegraph_order()
                .map(|frame| frame.display_name().into_owned())
                .collect::<Vec<_>>(),
            ["cached_middle", "cached_bottom", "fresh"]
        );
    }

    #[test]
    fn test_python_frame_ref_methods() {
        let frame = make_frame("test_func", "test.py", 42);
        let py_ref = FrameRef::Python(&frame);

        assert!(!py_ref.is_native());
        assert_eq!(py_ref.display_name(), "test_func");
        assert_eq!(py_ref.module_or_unknown(), "<unknown>");
        assert!(py_ref.as_python().is_some());
    }

    #[test]
    fn test_symbolized_native_frame_ref_methods() {
        let frame = NativeFrame {
            pc: 0x1234,
            sp: 0x5678,
            symbol: Some(
                NativeSymbol::with_flags(
                    "native_func",
                    SourceLocation {
                        file: Some("src/native.rs".into()),
                        line: Some(27),
                        ..Default::default()
                    },
                    "libnative.so",
                    0x10,
                    NativeSymbolFlags::default(),
                )
                .into(),
            ),
            is_python_runtime: false,
            kind: Default::default(),
        };
        let native_ref = FrameRef::Native(&frame);

        assert_eq!(native_ref.display_name(), "native_func");
        assert_eq!(native_ref.module_or_unknown(), "libnative.so");
        assert!(native_ref.as_python().is_none());
    }

    #[test]
    fn test_unsymbolized_native_frame_ref_fallbacks() {
        let frame = NativeFrame {
            pc: 0x1234,
            sp: 0x5678,
            symbol: None,
            is_python_runtime: false,
            kind: Default::default(),
        };
        let native_ref = FrameRef::Native(&frame);

        assert_eq!(native_ref.display_name(), "<0x1234>");
        assert_eq!(native_ref.module_or_unknown(), "<unknown>");
    }
}
