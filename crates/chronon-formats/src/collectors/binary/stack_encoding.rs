//! Per-thread stack interning for the binary collector.
//!
//! Live stacks arrive leaf first but are cached and written root first. The
//! cache keeps at most 4,096 threads and 65,536 retained vector slots. Prepared
//! replay bypasses this per-thread cache because its stack handles already
//! provide reuse.

use std::fs::File;
use std::io::BufWriter;
use std::num::NonZeroUsize;
use std::rc::{Rc, Weak};

use chronon_model::{FrameList, FrameRef, NativeFrameKind, UnresolvedFrameIdentity};
use lru::LruCache;

#[cfg(test)]
use super::super::binary_format::Error as BinaryError;
use super::super::binary_format::{
    FrameEncoding, ProfileFramePosition, ProfileWriter, Result as BinaryResult,
};
use super::super::stacks::{FrameFilters, FramePreprocessor};
use super::super::thread_key::ThreadKey;

/// Interns visible stacks and reuses the unchanged root-first suffix per thread.
pub(super) struct StackEncoder {
    frame_indices: Vec<u32>,
    preprocessor: FramePreprocessor,
    stack_cache: StackCache,
}

impl StackEncoder {
    pub(super) fn new() -> Self {
        Self {
            frame_indices: Vec::with_capacity(128),
            preprocessor: FramePreprocessor::default(),
            stack_cache: StackCache::new(),
        }
    }

    pub(super) fn encode(
        &mut self,
        owner: ThreadKey,
        frame_list: &FrameList,
        writer: &mut ProfileWriter<BufWriter<File>>,
        filters: FrameFilters,
    ) -> BinaryResult<&[u32]> {
        let Self {
            frame_indices,
            preprocessor,
            stack_cache,
        } = self;
        stack_cache.update(owner, |cached_stack| {
            update_cached_stack(
                writer,
                frame_indices,
                filters,
                preprocessor,
                cached_stack,
                frame_list,
            )
        })?;
        Ok(frame_indices)
    }

    pub(super) fn prepare(
        &mut self,
        frame_list: &FrameList,
        writer: &mut ProfileWriter<BufWriter<File>>,
        filters: FrameFilters,
    ) -> BinaryResult<Option<Box<[u32]>>> {
        let mut frames = frame_list
            .iter_all_flamegraph_order()
            .filter(|frame| !self.preprocessor.skip_frame(filters, frame));
        let Some(first) = frames.next() else {
            return Ok(None);
        };
        let mut indices = Vec::with_capacity(frame_list.len());
        for frame in std::iter::once(first).chain(frames) {
            let (_, index) = writer.intern_frame_ref(&frame, FrameEncoding::Source)?;
            indices.push(index);
        }
        Ok(Some(indices.into_boxed_slice()))
    }
}

const STACK_CACHE_CAPACITY: usize = 4096;
// Bound retained stack storage independently of the number of cached threads.
const STACK_CACHE_MAX_FRAME_SLOTS: usize = 65_536;

/// Frame identity retained for comparison with the next sample.
enum CachedFrameKey {
    Python {
        func: Rc<str>,
        file: Rc<str>,
    },
    NativeSymbol {
        name: Rc<str>,
        file: Rc<str>,
        kind: NativeFrameKind,
    },
    NativeUnresolved {
        identity: UnresolvedFrameIdentity<Rc<str>>,
        kind: NativeFrameKind,
    },
}

impl CachedFrameKey {
    fn from_frame(frame: &FrameRef<'_>) -> Self {
        match frame {
            FrameRef::Python(frame) => Self::Python {
                func: Rc::clone(&frame.func_name),
                file: Rc::clone(&frame.file_name),
            },
            FrameRef::Native(frame) => match frame.symbol() {
                Some(symbol) => Self::NativeSymbol {
                    name: Rc::clone(&symbol.name),
                    file: Rc::clone(symbol.file_or_module_rc()),
                    kind: frame.kind,
                },
                None => Self::NativeUnresolved {
                    identity: frame.unresolved_identity().cloned(),
                    kind: frame.kind,
                },
            },
        }
    }

    fn matches(&self, frame: &FrameRef<'_>) -> bool {
        match (self, frame) {
            (Self::Python { func, file }, FrameRef::Python(frame)) => {
                func == &frame.func_name && file == &frame.file_name
            }
            (Self::NativeSymbol { name, file, kind }, FrameRef::Native(frame)) => {
                frame.symbol().is_some_and(|symbol| {
                    name == &symbol.name && file.as_ref() == symbol.file_or_module()
                }) && kind == &frame.kind
            }
            (Self::NativeUnresolved { identity, kind }, FrameRef::Native(frame)) => {
                frame.symbol().is_none()
                    && identity.as_ref() == frame.unresolved_identity()
                    && kind == &frame.kind
            }
            _ => false,
        }
    }
}

