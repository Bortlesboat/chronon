//! Frame cache - the most important optimization for high-frequency profiling.
//!
//! Reading a Python stack trace requires walking a linked list of frames in remote
//! memory. Each frame read costs ~1μs, and a typical stack is 10-50 frames deep.
//! At 1000 samples/sec across 10 threads, that's 100,000-500,000 memory reads/sec.
//! Most samples find threads in the same call stack as the previous sample - a
//! thread blocked on I/O, waiting for a lock, or in a tight loop will have an
//! identical stack trace for thousands of consecutive samples.
//!
//! We write a `last_profiled_frame` pointer into each thread's state in the target
//! process, recording where we saw this thread last time. `CPython` pairs it with
//! `last_profiled_frame_seq`, which advances whenever the bookmarked frame pops
//! and `CPython` moves the bookmark. Cache entries store both values so a later
//! frame that reuses the same address cannot be mistaken for the original frame.
//! On the next sample, if the current frame and anchor pair match, we have a full
//! cache hit. If the anchor is found deeper in the stack with the expected
//! sequence advance, we reuse only its cached callers. Otherwise, the stack has
//! changed and we read everything.
//!
//! Before accepting a hit, we re-read the marker pair and the top frame. The
//! marker rejects concurrent changes, while the top-frame read refreshes its
//! instruction pointer. Parent frames are stored in `Rc<Vec<FrameInfo>>`.
//!
//! # How `last_profiled_frame` Works
//!
//! This is a cooperative mechanism between the profiler and `CPython`:
//!
//! 1. **Profiler writes**: Each sample writes the current frame pointer into
//!    `CPython`'s thread state (`tstate->last_profiled_frame`).
//!
//! 2. **`CPython` updates on frame pop**: When the bookmarked frame is popped,
//!    `CPython` updates the pointer to its parent and increments the sequence.
//!    Transient frames above the bookmark do not change either value.
//!
//! 3. **Profiler reads back**: The next sample reads the bookmark pair to detect
//!    if the stack is unchanged or partially cached.
//!
//! ```text
//!     Sample N              (between samples)              Sample N+1
//!     ────────              ─────────────────              ──────────
//!
//!   ┌─────────────────┐    ┌─────────────────┐          ┌─────────────────┐
//!   │  ThreadState    │    │  ThreadState    │          │  ThreadState    │
//!   │                 │    │                 │          │                 │
//!   │  last_prof      │    │  last_prof      │          │  last_prof      │
//!   │  = NULL         │    │  = 0x1000       │          │  = 0x2000       │
//!   │       ▲         │    │       │         │          │       │         │
//!   │       │         │    │       │ if frame│          │       │         │
//!   │  profiler       │    │       │ popped, │          │  profiler       │
//!   │  writes 0x1000  │    │       ▼ update  │          │  reads back     │
//!   │                 │    │  = parent frame │          │                 │
//!   │  current_frame  │    │  current_frame  │          │  current_frame  │
//!   │  = 0x1000       │    │  = 0x2000       │          │  = 0x2000       │
//!   └─────────────────┘    └─────────────────┘          └─────────────────┘
//!                                                                │
//!                                                                ▼
//!                                                       current == last_prof?
//!                                                       0x2000 == 0x2000 → HIT!
//! ```
//!
//! Without `CPython`'s cooperation, returning from 0x1000→0x2000 between samples
//! would cause a cache miss (`last_prof=0x1000`, current=0x2000). But `CPython`
//! updates `last_prof` when the profiled frame pops, keeping the cache valid.
//!
//! # Case 1: Full Cache Hit (stack unchanged)
//!
//! Stack unchanged since last sample - return cached frames (re-read top for line number).
//!
//! ```text
//!     Cached (from Sample N)                   Current (Sample N+1)
//!
//!     ┌──────────────────┐                     ┌──────────────────┐
//!     │ main()  @ 0x5000 │                     │ main()  @ 0x5000 │
//!     ├──────────────────┤                     ├──────────────────┤
//!     │ foo()   @ 0x4000 │                     │ foo()   @ 0x4000 │
//!     ├──────────────────┤                     ├──────────────────┤
//!     │ bar()   @ 0x3000 │                     │ bar()   @ 0x3000 │
//!     ├──────────────────┤                     ├──────────────────┤
//!     │ baz()   @ 0x2000 │                     │ baz()   @ 0x2000 │
//!     ├──────────────────┤                     ├──────────────────┤
//!     │ qux()   @ 0x1000 │ ◄── last_profiled   │ qux()   @ 0x1000 │ ◄── current_frame
//!     └──────────────────┘                     └──────────────────┘
//!
//!     current_frame == last_profiled_frame == 0x1000  →  FULL HIT
//!     Return cached [qux, baz, bar, foo, main], re-read qux() for line number
//! ```
//!
//! # Case 2: Returned Frames Tracked by `CPython`
//!
//! Functions returned between samples, but `CPython` updated `last_profiled_frame`.
//!
//! ```text
//!     Sample N                    (between samples)           Sample N+1
//!
//!     ┌──────────────────┐        ┌──────────────────┐        ┌──────────────────┐
//!     │ main()  @ 0x5000 │        │ main()  @ 0x5000 │        │ main()  @ 0x5000 │
//!     ├──────────────────┤        ├──────────────────┤        ├──────────────────┤
//!     │ foo()   @ 0x4000 │        │ foo()   @ 0x4000 │        │ foo()   @ 0x4000 │
//!     ├──────────────────┤        ├──────────────────┤        ├──────────────────┤
//!     │ bar()   @ 0x3000 │        │ bar()   @ 0x3000 │        │ bar()   @ 0x3000 │ ◄── current_frame
//!     ├──────────────────┤        └──────────────────┘        └──────────────────┘
//!     │ baz()   @ 0x2000 │              ▲
//!     ├──────────────────┤              │ baz, qux returned
//!     │ qux()   @ 0x1000 │ ◄── profiler │ CPython updates:
//!     └──────────────────┘     wrote    │ last_prof = 0x2000 (baz's parent = bar)
//!                              0x1000   │ then 0x3000 (when baz pops)
//!
//!     last_profiled_frame = 0x3000 (CPython tracked the returns)
//!     current_frame = 0x3000  →  re-read bar(), reuse its cached callers
//! ```
//!
//! # Case 3: Partial Cache Hit
//!
//! New frames pushed onto the stack - read only the new ones, reuse cached tail.
//!
//! ```text
//!     Cached (from Sample N)                   Current (Sample N+1)
//!
//!     ┌──────────────────┐                     ┌──────────────────┐
//!     │ main()  @ 0x5000 │                     │ main()  @ 0x5000 │ ─┐
//!     ├──────────────────┤                     ├──────────────────┤  │ reuse from
//!     │ foo()   @ 0x4000 │                     │ foo()   @ 0x4000 │  │ cache
//!     ├──────────────────┤                     ├──────────────────┤ ─┘
//!     │ bar()   @ 0x3000 │ ◄── last_profiled   │ bar()   @ 0x3000 │ ◄── found in cache!
//!     └──────────────────┘                     ├──────────────────┤
//!                                              │ new1() @ 0x2000  │ ─┐ read from
//!                                              ├──────────────────┤  │ memory
//!                                              │ new2() @ 0x1000  │ ─┘
//!                                              └──────────────────┘
//!                                                       ▲
//!                                                current_frame
//!
//!     last_profiled_frame (0x3000) found in cache  →  PARTIAL HIT
//!     Read [new2, new1] from memory, append cached [foo, main]
//!     Skip bar() - it was executing, line number may have changed
//! ```
//!
//! # Case 4: Cache Miss
//!
//! Stack completely changed - must read everything from memory.
//!
//! ```text
//!     Cached (from Sample N)                   Current (Sample N+1)
//!
//!     ┌──────────────────┐                     ┌──────────────────┐
//!     │ main()  @ 0x5000 │                     │ main()  @ 0x5000 │
//!     ├──────────────────┤                     ├──────────────────┤
//!     │ foo()   @ 0x4000 │                     │ other() @ 0x8000 │ ◄── different path!
//!     ├──────────────────┤                     ├──────────────────┤
//!     │ bar()   @ 0x3000 │ ◄── last_profiled   │ stuff() @ 0x7000 │ ◄── current_frame
//!     └──────────────────┘                     └──────────────────┘
//!
//!     last_profiled_frame (0x3000) NOT in current stack  →  MISS
//!     foo() and bar() returned, took different code path
//! ```
//!
//! # Why We Skip the Matched Frame
//!
//! The executing frame's line number changes even when the call stack doesn't.
//! We only trust caller frames (above the match point) which are frozen.
//!
//! ```text
//!     Sample N                                     Sample N+1
//!
//!     ┌────────────────────────────┐               ┌────────────────────────────┐
//!     │ bar():                     │               │ bar():                     │
//!     │   line 10: x = 1           │               │   line 10: x = 1           │
//!     │   line 11: y = 2           │               │   line 11: y = 2           │
//!     │ → line 12: foo(x, y)       │  (frozen)     │   line 12: foo(x, y)       │ (frozen)
//!     │   line 13: return          │               │   line 13: return          │
//!     └────────────────────────────┘               └────────────────────────────┘
//!                  │                                            │
//!                  ▼                                            ▼
//!     ┌────────────────────────────┐               ┌────────────────────────────┐
//!     │ foo() @ 0x1000:            │               │ foo() @ 0x1000:            │
//!     │ → line 5: a = arg1         │  executing    │   line 5: a = arg1         │
//!     │   line 6: b = arg2         │               │   line 6: b = arg2         │
//!     │   line 7: process(a, b)    │               │ → line 7: process(a, b)    │ IP moved!
//!     │   line 8: return result    │               │   line 8: return result    │
//!     └────────────────────────────┘               └────────────────────────────┘
//!
//!     If we returned cached foo(), line would be 5, not 7!
//!     Solution: skip the matched frame, re-read it from memory.
//!     Trust bar() (frozen), re-read foo() (was executing).
//! ```
//!
//! # `extend_above`
//!
//! When frame walking stops at a cached frame, `extend_above` appends the
//! cached frames above the match point to the caller's vectors. It skips the
//! matched frame itself (for the reasons above) and respects capacity limits.
//!
//! # Cache Invalidation
//!
//! Stale entries for dead threads are removed every 1024 samples to avoid memory
//! leaks and incorrect hits on recycled thread IDs. At 1000 samples/sec, this runs
//! roughly once per second.
//! The cache's begin/observe/finish protocol also supplies the Python thread set
//! used to exclude those threads from native-only sampling. Outside those two
//! cases, thread observation stays disabled.

