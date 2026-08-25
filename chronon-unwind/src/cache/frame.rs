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
use crate::types::frame::EntryFrameAddrs;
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
    entry_frame_addrs: EntryFrameAddrs,
}

pub(crate) struct FrameCacheExtension<'a> {
    pub(crate) frames: &'a mut Vec<FrameInfo>,
    pub(crate) frame_addrs: &'a mut Vec<FrameAddr>,
    pub(crate) entry_frame_addrs: &'a mut Vec<FrameAddr>,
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

    #[cfg(test)]
    pub(crate) fn full_candidate(
        &self,
        thread_id: NativeThreadId,
        thread_state_addr: ThreadStateAddr,
        frame_addr: FrameAddr,
        anchor: FrameCacheAnchor,
    ) -> Option<Rc<Vec<FrameInfo>>> {
        self.full_candidate_with_entries(thread_id, thread_state_addr, frame_addr, anchor)
            .map(|(frames, _)| frames)
    }

    pub(crate) fn full_candidate_with_entries(
        &self,
        thread_id: NativeThreadId,
        thread_state_addr: ThreadStateAddr,
        frame_addr: FrameAddr,
        anchor: FrameCacheAnchor,
    ) -> Option<(Rc<Vec<FrameInfo>>, EntryFrameAddrs)> {
        if anchor.frame.is_null() {
            return None;
        }

        let entry = self.find(thread_id)?;
        (entry.thread_state_addr == thread_state_addr
            && frame_addr == anchor.frame
            && entry.addrs.first() == Some(&frame_addr)
            && entry.anchor_sequence == anchor.sequence)
            .then(|| (Rc::clone(&entry.frames), entry.entry_frame_addrs.clone()))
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

    #[cfg(test)]
    pub(crate) fn extend_above(
        &mut self,
        thread_id: NativeThreadId,
        thread_state_addr: ThreadStateAddr,
        anchor: FrameCacheAnchor,
        frame_info: &mut Vec<FrameInfo>,
        frame_addrs: &mut Vec<FrameAddr>,
        max_addrs: usize,
    ) -> Option<usize> {
        let mut entry_frame_addrs = Vec::new();
        self.extend_above_with_entries(
            thread_id,
            thread_state_addr,
            anchor,
            FrameCacheExtension {
                frames: frame_info,
                frame_addrs,
                entry_frame_addrs: &mut entry_frame_addrs,
            },
            max_addrs,
        )
    }

    pub(crate) fn extend_above_with_entries(
        &mut self,
        thread_id: NativeThreadId,
        thread_state_addr: ThreadStateAddr,
        anchor: FrameCacheAnchor,
        output: FrameCacheExtension<'_>,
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

        let remaining_capacity = max_addrs.saturating_sub(output.frame_addrs.len());
        let frames_to_take = entry
            .frames
            .len()
            .saturating_sub(start_idx)
            .min(remaining_capacity);
        let end_idx = start_idx + frames_to_take;

        let completed_groups = entry.frames[..start_idx]
            .iter()
            .filter(|frame| frame.is_entry)
            .count();
        let represented_groups = 1 + entry.frames[start_idx..end_idx]
            .iter()
            .filter(|frame| frame.is_entry)
            .count();
        let entry_end = completed_groups.checked_add(represented_groups)?;
        output.entry_frame_addrs.extend_from_slice(
            entry
                .entry_frame_addrs
                .as_slice()
                .get(completed_groups..entry_end)?,
        );

        if start_idx >= entry.frames.len() {
            // No frames above the matched one
            return Some(0);
        }

        let frames_extended = if remaining_capacity > 0 {
            let frames_to_add = &entry.frames[start_idx..];
            output
                .frames
                .extend(frames_to_add[..frames_to_take].iter().cloned());
            frames_to_take
        } else {
            0
        };

        for &addr in entry.addrs[start_idx..].iter().take(frames_extended) {
            output.frame_addrs.push(addr);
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
        let (frames, addrs, entry_frame_addrs) = chain.into_parts();
        self.store_parts(
            thread_id,
            thread_state_addr,
            anchor_sequence,
            frames,
            addrs,
            entry_frame_addrs,
        )
    }

    fn store_parts(
        &mut self,
        thread_id: NativeThreadId,
        thread_state_addr: ThreadStateAddr,
        anchor_sequence: usize,
        frames: Vec<FrameInfo>,
        addrs: Vec<FrameAddr>,
        entry_frame_addrs: EntryFrameAddrs,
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
            entry_frame_addrs,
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
#[path = "frame_tests.rs"]
mod tests;