/// Cached frame identity, source position, and writer table index.
struct CachedFrame {
    key: CachedFrameKey,
    position: ProfileFramePosition,
    index: u32,
}

impl CachedFrame {
    #[inline]
    fn matches(&self, frame: &FrameRef<'_>) -> BinaryResult<bool> {
        if !self.key.matches(frame) {
            return Ok(false);
        }
        Ok(self.position == FrameEncoding::Source.position(frame)?)
    }
}

/// Caller IDs are worth copying only after the same immutable slice appears twice.
#[derive(Default)]
struct CallerPrefix {
    // Keep the allocation address unique without retaining the caller frames.
    source: Weak<Vec<chronon_model::FrameInfo>>,
    start: usize,
    visible: usize,
    ids: Box<[u32]>,
}

impl CallerPrefix {
    fn matches(&self, tail: &Rc<Vec<chronon_model::FrameInfo>>, start: usize) -> bool {
        self.source.as_ptr() == Rc::as_ptr(tail) && self.start == start
    }

    fn append_indices(&mut self, frames: &[CachedFrame], output: &mut Vec<u32>) {
        let indices = frames[..self.visible].iter().map(|frame| frame.index);
        // Short caller lists cost less to gather than to allocate and keep.
        if self.visible <= 8 {
            output.extend(indices);
            return;
        }
        if self.ids.is_empty() {
            self.ids = indices.collect();
        }
        output.extend_from_slice(&self.ids);
    }
}

/// Previous visible stack and filters for one thread.
#[derive(Default)]
struct CachedStack {
    callers: CallerPrefix,
    filters: FrameFilters,
    frames: Vec<CachedFrame>,
}

/// LRU thread stack cache bounded by entry count and retained vector capacity.
struct StackCache {
    entries: LruCache<ThreadKey, CachedStack>,
    retained_frame_slots: usize,
    max_frame_slots: usize,
}

impl StackCache {
    fn new() -> Self {
        Self::with_limits(
            NonZeroUsize::new(STACK_CACHE_CAPACITY).unwrap_or(NonZeroUsize::MIN),
            STACK_CACHE_MAX_FRAME_SLOTS,
        )
    }

    fn with_limits(entry_capacity: NonZeroUsize, max_frame_slots: usize) -> Self {
        Self {
            entries: LruCache::new(entry_capacity),
            retained_frame_slots: 0,
            max_frame_slots,
        }
    }

    #[cfg(test)]
    fn remove(&mut self, owner: &ThreadKey) -> Option<CachedStack> {
        let stack = self.entries.pop(owner)?;
        self.release(&stack);
        Some(stack)
    }

    fn update(
        &mut self,
        owner: ThreadKey,
        update: impl FnOnce(&mut CachedStack) -> BinaryResult<()>,
    ) -> BinaryResult<()> {
        let Some(stack) = self.entries.get_mut(&owner) else {
            let mut stack = CachedStack::default();
            update(&mut stack)?;
            self.insert(owner, stack);
            return Ok(());
        };

        let previous_slots = stack.frames.capacity();
        let result = update(stack);
        let current_slots = stack.frames.capacity();
        let should_remove =
            result.is_err() || stack.frames.is_empty() || current_slots > self.max_frame_slots;

        // A failed or oversized update cannot remain as the basis for the next
        // suffix comparison.
        if should_remove {
            let removed = self.entries.pop(&owner);
            debug_assert!(removed.is_some());
            self.release_slots(previous_slots);
            return result;
        }

        self.release_slots(previous_slots);
        self.retained_frame_slots += current_slots;
        while self.retained_frame_slots > self.max_frame_slots {
            let Some((_, evicted)) = self.entries.pop_lru() else {
                self.retained_frame_slots = 0;
                break;
            };
            self.release(&evicted);
        }
        result
    }

    fn release(&mut self, stack: &CachedStack) {
        self.release_slots(stack.frames.capacity());
    }

    fn release_slots(&mut self, frame_slots: usize) {
        debug_assert!(self.retained_frame_slots >= frame_slots);
        self.retained_frame_slots -= frame_slots;
    }

    fn insert(&mut self, owner: ThreadKey, stack: CachedStack) {
        let frame_slots = stack.frames.capacity();
        if stack.frames.is_empty() || frame_slots > self.max_frame_slots {
            return;
        }

        while self.retained_frame_slots > self.max_frame_slots - frame_slots {
            let Some((_, evicted)) = self.entries.pop_lru() else {
                self.retained_frame_slots = 0;
                return;
            };
            self.release(&evicted);
        }

        self.retained_frame_slots += frame_slots;
        if let Some((_, evicted)) = self.entries.push(owner, stack) {
            self.release(&evicted);
        }
    }
}