use std::collections::HashMap;
use std::rc::Rc;

use crate::python::stack::frames::CompleteChain;
use crate::types::{FrameCacheAnchor, FrameInfo, NativeThreadId};
use chronon_python_engine::{FrameAddr, ThreadStateAddr};
use rustc_hash::FxHashSet;

const DEFAULT_MAX_THREADS: usize = 32;
const DEFAULT_MAX_FRAMES: usize = 1024;
const INVALIDATION_INTERVAL: u32 = 1024;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameCacheConfig {
    pub max_threads: usize,
    pub max_frames: usize,
}

impl Default for FrameCacheConfig {
    fn default() -> Self {
        Self {
            max_threads: DEFAULT_MAX_THREADS,
            max_frames: DEFAULT_MAX_FRAMES,
        }
    }
}

#[derive(Default)]
pub struct FrameCacheStats {
    pub hits: u64,
    pub partial_hits: u64,
    pub misses: u64,
    pub frames_from_cache: u64,
    pub stale_invalidations: u64,
}

struct Entry {
    thread_id: NativeThreadId,
    thread_state_addr: ThreadStateAddr,
    anchor_sequence: usize,
    addrs: Vec<FrameAddr>,
    frames: Rc<Vec<FrameInfo>>,
}

fn partial_match_index(entry: &Entry, anchor: FrameCacheAnchor) -> Option<usize> {
    let match_idx = entry.addrs.iter().position(|&addr| addr == anchor.frame)?;
    let real_pops = entry.addrs[..match_idx]
        .iter()
        .filter(|addr| !addr.is_null())
        .count();
    (entry.anchor_sequence.wrapping_add(real_pops) == anchor.sequence).then_some(match_idx)
}

#[derive(PartialEq)]
enum SampleTracking {
    Skip,
    Track,
    Invalidate,
}

/// Frame cache - stores frame stacks per thread for fast lookup.
///
/// Provides full and partial cache lookups and stores completed frame stacks.
pub(crate) struct FrameCache {
    slot_index: HashMap<NativeThreadId, usize>,
    entries: Vec<Option<Entry>>,
    config: FrameCacheConfig,
    stats: FrameCacheStats,
    enabled: bool,
    invalidation_counter: u32,
    sample_tracking: SampleTracking,
    seen_thread_ids: FxHashSet<NativeThreadId>,
}

impl FrameCache {
    #[must_use]
    pub(crate) fn enabled(config: FrameCacheConfig) -> Self {
        Self::from_config(config, true)
    }

    fn from_config(config: FrameCacheConfig, enabled: bool) -> Self {
        let max_threads = if enabled { config.max_threads } else { 0 };
        let entries = (0..max_threads).map(|_| None).collect();
        Self {
            slot_index: HashMap::with_capacity(max_threads),
            entries,
            config,
            stats: FrameCacheStats::default(),
            enabled,
            invalidation_counter: 0,
            sample_tracking: SampleTracking::Skip,
            seen_thread_ids: FxHashSet::default(),
        }
    }

    pub(crate) fn disabled() -> Self {
        Self::from_config(FrameCacheConfig::default(), false)
    }

    pub(super) fn is_enabled(&self) -> bool {
        self.enabled
    }

    #[must_use]
    pub(crate) fn stats(&self) -> &FrameCacheStats {
        &self.stats
    }

    fn invalidation_due(&mut self) -> bool {
        if !self.enabled {
            return false;
        }
        self.invalidation_counter += 1;
        if self.invalidation_counter >= INVALIDATION_INTERVAL {
            self.invalidation_counter = 0;
            true
        } else {
            false
        }
    }

    /// Start the per-sample thread-observation protocol.
    ///
    /// Thread IDs are collected only when stale-entry invalidation is due or
    /// native-only sampling needs to distinguish Python-owned threads.
    pub(crate) fn begin_sample(&mut self, track_native_threads: bool) {
        self.sample_tracking = if self.invalidation_due() {
            SampleTracking::Invalidate
        } else if track_native_threads {
            SampleTracking::Track
        } else {
            SampleTracking::Skip
        };

        if self.sample_tracking != SampleTracking::Skip {
            self.seen_thread_ids.clear();
        }
    }

    pub(crate) fn observe_thread(&mut self, thread_id: NativeThreadId) {
        if self.sample_tracking != SampleTracking::Skip {
            self.seen_thread_ids.insert(thread_id);
        }
    }

    pub(crate) fn observed_thread(&self, thread_id: NativeThreadId) -> bool {
        self.sample_tracking != SampleTracking::Skip && self.seen_thread_ids.contains(&thread_id)
    }

    pub(crate) fn observed_thread_count(&self) -> usize {
        if self.sample_tracking == SampleTracking::Skip {
            0
        } else {
            self.seen_thread_ids.len()
        }
    }

    /// Finish a sample, pruning stale cache entries only on throttled passes.
    pub(crate) fn finish_sample(&mut self) {
        let invalidate = self.sample_tracking == SampleTracking::Invalidate;
        self.sample_tracking = SampleTracking::Skip;
        if invalidate {
            let seen_thread_ids = std::mem::take(&mut self.seen_thread_ids);
            self.invalidate_observed_threads(&seen_thread_ids);
            self.seen_thread_ids = seen_thread_ids;
        }
    }

    pub(crate) fn cancel_sample(&mut self) {
        if self.sample_tracking == SampleTracking::Invalidate {
            self.invalidation_counter = INVALIDATION_INTERVAL - 1;
        }
        self.sample_tracking = SampleTracking::Skip;
        self.seen_thread_ids.clear();
    }

    fn find(&self, thread_id: NativeThreadId) -> Option<&Entry> {
        let slot_idx = *self.slot_index.get(&thread_id)?;
        self.entries.get(slot_idx)?.as_ref()
    }

    #[must_use]
    pub(crate) fn predicted_top_frame(
        &self,
        thread_state_addr: ThreadStateAddr,
    ) -> Option<FrameAddr> {
        if thread_state_addr.is_null() {
            return None;
        }

        self.entries
            .iter()
            .filter_map(Option::as_ref)
            .find(|entry| entry.thread_state_addr == thread_state_addr)
            .and_then(|entry| entry.addrs.iter().copied().find(|addr| !addr.is_null()))
    }

    fn find_or_alloc_slot(&mut self, thread_id: NativeThreadId) -> Option<usize> {
        if let Some(&idx) = self.slot_index.get(&thread_id) {
            return Some(idx);
        }

        self.entries.iter().position(std::option::Option::is_none)
    }

    pub(crate) fn full_candidate(
        &self,
        thread_id: NativeThreadId,
        thread_state_addr: ThreadStateAddr,
        frame_addr: FrameAddr,
        anchor: FrameCacheAnchor,
    ) -> Option<Rc<Vec<FrameInfo>>> {
        if anchor.frame.is_null() {
            return None;
        }

        let entry = self.find(thread_id)?;
        (entry.thread_state_addr == thread_state_addr
            && frame_addr == anchor.frame
            && entry.addrs.first() == Some(&frame_addr)
            && entry.anchor_sequence == anchor.sequence)
            .then(|| Rc::clone(&entry.frames))
    }

    pub(crate) fn record_full_hit(&mut self, frame_count: usize) {
        self.stats.hits += 1;
        self.stats.frames_from_cache += frame_count.saturating_sub(1) as u64;
    }

    pub(crate) fn has_partial_candidate(
        &self,
        thread_id: NativeThreadId,
        thread_state_addr: ThreadStateAddr,
        anchor: FrameCacheAnchor,
    ) -> bool {
        if anchor.frame.is_null() {
            return false;
        }

        self.find(thread_id).is_some_and(|entry| {
            entry.thread_state_addr == thread_state_addr
                && partial_match_index(entry, anchor).is_some()
        })
    }