#[inline]
/// Reuse the unchanged root suffix and re-intern the changed leaf prefix.
fn update_cached_stack(
    writer: &mut ProfileWriter<BufWriter<File>>,
    frame_indices: &mut Vec<u32>,
    filters: FrameFilters,
    preprocessor: &mut FramePreprocessor,
    cached_stack: &mut CachedStack,
    frame_list: &FrameList,
) -> BinaryResult<()> {
    frame_indices.clear();
    // A filter change changes stack identity, so no cached prefix is valid.
    let mut rebuilding = cached_stack.filters.python_runtime != filters.python_runtime
        || cached_stack.filters.importlib != filters.importlib;
    if rebuilding {
        cached_stack.frames.clear();
    }

    let callers = frame_list.shared_callers();
    let callers_len = callers.map_or(0, |(tail, start)| tail.len() - start);
    let reuse = !rebuilding
        && callers.is_some_and(|(tail, start)| cached_stack.callers.matches(tail, start));
    let skip = if reuse {
        cached_stack
            .callers
            .append_indices(&cached_stack.frames, frame_indices);
        callers_len
    } else {
        0
    };
    let mut visible_callers = callers_len;
    for (raw_index, frame) in frame_list
        .iter_all_flamegraph_order()
        .enumerate()
        .skip(skip)
    {
        if preprocessor.skip_frame(filters, &frame) {
            if raw_index < callers_len {
                visible_callers -= 1;
            }
            continue;
        }

        if !rebuilding {
            let frame_index = frame_indices.len();
            if let Some(cached) = cached_stack.frames.get(frame_index) {
                if cached.matches(&frame)? {
                    frame_indices.push(cached.index);
                    continue;
                }
            }
            cached_stack.frames.truncate(frame_index);
            // The frames before the first mismatch are still a valid root
            // prefix. Rebuild only the changed leaf portion.
            rebuilding = true;
        }

        let (position, index) = writer.intern_frame_ref(&frame, FrameEncoding::Source)?;
        cached_stack.frames.push(CachedFrame {
            key: CachedFrameKey::from_frame(&frame),
            position,
            index,
        });
        frame_indices.push(index);
    }

    cached_stack.frames.truncate(frame_indices.len());
    if !reuse {
        cached_stack.callers =
            callers.map_or_else(CallerPrefix::default, |(tail, start)| CallerPrefix {
                source: Rc::downgrade(tail),
                start,
                visible: visible_callers,
                ids: Box::default(),
            });
    }
    cached_stack.filters = filters;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stack_with_capacity(frame_slots: usize) -> CachedStack {
        let mut frames = Vec::with_capacity(frame_slots);
        frames.push(CachedFrame {
            key: CachedFrameKey::NativeUnresolved {
                identity: UnresolvedFrameIdentity::Address(1),
                kind: NativeFrameKind::Native,
            },
            position: ProfileFramePosition::line_only(-1),
            index: 0,
        });
        CachedStack {
            frames,
            ..CachedStack::default()
        }
    }

    #[test]
    fn stack_cache_enforces_limits_and_accounting() {
        let entry_capacity = NonZeroUsize::new(2).unwrap_or(NonZeroUsize::MIN);
        let mut cache = StackCache::with_limits(entry_capacity, 4);
        let first = ThreadKey::new(1, 1);
        let second = ThreadKey::new(1, 2);

        cache.insert(first, stack_with_capacity(3));
        cache.insert(second, stack_with_capacity(3));

        assert!(cache.remove(&first).is_none());
        assert!(cache.remove(&second).is_some());
        assert_eq!(cache.retained_frame_slots, 0);

        cache.insert(first, stack_with_capacity(5));
        assert!(cache.remove(&first).is_none());

        let mut entry_limited = StackCache::with_limits(NonZeroUsize::MIN, 8);
        entry_limited.insert(first, stack_with_capacity(3));
        entry_limited.insert(second, stack_with_capacity(3));
        assert!(entry_limited.remove(&first).is_none());
        assert!(entry_limited.remove(&second).is_some());
        assert_eq!(entry_limited.retained_frame_slots, 0);
    }

    #[test]
    fn stack_cache_removes_grown_updates_using_tracked_capacity() {
        let owner = ThreadKey::new(1, 1);
        let mut cache = StackCache::with_limits(NonZeroUsize::MIN, 16);
        cache.insert(owner, stack_with_capacity(2));

        let error = cache
            .update(owner, |stack| {
                stack.frames.reserve_exact(8);
                Err(BinaryError::IntegerOverflow("test update"))
            })
            .expect_err("grown update should fail");
        assert!(matches!(error, BinaryError::IntegerOverflow("test update")));
        assert_eq!(cache.retained_frame_slots, 0);
        assert!(cache.remove(&owner).is_none());

        cache.insert(owner, stack_with_capacity(2));
        cache
            .update(owner, |stack| {
                stack.frames.reserve_exact(32);
                Ok(())
            })
            .expect("oversized update should be discarded without failing");
        assert_eq!(cache.retained_frame_slots, 0);
        assert!(cache.remove(&owner).is_none());
    }
}