    pub(crate) fn extend_above(
        &mut self,
        thread_id: NativeThreadId,
        thread_state_addr: ThreadStateAddr,
        anchor: FrameCacheAnchor,
        frame_info: &mut Vec<FrameInfo>,
        frame_addrs: &mut Vec<FrameAddr>,
        max_addrs: usize,
    ) -> Option<usize> {
        if anchor.frame.is_null() {
            return None;
        }

        let entry = self.find(thread_id)?;
        if entry.thread_state_addr != thread_state_addr {
            return None;
        }

        let match_idx = partial_match_index(entry, anchor)?;

        // Skip the matched frame - only trust frames ABOVE it (callers)
        let start_idx = match_idx + 1;

        if start_idx >= entry.frames.len() {
            // No frames above the matched one
            return Some(0);
        }

        let remaining_capacity = max_addrs.saturating_sub(frame_addrs.len());

        let frames_extended = if remaining_capacity > 0 {
            let frames_to_add = &entry.frames[start_idx..];
            let frames_to_take = frames_to_add.len().min(remaining_capacity);
            frame_info.extend(frames_to_add[..frames_to_take].iter().cloned());
            frames_to_take
        } else {
            0
        };

        for &addr in entry.addrs[start_idx..].iter().take(frames_extended) {
            frame_addrs.push(addr);
        }

        self.stats.partial_hits += 1;
        self.stats.frames_from_cache += frames_extended as u64;
        Some(frames_extended)
    }

    pub(crate) fn record_miss(&mut self) {
        self.stats.misses += 1;
    }

    pub(crate) fn store_chain_with_anchor(
        &mut self,
        thread_id: NativeThreadId,
        thread_state_addr: ThreadStateAddr,
        anchor_sequence: usize,
        chain: CompleteChain,
    ) -> Rc<Vec<FrameInfo>> {
        let (frames, addrs) = chain.into_parts();
        self.store_parts(thread_id, thread_state_addr, anchor_sequence, frames, addrs)
    }

    fn store_parts(
        &mut self,
        thread_id: NativeThreadId,
        thread_state_addr: ThreadStateAddr,
        anchor_sequence: usize,
        frames: Vec<FrameInfo>,
        addrs: Vec<FrameAddr>,
    ) -> Rc<Vec<FrameInfo>> {
        let Some(slot_idx) = self.find_or_alloc_slot(thread_id) else {
            return Rc::new(frames);
        };

        if let Some(old_entry) = &self.entries[slot_idx] {
            if old_entry.thread_id != thread_id {
                self.slot_index.remove(&old_entry.thread_id);
            }
        }

        // Clamp addresses for lookup efficiency, but keep all frames for correctness.
        // The cache should return the same results as non-cached sampling.
        let max = self.config.max_frames;
        let clamped_addrs: Vec<FrameAddr> = addrs.into_iter().take(max).collect();
        let rc = Rc::new(frames);

        self.entries[slot_idx] = Some(Entry {
            thread_id,
            thread_state_addr,
            anchor_sequence,
            addrs: clamped_addrs,
            frames: rc.clone(),
        });

        self.slot_index.insert(thread_id, slot_idx);

        rc
    }

    fn invalidate_observed_threads(&mut self, seen_thread_ids: &FxHashSet<NativeThreadId>) {
        let to_remove: Vec<NativeThreadId> = self
            .entries
            .iter()
            .filter_map(|e| e.as_ref())
            .filter(|e| !seen_thread_ids.contains(&e.thread_id))
            .map(|e| e.thread_id)
            .collect();

        for thread_id in to_remove {
            if let Some(&slot_idx) = self.slot_index.get(&thread_id) {
                self.entries[slot_idx] = None;
                self.slot_index.remove(&thread_id);
                self.stats.stale_invalidations += 1;
            }
        }
    }
}

impl Default for FrameCache {
    fn default() -> Self {
        Self::enabled(FrameCacheConfig::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::LocationInfo;

    fn make_frame(name: &str) -> FrameInfo {
        FrameInfo {
            file_name: "test.py".into(),
            location: LocationInfo::default(),
            func_name: name.into(),
            opcode: None,
            is_entry: false,
            basename_start: 0,
        }
    }

    fn addr(val: usize) -> FrameAddr {
        FrameAddr::new(val)
    }

    fn tid(val: u64) -> NativeThreadId {
        let Ok(tid) = NativeThreadId::try_from(val) else {
            panic!("test native thread id must be nonzero");
        };
        tid
    }

    fn anchor(frame: FrameAddr, sequence: usize) -> FrameCacheAnchor {
        FrameCacheAnchor { frame, sequence }
    }

    fn complete_chain(frames: Vec<FrameInfo>, addrs: Vec<FrameAddr>) -> CompleteChain {
        CompleteChain::from_parts_for_test(frames, addrs)
    }

    fn store(
        cache: &mut FrameCache,
        thread_id: NativeThreadId,
        thread_state_addr: ThreadStateAddr,
        frames: Vec<FrameInfo>,
        addrs: Vec<FrameAddr>,
    ) -> Rc<Vec<FrameInfo>> {
        cache.store_chain_with_anchor(
            thread_id,
            thread_state_addr,
            0,
            complete_chain(frames, addrs),
        )
    }

    fn invalidate_after_observing(cache: &mut FrameCache, thread_ids: &[u64]) {
        for _ in 1..INVALIDATION_INTERVAL {
            cache.begin_sample(false);
            cache.finish_sample();
        }
        cache.begin_sample(false);
        for &thread_id in thread_ids {
            cache.observe_thread(tid(thread_id));
        }
        cache.finish_sample();
    }

    #[test]
    fn test_store_and_lookup_miss() {
        let mut cache = FrameCache::default();

        let frames = vec![make_frame("foo"), make_frame("bar")];
        let addrs = vec![addr(0x1000), addr(0x2000)];
        store(&mut cache, tid(1), ThreadStateAddr::NULL, frames, addrs);

        let result = cache.full_candidate(
            tid(1),
            ThreadStateAddr::NULL,
            addr(0x1000),
            anchor(FrameAddr::NULL, 0),
        );
        assert!(result.is_none());
    }

    #[test]
    fn test_store_and_full_hit() {
        let mut cache = FrameCache::default();

        let frames = vec![make_frame("foo"), make_frame("bar")];
        let addrs = vec![addr(0x1000), addr(0x2000)];
        store(&mut cache, tid(1), ThreadStateAddr::NULL, frames, addrs);

        let list = cache
            .full_candidate(
                tid(1),
                ThreadStateAddr::NULL,
                addr(0x1000),
                anchor(addr(0x1000), 0),
            )
            .expect("expected full hit");
        assert_eq!(list.len(), 2);
    }

    #[test]
    fn full_hit_rejects_recycled_frame_address_with_new_sequence() {
        let mut cache = FrameCache::default();
        let tstate = ThreadStateAddr::new(0xCAFE);
        cache.store_chain_with_anchor(
            tid(1),
            tstate,
            17,
            complete_chain(
                vec![make_frame("leaf"), make_frame("caller")],
                vec![addr(0x1000), addr(0x2000)],
            ),
        );

        assert!(cache
            .full_candidate(
                tid(1),
                tstate,
                addr(0x1000),
                FrameCacheAnchor {
                    frame: addr(0x1000),
                    sequence: 18,
                },
            )
            .is_none());
        assert!(cache
            .full_candidate(
                tid(1),
                tstate,
                addr(0x1000),
                FrameCacheAnchor {
                    frame: addr(0x1000),
                    sequence: 17,
                },
            )
            .is_some());
    }

    #[test]
    fn full_hit_requires_matching_thread_state() {
        let mut cache = FrameCache::default();
        cache.store_chain_with_anchor(
            tid(1),
            ThreadStateAddr::new(0xCAFE),
            17,
            complete_chain(vec![make_frame("leaf")], vec![addr(0x1000)]),
        );

        assert!(cache
            .full_candidate(
                tid(1),
                ThreadStateAddr::new(0xBEEF),
                addr(0x1000),
                FrameCacheAnchor {
                    frame: addr(0x1000),
                    sequence: 17,
                },
            )
            .is_none());
    }

    #[test]
    fn test_partial_hit() {
        let mut cache = FrameCache::default();

        let frames = vec![make_frame("foo"), make_frame("bar"), make_frame("baz")];
        let addrs = vec![addr(0x1000), addr(0x2000), addr(0x3000)];
        store(&mut cache, tid(1), ThreadStateAddr::NULL, frames, addrs);

        let mut frame_info = Vec::new();
        let mut frame_addrs = Vec::new();
        let result = cache.extend_above(
            tid(1),
            ThreadStateAddr::NULL,
            anchor(addr(0x2000), 1),
            &mut frame_info,
            &mut frame_addrs,
            10,
        );

        assert_eq!(result, Some(1));
        assert_eq!(frame_info, vec![make_frame("baz")]);
        assert_eq!(frame_addrs, vec![addr(0x3000)]);
    }

    #[test]
    fn partial_hit_requires_sequence_advanced_by_real_pops() {
        let mut cache = FrameCache::default();
        let tstate = ThreadStateAddr::new(0xCAFE);
        cache.store_chain_with_anchor(
            tid(1),
            tstate,
            40,
            complete_chain(
                vec![
                    make_frame("leaf"),
                    make_frame("<GC>"),
                    make_frame("anchor"),
                    make_frame("caller"),
                ],
                vec![addr(0x1000), FrameAddr::NULL, addr(0x2000), addr(0x3000)],
            ),
        );

        let mut frame_info = Vec::new();
        let mut frame_addrs = Vec::new();
        assert_eq!(
            cache.extend_above(
                tid(1),
                tstate,
                FrameCacheAnchor {
                    frame: addr(0x2000),
                    sequence: 41,
                },
                &mut frame_info,
                &mut frame_addrs,
                10,
            ),
            Some(1)
        );
        assert_eq!(frame_info, vec![make_frame("caller")]);

        frame_info.clear();
        frame_addrs.clear();
        assert!(cache
            .extend_above(
                tid(1),
                tstate,
                FrameCacheAnchor {
                    frame: addr(0x2000),
                    sequence: 42,
                },
                &mut frame_info,
                &mut frame_addrs,
                10,
            )
            .is_none());
    }

    #[test]
    fn partial_hit_sequence_wraps_like_uintptr() {
        let mut cache = FrameCache::default();
        let tstate = ThreadStateAddr::new(0xCAFE);
        cache.store_chain_with_anchor(
            tid(1),
            tstate,
            usize::MAX,
            complete_chain(
                vec![
                    make_frame("leaf"),
                    make_frame("anchor"),
                    make_frame("caller"),
                ],
                vec![addr(0x1000), addr(0x2000), addr(0x3000)],
            ),
        );

        let mut frame_info = Vec::new();
        let mut frame_addrs = Vec::new();
        assert_eq!(
            cache.extend_above(
                tid(1),
                tstate,
                FrameCacheAnchor {
                    frame: addr(0x2000),
                    sequence: 0,
                },
                &mut frame_info,
                &mut frame_addrs,
                10,
            ),
            Some(1)
        );
        assert_eq!(frame_info, vec![make_frame("caller")]);
        assert_eq!(frame_addrs, vec![addr(0x3000)]);
    }

    #[test]
    fn test_invalidate_stale() {
        let mut cache = FrameCache::default();

        store(
            &mut cache,
            tid(1),
            ThreadStateAddr::NULL,
            vec![make_frame("a")],
            vec![addr(0x1000)],
        );
        store(
            &mut cache,
            tid(2),
            ThreadStateAddr::NULL,
            vec![make_frame("b")],
            vec![addr(0x2000)],
        );
        store(
            &mut cache,
            tid(3),
            ThreadStateAddr::NULL,
            vec![make_frame("c")],
            vec![addr(0x3000)],
        );

        assert_eq!(cache.entries.iter().flatten().count(), 3);

        invalidate_after_observing(&mut cache, &[1, 3]);

        assert_eq!(cache.entries.iter().flatten().count(), 2);
        assert!(cache.find(tid(1)).is_some());
        assert!(cache.find(tid(2)).is_none());
        assert!(cache.find(tid(3)).is_some());
        assert_eq!(cache.stats().stale_invalidations, 1);
    }

    #[test]
    fn test_sample_protocol_throttles_invalidation() {
        let mut cache = FrameCache::default();
        store(
            &mut cache,
            tid(1),
            ThreadStateAddr::NULL,
            vec![make_frame("a")],
            vec![addr(0x1000)],
        );

        cache.begin_sample(false);
        cache.observe_thread(tid(1));
        assert_eq!(cache.observed_thread_count(), 0);
        cache.finish_sample();

        for _ in 2..INVALIDATION_INTERVAL {
            cache.begin_sample(false);
            cache.finish_sample();
        }
        assert_eq!(cache.entries.iter().flatten().count(), 1);

        cache.begin_sample(false);
        cache.finish_sample();
        assert!(cache.entries.iter().flatten().next().is_none());
    }

    #[test]
    fn test_sample_protocol_tracks_native_threads_without_frame_caching() {
        let mut cache = FrameCache::disabled();

        cache.begin_sample(true);
        cache.observe_thread(tid(7));
        cache.observe_thread(tid(11));

        assert_eq!(cache.observed_thread_count(), 2);
        assert!(cache.observed_thread(tid(7)));
        assert!(cache.observed_thread(tid(11)));

        cache.finish_sample();
        assert_eq!(cache.observed_thread_count(), 0);
        assert!(!cache.observed_thread(tid(7)));
    }

    #[test]
    fn cancelled_invalidation_keeps_entries_and_retries_next_sample() {
        let mut cache = FrameCache::default();
        for thread_id in [1, 2] {
            store(
                &mut cache,
                tid(thread_id),
                ThreadStateAddr::NULL,
                vec![make_frame("frame")],
                vec![addr(0x1000)],
            );
        }
        for _ in 1..INVALIDATION_INTERVAL {
            cache.begin_sample(false);
            cache.finish_sample();
        }

        cache.begin_sample(false);
        cache.observe_thread(tid(1));
        cache.cancel_sample();
        assert_eq!(cache.entries.iter().flatten().count(), 2);

        cache.begin_sample(false);
        cache.observe_thread(tid(1));
        cache.observe_thread(tid(2));
        cache.finish_sample();
        assert_eq!(cache.entries.iter().flatten().count(), 2);
    }

    #[test]
    fn test_store_clamps_addrs_but_keeps_all_frames() {
        // Addresses are clamped for lookup efficiency, but frames are kept
        // intact for correctness (cache should return same results as non-cached).
        let config = FrameCacheConfig {
            max_threads: 4,
            max_frames: 3,
        };
        let mut cache = FrameCache::enabled(config);

        let frames = vec![
            make_frame("a"),
            make_frame("b"),
            make_frame("c"),
            make_frame("d"),
            make_frame("e"),
        ];
        let addrs = vec![
            addr(0x1000),
            addr(0x2000),
            addr(0x3000),
            addr(0x4000),
            addr(0x5000),
        ];
        let rc = store(
            &mut cache,
            tid(1),
            ThreadStateAddr::NULL,
            frames.clone(),
            addrs,
        );

        // All frames are kept
        assert_eq!(rc.len(), 5);
        assert_eq!(&*rc, &frames[..]);

        let entry = cache.find(tid(1)).expect("should find entry");
        // Addrs are clamped to max_frames
        assert_eq!(entry.addrs.len(), 3);
        assert_eq!(entry.addrs[0], addr(0x1000));
        assert_eq!(entry.addrs[2], addr(0x3000));
        // Frames are NOT clamped
        assert_eq!(entry.frames.len(), 5);
    }

    #[test]
    fn predicted_top_frame_skips_null_synthetic_addrs() {
        let mut cache = FrameCache::default();

        store(
            &mut cache,
            tid(1),
            ThreadStateAddr::new(0xCAFE),
            vec![make_frame("<GC>"), make_frame("real")],
            vec![FrameAddr::NULL, addr(0x2000)],
        );

        assert_eq!(
            cache.predicted_top_frame(ThreadStateAddr::new(0xCAFE)),
            Some(addr(0x2000))
        );
    }

    #[test]
    fn test_extend_above_respects_max_addrs() {
        let mut cache = FrameCache::default();

        // Cache has frames [a, b, c, d, e] at addrs [0x1000, 0x2000, 0x3000, 0x4000, 0x5000]
        let frames = vec![
            make_frame("a"),
            make_frame("b"),
            make_frame("c"),
            make_frame("d"),
            make_frame("e"),
        ];
        let addrs = vec![
            addr(0x1000),
            addr(0x2000),
            addr(0x3000),
            addr(0x4000),
            addr(0x5000),
        ];
        store(&mut cache, tid(1), ThreadStateAddr::NULL, frames, addrs);

        let mut frame_info = vec![make_frame("existing")];
        let mut frame_addrs = vec![addr(0x9999)];
        let max_addrs = 3;

        // Match at 0x2000 (frame "b" at index 1)
        // We skip "b" and extend with frames above it: "c", "d" (limited by capacity)
        let extended = cache.extend_above(
            tid(1),
            ThreadStateAddr::NULL,
            anchor(addr(0x2000), 1),
            &mut frame_info,
            &mut frame_addrs,
            max_addrs,
        );

        assert_eq!(extended, Some(2), "Should extend by 2 frames (c, d)");
        assert_eq!(frame_info.len(), 3, "frame_info should have 3 total");
        assert_eq!(frame_addrs.len(), 3, "frame_addrs should have 3 total");
        assert_eq!(frame_info.len(), frame_addrs.len());

        let expected_frames = vec![make_frame("existing"), make_frame("c"), make_frame("d")];
        assert_eq!(frame_info, expected_frames);

        assert_eq!(frame_addrs[0], addr(0x9999));
        assert_eq!(frame_addrs[1], addr(0x3000)); // Skip 0x2000, start at 0x3000
        assert_eq!(frame_addrs[2], addr(0x4000));
    }

    #[test]
    fn test_extend_above_at_capacity() {
        let mut cache = FrameCache::default();

        let frames = vec![make_frame("a"), make_frame("b")];
        let addrs = vec![addr(0x1000), addr(0x2000)];
        store(&mut cache, tid(1), ThreadStateAddr::NULL, frames, addrs);

        let mut frame_info = vec![make_frame("x"), make_frame("y"), make_frame("z")];
        let mut frame_addrs = vec![addr(0x100), addr(0x200), addr(0x300)];
        let max_addrs = 3;

        let extended = cache.extend_above(
            tid(1),
            ThreadStateAddr::NULL,
            anchor(addr(0x1000), 0),
            &mut frame_info,
            &mut frame_addrs,
            max_addrs,
        );

        assert_eq!(extended, Some(0), "Should extend by 0 when at capacity");
        assert_eq!(frame_info.len(), 3, "frame_info unchanged");
        assert_eq!(frame_addrs.len(), 3, "frame_addrs unchanged");
    }

    #[test]
    fn test_stats_tracking_accuracy() {
        let mut cache = FrameCache::default();

        let frames = vec![make_frame("a"), make_frame("b"), make_frame("c")];
        let addrs = vec![addr(0x1000), addr(0x2000), addr(0x3000)];
        store(&mut cache, tid(1), ThreadStateAddr::NULL, frames, addrs);

        assert!(cache
            .full_candidate(
                tid(1),
                ThreadStateAddr::NULL,
                addr(0x1000),
                anchor(FrameAddr::NULL, 0),
            )
            .is_none());
        cache.record_miss();
        assert_eq!(cache.stats().misses, 1);
        assert_eq!(cache.stats().hits, 0);

        let frames = cache
            .full_candidate(
                tid(1),
                ThreadStateAddr::NULL,
                addr(0x1000),
                anchor(addr(0x1000), 0),
            )
            .expect("expected full hit");
        cache.record_full_hit(frames.len());
        assert_eq!(cache.stats().hits, 1);
        // frames_from_cache = 2 (3 frames - 1 for re-read top frame)
        assert_eq!(cache.stats().frames_from_cache, 2);

        let mut frame_info = Vec::new();
        let mut frame_addrs = Vec::new();
        cache.extend_above(
            tid(1),
            ThreadStateAddr::NULL,
            anchor(addr(0x2000), 1),
            &mut frame_info,
            &mut frame_addrs,
            10,
        );
        assert_eq!(cache.stats().partial_hits, 1);
        // 1 more frame from cache (index 2)
        assert_eq!(cache.stats().frames_from_cache, 3);

        assert!(cache
            .full_candidate(
                tid(999),
                ThreadStateAddr::NULL,
                addr(0x1000),
                anchor(addr(0x1000), 0),
            )
            .is_none());
        cache.record_miss();
        assert_eq!(cache.stats().misses, 2);
    }

    #[test]
    fn test_lookup_wrong_thread() {
        let mut cache = FrameCache::default();

        store(
            &mut cache,
            tid(1),
            ThreadStateAddr::NULL,
            vec![make_frame("a")],
            vec![addr(0x1000)],
        );

        // Lookup for thread 2 (doesn't exist) should miss
        let result = cache.full_candidate(
            tid(2),
            ThreadStateAddr::NULL,
            addr(0x1000),
            anchor(addr(0x1000), 0),
        );
        assert!(result.is_none());
    }

    #[test]
    fn test_lookup_frame_addr_mismatch() {
        let mut cache = FrameCache::default();

        let frames = vec![make_frame("a"), make_frame("b"), make_frame("c")];
        let addrs = vec![addr(0x1000), addr(0x2000), addr(0x3000)];
        store(&mut cache, tid(1), ThreadStateAddr::NULL, frames, addrs);

        assert!(cache
            .full_candidate(
                tid(1),
                ThreadStateAddr::NULL,
                addr(0x500),
                anchor(addr(0x2000), 0),
            )
            .is_none());

        let mut frame_info = Vec::new();
        let mut frame_addrs = Vec::new();
        assert_eq!(
            cache.extend_above(
                tid(1),
                ThreadStateAddr::NULL,
                anchor(addr(0x2000), 1),
                &mut frame_info,
                &mut frame_addrs,
                10,
            ),
            Some(1)
        );
    }

    #[test]
    fn test_full_hit_requires_first_addr_match() {
        let mut cache = FrameCache::default();

        let frames = vec![make_frame("a"), make_frame("b")];
        let addrs = vec![addr(0x1000), addr(0x2000)];
        store(&mut cache, tid(1), ThreadStateAddr::NULL, frames, addrs);

        // Full hit requires: frame_addr == last_profiled AND addrs[0] == frame_addr
        // Case 1: frame_addr == last_profiled == addrs[0] -> Full hit
        let result = cache.full_candidate(
            tid(1),
            ThreadStateAddr::NULL,
            addr(0x1000),
            anchor(addr(0x1000), 0),
        );
        assert!(result.is_some());

        // Case 2: frame_addr == last_profiled but != addrs[0] -> Miss (stack changed)
        // last_profiled=0x2000 is in cache but at index 1, not 0
        assert!(cache
            .full_candidate(
                tid(1),
                ThreadStateAddr::NULL,
                addr(0x2000),
                anchor(addr(0x2000), 0),
            )
            .is_none());
        let mut frame_info = Vec::new();
        let mut frame_addrs = Vec::new();
        assert_eq!(
            cache.extend_above(
                tid(1),
                ThreadStateAddr::NULL,
                anchor(addr(0x2000), 1),
                &mut frame_info,
                &mut frame_addrs,
                10,
            ),
            Some(0)
        );
    }

    #[test]
    fn test_store_overwrite_same_thread() {
        let mut cache = FrameCache::default();

        // Store initial frames
        store(
            &mut cache,
            tid(1),
            ThreadStateAddr::NULL,
            vec![make_frame("old")],
            vec![addr(0x1000)],
        );
        assert_eq!(cache.entries.iter().flatten().count(), 1);

        // Store new frames for same thread
        store(
            &mut cache,
            tid(1),
            ThreadStateAddr::NULL,
            vec![make_frame("new")],
            vec![addr(0x2000)],
        );
        assert_eq!(cache.entries.iter().flatten().count(), 1);

        // Verify new frames are stored
        let list = cache
            .full_candidate(
                tid(1),
                ThreadStateAddr::NULL,
                addr(0x2000),
                anchor(addr(0x2000), 0),
            )
            .expect("expected full hit");
        let expected = vec![make_frame("new")];
        assert_eq!(&*list, &expected);
    }

    #[test]
    fn test_store_slot_reuse() {
        let config = FrameCacheConfig {
            max_threads: 2,
            max_frames: 10,
        };
        let mut cache = FrameCache::enabled(config);

        // Fill both slots
        store(
            &mut cache,
            tid(1),
            ThreadStateAddr::NULL,
            vec![make_frame("a")],
            vec![addr(0x1000)],
        );
        store(
            &mut cache,
            tid(2),
            ThreadStateAddr::NULL,
            vec![make_frame("b")],
            vec![addr(0x2000)],
        );
        assert_eq!(cache.entries.iter().flatten().count(), 2);

        // Invalidate thread 1
        invalidate_after_observing(&mut cache, &[2]);
        assert_eq!(cache.entries.iter().flatten().count(), 1);

        // Thread 3 should take the freed slot
        store(
            &mut cache,
            tid(3),
            ThreadStateAddr::NULL,
            vec![make_frame("c")],
            vec![addr(0x3000)],
        );
        assert_eq!(cache.entries.iter().flatten().count(), 2);

        // Verify thread 3 is accessible
        let result = cache.full_candidate(
            tid(3),
            ThreadStateAddr::NULL,
            addr(0x3000),
            anchor(addr(0x3000), 0),
        );
        assert!(result.is_some());
    }

    #[test]
    fn test_store_no_available_slots() {
        let config = FrameCacheConfig {
            max_threads: 2,
            max_frames: 10,
        };
        let mut cache = FrameCache::enabled(config);

        // Fill all slots
        store(
            &mut cache,
            tid(1),
            ThreadStateAddr::NULL,
            vec![make_frame("a")],
            vec![addr(0x1000)],
        );
        store(
            &mut cache,
            tid(2),
            ThreadStateAddr::NULL,
            vec![make_frame("b")],
            vec![addr(0x2000)],
        );

        // Try to store thread 3 - no slots available
        let frames = vec![make_frame("c")];
        let rc = store(
            &mut cache,
            tid(3),
            ThreadStateAddr::NULL,
            frames,
            vec![addr(0x3000)],
        );

        // Frames should still be returned wrapped in Rc
        assert_eq!(rc.len(), 1);
        assert_eq!(&*rc, &[make_frame("c")][..]);

        // But thread 3 should not be cached
        assert_eq!(cache.entries.iter().flatten().count(), 2);
        let result = cache.full_candidate(
            tid(3),
            ThreadStateAddr::NULL,
            addr(0x3000),
            anchor(addr(0x3000), 0),
        );
        assert!(result.is_none());
    }

    #[test]
    fn test_store_evicts_different_thread() {
        let config = FrameCacheConfig {
            max_threads: 2,
            max_frames: 10,
        };
        let mut cache = FrameCache::enabled(config);

        // Store for thread 1 in slot 0
        store(
            &mut cache,
            tid(1),
            ThreadStateAddr::NULL,
            vec![make_frame("a")],
            vec![addr(0x1000)],
        );

        // Manually clear slot but leave slot_index pointing to it
        // This simulates an edge case in the eviction logic
        invalidate_after_observing(&mut cache, &[]);

        // Now slot 0 is free, store thread 2 there
        store(
            &mut cache,
            tid(2),
            ThreadStateAddr::NULL,
            vec![make_frame("b")],
            vec![addr(0x2000)],
        );

        // Thread 1 should not be findable
        assert!(cache.find(tid(1)).is_none());
        // Thread 2 should be findable
        assert!(cache.find(tid(2)).is_some());
    }

    #[test]
    fn test_extend_above_null_last_profiled() {
        let mut cache = FrameCache::default();

        store(
            &mut cache,
            tid(1),
            ThreadStateAddr::NULL,
            vec![make_frame("a")],
            vec![addr(0x1000)],
        );

        let mut frame_info = Vec::new();
        let mut frame_addrs = Vec::new();

        let result = cache.extend_above(
            tid(1),
            ThreadStateAddr::NULL,
            anchor(FrameAddr::NULL, 0),
            &mut frame_info,
            &mut frame_addrs,
            10,
        );

        assert!(result.is_none());
        assert!(frame_info.is_empty());
    }

    #[test]
    fn test_extend_above_thread_not_found() {
        let mut cache = FrameCache::default();

        store(
            &mut cache,
            tid(1),
            ThreadStateAddr::NULL,
            vec![make_frame("a")],
            vec![addr(0x1000)],
        );

        let mut frame_info = Vec::new();
        let mut frame_addrs = Vec::new();

        // Thread 999 doesn't exist
        let result = cache.extend_above(
            tid(999),
            ThreadStateAddr::NULL,
            anchor(addr(0x1000), 0),
            &mut frame_info,
            &mut frame_addrs,
            10,
        );

        assert!(result.is_none());
    }

    #[test]
    fn test_extend_above_match_at_end() {
        let mut cache = FrameCache::default();

        let frames = vec![make_frame("a"), make_frame("b")];
        let addrs = vec![addr(0x1000), addr(0x2000)];
        store(&mut cache, tid(1), ThreadStateAddr::NULL, frames, addrs);

        let mut frame_info = Vec::new();
        let mut frame_addrs = Vec::new();

        // Match at last frame (0x2000 at index 1)
        // Skip it, no frames above -> Some(0)
        let result = cache.extend_above(
            tid(1),
            ThreadStateAddr::NULL,
            anchor(addr(0x2000), 1),
            &mut frame_info,
            &mut frame_addrs,
            10,
        );

        assert_eq!(result, Some(0));
        assert!(frame_info.is_empty());
        assert!(frame_addrs.is_empty());
    }

    #[test]
    fn test_extend_above_empty_vectors() {
        let mut cache = FrameCache::default();

        let frames = vec![make_frame("a"), make_frame("b"), make_frame("c")];
        let addrs = vec![addr(0x1000), addr(0x2000), addr(0x3000)];
        store(&mut cache, tid(1), ThreadStateAddr::NULL, frames, addrs);

        let mut frame_info = Vec::new();
        let mut frame_addrs = Vec::new();

        // Match at 0x1000 (index 0), skip it, get frames b and c
        let result = cache.extend_above(
            tid(1),
            ThreadStateAddr::NULL,
            anchor(addr(0x1000), 0),
            &mut frame_info,
            &mut frame_addrs,
            10,
        );

        assert_eq!(result, Some(2));
        let expected_frames = vec![make_frame("b"), make_frame("c")];
        assert_eq!(frame_info, expected_frames);
        assert_eq!(frame_addrs, vec![addr(0x2000), addr(0x3000)]);
    }
}
