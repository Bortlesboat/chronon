//! Stored caller chains for Python frame reuse.
//!
//! Each slot keeps the last stack for one Python thread state. This file only
//! looks at those saved stacks; it never reads the Python process. A lookup
//! finds callers that might still be good, and `frames::reuse` checks them
//! against the live stack before using them.
//!
//! Stacks are leaf first, so the left side is the current frame. For
//! `[leaf@A, caller@B, base@C]` with bookmark A, the cache points at `[B, C]`.
//! The collector reads A again because its line may have changed. If the live
//! stack grew to `[X, A, B, C]`, it joins fresh `[X, A]` to saved `[B, C]`.

use std::cell::Cell;
use std::num::NonZeroUsize;
use std::rc::Rc;

use chronon_process::FrameList;
use chronon_python_engine::{EntryFrameState, FrameAddr, FrameInfo, ThreadStateAddr};

const DEFAULT_MAX_THREADS: NonZeroUsize = NonZeroUsize::new(32).unwrap();
/// Frames kept for each thread. The walker rejects a chain past 1,536 real
/// frames; the extra room is for synthetic frames, which do not count toward
/// that limit. A bigger synthetic-heavy stack is returned but not saved.
const DEFAULT_MAX_FRAMES: NonZeroUsize = NonZeroUsize::new(2048).unwrap();

/// CPython's `last_profiled_frame` and `last_profiled_frame_seq` pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FrameBookmark {
    pub(crate) frame: FrameAddr,
    pub(crate) sequence: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Capacity limits for saved Python caller chains.
pub struct FrameCacheConfig {
    /// Maximum thread-state slots retained across samples.
    pub max_threads: NonZeroUsize,
    /// Maximum real and synthetic frames retained in one slot.
    pub max_frames: NonZeroUsize,
}

impl Default for FrameCacheConfig {
    fn default() -> Self {
        Self {
            max_threads: DEFAULT_MAX_THREADS,
            max_frames: DEFAULT_MAX_FRAMES,
        }
    }
}

/// Why cached callers could not be reused. Each cause has its own counter in
/// [`FrameCacheStats`] (see [`FrameCacheStats::cause`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MissCause {
    // `Anchor` is the legacy public/statistics name for the bookmark.
    /// The thread has no bookmark, as on its first sample, after a cache error,
    /// or in a fresh thread state.
    NoAnchor,
    /// No slot for this thread-state address.
    NoSlot,
    /// The stored chain has no matching bookmark address and sequence.
    SeqMoved,
    /// The bookmark moved while we were reading the stack.
    AnchorRaced,
    /// Fresh A no longer points to the saved caller B. The frame address may
    /// have been recycled.
    StopParentMismatch,
    /// The fresh frames could not join the saved tail. The walk missed the
    /// bookmark, or native-entry data was missing.
    StopNotReached,
    /// The bookmark or top changed during the walk. The fresh frames can be
    /// returned, but they are not saved for reuse.
    TopMoved,
    /// A bookmark write or check failed, so the stack is not saved.
    Unproven,
    /// The walk stopped before the expected base frame. The partial stack is
    /// dropped and nothing is saved.
    WalkIncomplete,
}

impl MissCause {
    /// Every cause, in display order.
    pub const ALL: [MissCause; 9] = [
        MissCause::NoAnchor,
        MissCause::NoSlot,
        MissCause::SeqMoved,
        MissCause::AnchorRaced,
        MissCause::StopParentMismatch,
        MissCause::StopNotReached,
        MissCause::TopMoved,
        MissCause::Unproven,
        MissCause::WalkIncomplete,
    ];

    /// Stable machine-readable name (statistics output keys).
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            MissCause::NoAnchor => "no_anchor",
            MissCause::NoSlot => "no_slot",
            MissCause::SeqMoved => "seq_moved",
            MissCause::AnchorRaced => "anchor_races",
            MissCause::StopParentMismatch => "stop_parent_mismatch",
            MissCause::StopNotReached => "stop_not_reached",
            MissCause::TopMoved => "top_moved",
            MissCause::Unproven => "unproven",
            MissCause::WalkIncomplete => "walk_incomplete",
        }
    }
}

#[derive(Debug, Default)]
/// Hit, miss, and capacity counters for Python frame reuse.
pub struct FrameCacheStats {
    /// Reuse where the bookmark matched before any real cached frame. This is
    /// not necessarily the unchanged-top I/O fast path: new live calls may sit
    /// above a bookmark at cached index zero.
    pub hits: u64,
    /// Reuse where real cached frames had popped before the bookmark match.
    pub partial_hits: u64,
    /// Total walk (miss) samples; [`Self::cause`] breaks it down. Exactly
    /// one cause is recorded per miss, so the causes sum to `misses`.
    pub misses: u64,
    /// Frames returned from cached stack tails.
    pub frames_from_cache: u64,
    by_cause: [u64; MissCause::ALL.len()],
    /// Slots replaced to make room for another thread.
    pub evictions: u64,
    /// Stacks not saved because every slot was used too recently.
    pub evict_refused: u64,
    /// Stacks not saved because they had too many frames.
    pub overflows: u64,
}

impl FrameCacheStats {
    /// Misses attributed to `cause`.
    #[must_use]
    pub fn cause(&self, cause: MissCause) -> u64 {
        self.by_cause[cause as usize]
    }
}

/// What the local lookup found. A candidate is only a possible saved tail; the
/// caller still checks the live stack before using it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CacheLookup {
    Miss {
        cause: MissCause,
    },
    /// Walk through `bookmark.frame`; saved callers after `bookmark_index` are
    /// the candidate tail.
    Candidate(CachedTailCandidate),
}

/// Where a possible saved tail starts in one slot. It is a full hit when every
/// entry before the bookmark is synthetic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CachedTailCandidate {
    slot: usize,
    bookmark_index: usize,
    /// Caller saved on the bookmark frame. Fresh A must point to this same B.
    pub(crate) expected_caller: FrameAddr,
    /// Old walk steps after the bookmark, including frames that were skipped.
    pub(crate) remaining_walked_frames: usize,
}

/// One thread's last saved stack.
struct Slot {
    tstate: ThreadStateAddr,
    bookmark_seq: usize,
    /// Sample number when this slot was last used successfully.
    epoch: u64,
    frames: Vec<FrameInfo>,
    links: FrameLinks,
    walked_frames: usize,
    /// Shared copy for unchanged hits. Fresh `[A]` can point at shared `[B, C]`
    /// instead of copying the tail again. Cleared when the slot changes.
    snapshot: Option<Rc<Vec<FrameInfo>>>,
}

/// Per-frame data kept alongside a saved or in-progress chain.
///
/// `parents` stores the raw `previous` pointer, including skipped interpreter
/// frames. `depths` counts every walked frame, including skipped frames. When
/// link recording is enabled, all three vectors stay aligned with `frames`.
///
/// ```text
/// frames:  [leaf, caller, base]
/// addrs:   [A, B, C]
/// parents: [B, C, shim]
/// depths:  [1, 2, 3]
/// ```
/// If the walker skips something between A and B, B's depth is 3 instead of 2.
#[derive(Default)]
struct FrameLinks {
    addrs: Vec<FrameAddr>,
    parents: Vec<FrameAddr>,
    depths: Vec<usize>,
}

/// Scratch space for one frame walk. This is not the cross-sample frame cache.
///
/// `frames` moves into the returned [`FrameList`]. Cached walks also fill the
/// three link vectors; uncached walks leave them empty. The walker returns the
/// link allocations when it finishes so the next walk can reuse them.
#[derive(Default)]
pub(crate) struct FrameWalkBuffer {
    pub(crate) frames: Vec<FrameInfo>,
    links: FrameLinks,
    record_links: bool,
    pub(crate) walked_frames: usize,
}

impl FrameWalkBuffer {
    pub(crate) fn with_link_capacity(capacity: usize) -> Self {
        Self {
            frames: Vec::new(),
            links: FrameLinks {
                addrs: Vec::with_capacity(capacity),
                parents: Vec::with_capacity(capacity),
                depths: Vec::with_capacity(capacity),
            },
            record_links: false,
            walked_frames: 0,
        }
    }

    pub(crate) fn set_record_links(&mut self, record: bool) {
        debug_assert!(self.frames.is_empty());
        debug_assert!(self.links.addrs.is_empty());
        debug_assert!(self.links.parents.is_empty());
        debug_assert!(self.links.depths.is_empty());
        self.record_links = record;
    }

    pub(crate) fn clear(&mut self) {
        self.frames.clear();
        self.links.addrs.clear();
        self.links.parents.clear();
        self.links.depths.clear();
        self.walked_frames = 0;
    }

    pub(crate) fn push(&mut self, frame: FrameInfo, addr: FrameAddr, parent: FrameAddr) {
        self.frames.push(frame);
        if self.record_links {
            self.links.addrs.push(addr);
            self.links.parents.push(parent);
            self.links.depths.push(self.walked_frames);
        }
    }

    pub(crate) fn push_synthetic(&mut self, frame: FrameInfo) {
        self.push(frame, FrameAddr::NULL, FrameAddr::NULL);
    }

    fn links(&self) -> &FrameLinks {
        assert!(self.record_links, "cached walks must record frame links");
        debug_assert_eq!(self.frames.len(), self.links.addrs.len());
        debug_assert_eq!(self.frames.len(), self.links.parents.len());
        debug_assert_eq!(self.frames.len(), self.links.depths.len());
        &self.links
    }
}

/// Saved frame chains keyed by thread-state address.
pub(crate) struct FrameCache {
    slots: Vec<Slot>,
    config: FrameCacheConfig,
    stats: FrameCacheStats,
    epoch: u64,
    /// Index of the last matching slot. `Cell` lets `find` update the hint
    /// through `&self`.
    last_hit: Cell<usize>,
}

/// How long a slot is protected from eviction. With a guard of 2 at epoch 10,
/// slots last used at 9 or 10 stay; a slot last used at 8 can be replaced. This
/// stops a new thread from kicking out an active one on every sample.
const EVICTION_GUARD_EPOCHS: u64 = 2;

impl FrameCache {
    #[must_use]
    pub(crate) fn new(config: FrameCacheConfig) -> Self {
        Self {
            slots: Vec::new(),
            config,
            stats: FrameCacheStats::default(),
            epoch: EVICTION_GUARD_EPOCHS, // start above the guard window
            last_hit: Cell::new(0),
        }
    }

    #[must_use]
    pub(crate) fn stats(&self) -> &FrameCacheStats {
        &self.stats
    }

    /// Exchange cached contents while keeping each cache's cumulative statistics.
    pub(crate) fn swap_contents(&mut self, other: &mut Self) {
        std::mem::swap(self, other);
        std::mem::swap(&mut self.stats, &mut other.stats);
    }

    pub(crate) fn clear(&mut self) {
        self.slots.clear();
        self.last_hit.set(0);
    }

    /// Advance slot ages once per sample.
    pub(crate) fn begin_sweep(&mut self) {
        self.epoch += 1;
    }

    fn find(&self, tstate: ThreadStateAddr) -> Option<usize> {
        if tstate.is_null() || self.slots.is_empty() {
            return None;
        }
        let n = self.slots.len();
        let hint = self.last_hit.get().min(n - 1);
        // Wrapping scan from the hint without a per-probe division.
        let found = (hint..n)
            .chain(0..hint)
            .find(|&i| self.slots[i].tstate == tstate)?;
        self.last_hit.set(found);
        Some(found)
    }

    /// First real frame in the saved stack. For `[<gc>, A, B]`, this returns A,
    /// which lets the next sample read A alongside the thread state.
    #[must_use]
    pub(crate) fn predicted_top_frame(&self, tstate: ThreadStateAddr) -> Option<FrameAddr> {
        let idx = self.find(tstate)?;
        self.slots[idx]
            .links
            .addrs
            .iter()
            .copied()
            .find(|addr| !addr.is_null())
    }

    /// Match a bookmark against the saved stack. This only reads local memory.
    ///
    /// If `[A, B, C]` was saved at sequence 7, bookmark `(A, 7)` finds
    /// `[B, C]`. After A returns, `(B, 8)` finds `[C]`. `(B, 7)` does not match:
    /// B moved to the top, but the sequence did not move with it.
    ///
    /// CPython zeros both bookmark fields for a new thread state, so a recycled
    /// address cannot accidentally match the old thread's slot.
    #[must_use]
    pub(crate) fn lookup_cached_tail(
        &self,
        tstate: ThreadStateAddr,
        bookmark: FrameBookmark,
    ) -> CacheLookup {
        if bookmark.frame.is_null() {
            return CacheLookup::Miss {
                cause: MissCause::NoAnchor,
            };
        }
        let Some(slot_idx) = self.find(tstate) else {
            return CacheLookup::Miss {
                cause: MissCause::NoSlot,
            };
        };
        let slot = &self.slots[slot_idx];

        let Some(bookmark_index) = slot
            .links
            .addrs
            .iter()
            .position(|&addr| addr == bookmark.frame)
        else {
            return CacheLookup::Miss {
                cause: MissCause::SeqMoved,
            };
        };
        // CPython bumps the sequence when a bookmarked frame pops. Synthetic
        // rows have no frame address, so they do not count.
        let real_pops = slot.links.addrs[..bookmark_index]
            .iter()
            .filter(|addr| !addr.is_null())
            .count();
        if slot.bookmark_seq.wrapping_add(real_pops) != bookmark.sequence {
            return CacheLookup::Miss {
                cause: MissCause::SeqMoved,
            };
        }

        CacheLookup::Candidate(CachedTailCandidate {
            slot: slot_idx,
            bookmark_index,
            expected_caller: slot.links.parents[bookmark_index],
            remaining_walked_frames: slot.walked_frames - slot.links.depths[bookmark_index],
        })
    }

    /// Native entry address for the group containing the bookmark frame. In
    /// `[X(entry), A, B]` with bookmark A, X carries the entry data, so search
    /// from A back toward X.
    #[must_use]
    pub(crate) fn cached_entry_for_group(
        &self,
        candidate: CachedTailCandidate,
    ) -> Option<FrameAddr> {
        self.slots[candidate.slot].frames[..=candidate.bookmark_index]
            .iter()
            .rev()
            .map(|frame| frame.entry_frame)
            .find(|state| *state != EntryFrameState::NONE)
            .and_then(EntryFrameState::address)
            .map(|address| FrameAddr::new(address.as_usize()))
    }

    /// Drop this thread's saved stack so the next lookup misses. The slot
    /// becomes the oldest candidate for eviction.
    pub(crate) fn forget(&mut self, tstate: ThreadStateAddr) {
        if let Some(i) = self.find(tstate) {
            let slot = &mut self.slots[i];
            slot.tstate = ThreadStateAddr::NULL;
            slot.epoch = 0;
            slot.snapshot = None;
        }
    }

    /// Count a cache miss by cause.
    pub(crate) fn record_miss(&mut self, cause: MissCause) {
        self.stats.misses += 1;
        self.stats.by_cause[cause as usize] += 1;
    }

    /// Save a complete walk. The frames are still returned if the cache is full.
    /// For example, a slot with room for two frames returns fresh `[A, B, C]`
    /// but does not keep it for the next sample.
    pub(crate) fn store_full_walk(
        &mut self,
        tstate: ThreadStateAddr,
        bookmark_seq: usize,
        buffer: &mut FrameWalkBuffer,
    ) -> (FrameList, bool) {
        let links = buffer.links();
        let stored = if buffer.frames.len() > self.config.max_frames.get() {
            self.stats.overflows += 1;
            false
        } else if let Some(slot_idx) = self.slot_for_store(tstate) {
            let slot = &mut self.slots[slot_idx];
            slot.tstate = tstate;
            slot.bookmark_seq = bookmark_seq;
            slot.epoch = self.epoch;
            slot.frames.clear();
            slot.frames.extend_from_slice(&buffer.frames);
            slot.links.addrs.clear();
            slot.links.addrs.extend_from_slice(&links.addrs);
            slot.links.parents.clear();
            slot.links.parents.extend_from_slice(&links.parents);
            slot.links.depths.clear();
            slot.links.depths.extend_from_slice(&links.depths);
            slot.walked_frames = buffer.walked_frames;
            slot.snapshot = None;
            self.last_hit.set(slot_idx);
            true
        } else {
            self.stats.evict_refused += 1;
            false
        };
        let frames = FrameList::owned(std::mem::take(&mut buffer.frames));
        (frames, stored)
    }

    /// Join fresh frames to saved callers. Returns the full stack and whether
    /// the new stack fit in the slot.
    ///
    /// ```text
    /// old slot:     [A | B, C]
    /// fresh prefix: [X, A]
    /// new chain:    [X, A | B, C]
    /// ```
    /// `A` was read again; only the callers after it come from the old slot.
    /// If `[X, A, B, C]` is too big, the slot stays `[A, B, C]`, but this sample
    /// still gets fresh `[X, A]` followed by saved `[B, C]`.
    pub(crate) fn commit_validated_tail(
        &mut self,
        candidate: CachedTailCandidate,
        bookmark_seq: usize,
        buffer: &mut FrameWalkBuffer,
    ) -> (FrameList, bool) {
        let CachedTailCandidate {
            slot: slot_idx,
            bookmark_index,
            ..
        } = candidate;
        let (stored, cached_start, tail_len, snapshot_worthy) = {
            let links = buffer.links();
            let slot = &mut self.slots[slot_idx];
            let tail_len = slot.frames.len() - (bookmark_index + 1);
            let full_hit = slot.links.addrs[..bookmark_index]
                .iter()
                .all(|addr| addr.is_null());
            let matched_depth = slot.links.depths[bookmark_index];
            let tail_walked_frames = slot.walked_frames - matched_depth;

            // Check the size before changing the slot. If it is too big, this
            // sample can still use the old tail and the old slot stays usable.
            let stored = buffer.frames.len() + tail_len <= self.config.max_frames.get();
            // An unchanged hit only refreshes entries through A. If their links
            // match, leave the slot alone so the saved callers can stay shared.
            let prefix_only_refresh = full_hit
                && buffer.frames.len() == bookmark_index + 1
                && slot.links.addrs[..=bookmark_index] == links.addrs
                && slot.links.parents[..=bookmark_index] == links.parents;
            if stored && !prefix_only_refresh {
                slot.frames
                    .splice(0..=bookmark_index, buffer.frames.iter().cloned());
                slot.links
                    .addrs
                    .splice(0..=bookmark_index, links.addrs.iter().copied());
                slot.links
                    .parents
                    .splice(0..=bookmark_index, links.parents.iter().copied());
                slot.links
                    .depths
                    .splice(0..=bookmark_index, links.depths.iter().copied());
                // The saved depths started after the old prefix. Move them
                // after the fresh prefix, including frames the walker skipped.
                for depth in &mut slot.links.depths[buffer.frames.len()..] {
                    *depth = buffer.walked_frames + (*depth - matched_depth);
                }
                slot.walked_frames = buffer.walked_frames + tail_walked_frames;
                slot.snapshot = None;
            }
            if stored {
                slot.bookmark_seq = bookmark_seq;
            } else {
                self.stats.overflows += 1;
            }
            slot.epoch = self.epoch;
            if full_hit {
                self.stats.hits += 1;
            } else {
                self.stats.partial_hits += 1;
            }
            self.stats.frames_from_cache += tail_len as u64;

            (
                stored,
                if stored {
                    buffer.frames.len()
                } else {
                    bookmark_index + 1
                },
                tail_len,
                stored && prefix_only_refresh,
            )
        };

        let mut fresh = std::mem::take(&mut buffer.frames);
        if tail_len == 0 {
            return (FrameList::owned(fresh), stored);
        }
        if snapshot_worthy {
            // An unchanged `[A, B, C]` can return fresh `[A]` with a shared
            // `[B, C]` tail. Later hits reuse the same allocation.
            let slot = &mut self.slots[slot_idx];
            let tail = Rc::clone(
                slot.snapshot
                    .get_or_insert_with(|| Rc::new(slot.frames.clone())),
            );
            return (FrameList::chain(fresh, tail, cached_start), stored);
        }
        fresh
            .extend_from_slice(&self.slots[slot_idx].frames[cached_start..cached_start + tail_len]);
        (FrameList::owned(fresh), stored)
    }

    /// Find this thread's slot, allocate one, or evict an old slot.
    fn slot_for_store(&mut self, tstate: ThreadStateAddr) -> Option<usize> {
        if let Some(idx) = self.find(tstate) {
            return Some(idx);
        }
        if self.slots.len() < self.config.max_threads.get() {
            self.slots.push(Slot {
                tstate,
                bookmark_seq: 0,
                epoch: self.epoch,
                frames: Vec::new(),
                links: FrameLinks::default(),
                walked_frames: 0,
                snapshot: None,
            });
            return Some(self.slots.len() - 1);
        }
        let victim = (0..self.slots.len()).min_by_key(|&i| self.slots[i].epoch)?;
        if self.slots[victim].epoch + EVICTION_GUARD_EPOCHS > self.epoch {
            return None;
        }
        self.stats.evictions += 1;
        Some(victim)
    }
}

impl Default for FrameCache {
    fn default() -> Self {
        Self::new(FrameCacheConfig::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chronon_python_engine::LocationInfo;

    fn walk(frames: &[FrameInfo], addrs: &[FrameAddr], parents: &[FrameAddr]) -> FrameWalkBuffer {
        let mut walked_frames = 0;
        let depths = addrs
            .iter()
            .map(|addr| {
                if !addr.is_null() {
                    walked_frames += 1;
                }
                walked_frames
            })
            .collect();
        FrameWalkBuffer {
            frames: frames.to_vec(),
            links: FrameLinks {
                addrs: addrs.to_vec(),
                parents: parents.to_vec(),
                depths,
            },
            record_links: true,
            walked_frames,
        }
    }

    fn frame(name: &str) -> FrameInfo {
        FrameInfo {
            file_name: "test.py".into(),
            location: LocationInfo::default(),
            func_name: name.into(),
            opcode: None,
            entry_frame: EntryFrameState::NONE,
            basename_start: 0,
        }
    }

    fn addr(value: usize) -> FrameAddr {
        FrameAddr::new(value)
    }

    fn tstate(value: usize) -> ThreadStateAddr {
        ThreadStateAddr::new(value)
    }

    fn config(max_threads: usize, max_frames: usize) -> FrameCacheConfig {
        FrameCacheConfig {
            max_threads: NonZeroUsize::new(max_threads).unwrap(),
            max_frames: NonZeroUsize::new(max_frames).unwrap(),
        }
    }

    fn bookmark(frame: usize, seq: usize) -> FrameBookmark {
        FrameBookmark {
            frame: addr(frame),
            sequence: seq,
        }
    }

    fn names(frames: &FrameList) -> Vec<String> {
        frames
            .iter()
            .map(|frame| frame.func_name.to_string())
            .collect()
    }

    fn candidate(lookup: CacheLookup, slot: usize, bookmark_index: usize) -> CachedTailCandidate {
        let CacheLookup::Candidate(candidate) = lookup else {
            panic!("expected cached-tail candidate, got {lookup:?}");
        };
        assert_eq!(candidate.slot, slot);
        assert_eq!(candidate.bookmark_index, bookmark_index);
        candidate
    }

    /// Store a full walk of `(name, addr, parent)` entries. `parent` is the
    /// frame's raw `previous` pointer. For realistic chains the deepest
    /// entry's parent is an interpreter shim address, not NULL.
    fn store_walk(
        cache: &mut FrameCache,
        ts: ThreadStateAddr,
        seq: usize,
        entries: &[(&str, usize, usize)],
    ) -> bool {
        let frames: Vec<FrameInfo> = entries.iter().map(|(n, _, _)| frame(n)).collect();
        let addrs: Vec<FrameAddr> = entries.iter().map(|(_, a, _)| addr(*a)).collect();
        let parents: Vec<FrameAddr> = entries.iter().map(|(_, _, p)| addr(*p)).collect();
        let mut buffer = walk(&frames, &addrs, &parents);
        let (_, stored) = cache.store_full_walk(ts, seq, &mut buffer);
        stored
    }

    fn commit_candidate(
        cache: &mut FrameCache,
        seq: usize,
        lookup: CacheLookup,
        mut fresh: FrameWalkBuffer,
    ) -> (FrameList, bool) {
        let CacheLookup::Candidate(candidate) = lookup else {
            panic!("expected cached-tail candidate, got {lookup:?}");
        };
        cache.commit_validated_tail(candidate, seq, &mut fresh)
    }

    /// Interpreter-owned entry-shim address: real chains bottom out here.
    const SHIM: usize = 0xDEAD_0000;

    #[test]
    fn lookup_reports_no_bookmark_no_slot_and_sequence_miss() {
        let mut cache = FrameCache::default();
        assert_eq!(
            cache.lookup_cached_tail(tstate(0x10), bookmark(0, 0)),
            CacheLookup::Miss {
                cause: MissCause::NoAnchor
            }
        );
        assert_eq!(
            cache.lookup_cached_tail(tstate(0x10), bookmark(0x1000, 0)),
            CacheLookup::Miss {
                cause: MissCause::NoSlot
            }
        );
        let _ = store_walk(&mut cache, tstate(0x10), 0, &[("leaf", 0x1000, SHIM)]);
        // Bookmark address absent from the slot entirely.
        assert_eq!(
            cache.lookup_cached_tail(tstate(0x10), bookmark(0x9999, 0)),
            CacheLookup::Miss {
                cause: MissCause::SeqMoved
            }
        );
    }

    #[test]
    fn full_hit_roundtrip() {
        let mut cache = FrameCache::default();
        let ts = tstate(0x10);
        let stored = store_walk(
            &mut cache,
            ts,
            7,
            &[
                ("leaf", 0x1000, 0x2000),
                ("mid", 0x2000, 0x3000),
                ("base", 0x3000, SHIM),
            ],
        );
        assert!(stored);

        // Same top, same seq: full hit at index 0.
        let lookup = cache.lookup_cached_tail(ts, bookmark(0x1000, 7));
        let candidate = candidate(lookup, 0, 0);
        assert_eq!(candidate.expected_caller, addr(0x2000));
        assert_eq!(candidate.remaining_walked_frames, 2);

        // Fresh re-read of the leaf; callers come from the slot.
        let fresh = [frame("leaf2")];
        let (frames, stored) = commit_candidate(
            &mut cache,
            7,
            lookup,
            walk(&fresh, &[addr(0x1000)], &[addr(0x2000)]),
        );
        assert!(stored);
        assert_eq!(names(&frames), ["leaf2", "mid", "base"]);
        assert_eq!(cache.stats().hits, 1);
        assert_eq!(cache.stats().frames_from_cache, 2);
    }

    #[test]
    fn leading_synthetic_full_hits_share_the_cached_tail() {
        let mut cache = FrameCache::default();
        let ts = tstate(0x10);
        let mut stored = walk(
            &[frame("<GC>"), frame("leaf"), frame("caller")],
            &[FrameAddr::NULL, addr(0x1000), addr(0x2000)],
            &[FrameAddr::NULL, addr(0x2000), addr(SHIM)],
        );
        let _ = cache.store_full_walk(ts, 7, &mut stored);

        let fresh = || {
            walk(
                &[frame("<GC>"), frame("leaf fresh")],
                &[FrameAddr::NULL, addr(0x1000)],
                &[FrameAddr::NULL, addr(0x2000)],
            )
        };
        let first_lookup = cache.lookup_cached_tail(ts, bookmark(0x1000, 7));
        let (first, first_stored) = commit_candidate(&mut cache, 7, first_lookup, fresh());
        assert!(first_stored);
        assert_eq!(names(&first), ["<GC>", "leaf fresh", "caller"]);
        let first_snapshot = Rc::clone(
            cache.slots[0]
                .snapshot
                .as_ref()
                .expect("full hit creates a shared snapshot"),
        );
        let second_lookup = cache.lookup_cached_tail(ts, bookmark(0x1000, 7));
        let (second, second_stored) = commit_candidate(&mut cache, 7, second_lookup, fresh());
        assert!(second_stored);
        let second_snapshot = cache.slots[0]
            .snapshot
            .as_ref()
            .expect("snapshot stays valid");

        assert!(Rc::ptr_eq(&first_snapshot, second_snapshot));
        assert_eq!(names(&second), ["<GC>", "leaf fresh", "caller"]);
        assert_eq!(cache.stats().hits, 2);
        assert_eq!(cache.stats().partial_hits, 0);
    }

    #[test]
    fn deepest_frame_parent_is_the_shim_not_null() {
        // A thread idling at module level: the matched frame's raw previous
        // is the interpreter entry shim. The cross-check must expect the
        // SHIM address (what the walker will re-read), never NULL.
        let mut cache = FrameCache::default();
        let ts = tstate(0x10);
        let _ = store_walk(&mut cache, ts, 0, &[("<module>", 0x1000, SHIM)]);

        let lookup = cache.lookup_cached_tail(ts, bookmark(0x1000, 0));
        let candidate = candidate(lookup, 0, 0);
        assert_eq!(candidate.expected_caller, addr(SHIM));
    }

    #[test]
    fn bookmark_on_an_entry_shim_is_not_a_cache_match() {
        let mut cache = FrameCache::default();
        let ts = tstate(0x10);
        let frames = vec![frame("leaf"), frame("caller"), frame("base")];
        let mut output = walk(
            &frames,
            &[addr(0x1000), addr(0x2000), addr(0x3000)],
            &[addr(0x50), addr(0x3000), FrameAddr::NULL],
        );
        let _ = cache.store_full_walk(ts, 7, &mut output);

        assert_eq!(
            cache.lookup_cached_tail(ts, bookmark(0x50, 8)),
            CacheLookup::Miss {
                cause: MissCause::SeqMoved
            }
        );
    }

    #[test]
    fn cached_depth_preserves_skipped_frames() {
        let mut cache = FrameCache::default();
        let ts = tstate(0x10);
        let mut fresh = FrameWalkBuffer {
            frames: vec![frame("leaf"), frame("synthetic"), frame("base")],
            links: FrameLinks {
                addrs: vec![addr(0x1000), FrameAddr::NULL, addr(0x2000)],
                parents: vec![addr(0x2000), FrameAddr::NULL, addr(SHIM)],
                // Two skipped frames occurred between leaf and base; one more
                // interpreter-owned frame terminated the chain.
                depths: vec![1, 3, 4],
            },
            record_links: true,
            walked_frames: 5,
        };
        let _ = cache.store_full_walk(ts, 0, &mut fresh);

        let CacheLookup::Candidate(candidate) = cache.lookup_cached_tail(ts, bookmark(0x1000, 0))
        else {
            panic!("expected cached-tail candidate");
        };
        assert_eq!(candidate.remaining_walked_frames, 4);
    }

    #[test]
    fn partial_hit_requires_seq_advance_of_real_pops() {
        let mut cache = FrameCache::default();
        let ts = tstate(0x10);
        let _ = store_walk(
            &mut cache,
            ts,
            7,
            &[
                ("leaf", 0x1000, 0x2000),
                ("mid", 0x2000, 0x3000),
                ("base", 0x3000, SHIM),
            ],
        );

        // Bookmark moved to "mid" (index 1) => one real pop => seq 8.
        let _ = candidate(cache.lookup_cached_tail(ts, bookmark(0x2000, 8)), 0, 1);
        // Same match with an unmoved seq is a recycled address, not a pop.
        assert_eq!(
            cache.lookup_cached_tail(ts, bookmark(0x2000, 7)),
            CacheLookup::Miss {
                cause: MissCause::SeqMoved
            }
        );
    }

    #[test]
    fn pending_entry_blocks_lookup_across_group_boundary() {
        let mut cache = FrameCache::default();
        let ts = tstate(0x10);
        let mut frames = vec![frame("leaf"), frame("mid"), frame("base")];
        frames[0].entry_frame = EntryFrameState::complete(addr(0x1800));
        frames[1].entry_frame = EntryFrameState::PENDING;
        let mut output = walk(
            &frames,
            &[addr(0x1000), addr(0x2000), addr(0x3000)],
            &[addr(0x2000), addr(0x3000), addr(SHIM)],
        );
        let (_, stored) = cache.store_full_walk(ts, 7, &mut output);
        assert!(stored);

        let CacheLookup::Candidate(reuse) = cache.lookup_cached_tail(ts, bookmark(0x2000, 8))
        else {
            panic!("expected partial reuse");
        };
        assert_eq!(cache.cached_entry_for_group(reuse), None);
    }

    #[test]
    fn reuse_finds_completed_entry_within_group() {
        let mut cache = FrameCache::default();
        let ts = tstate(0x10);
        let mut frames = vec![frame("leaf"), frame("mid"), frame("base")];
        frames[0].entry_frame = EntryFrameState::complete(addr(0x1800));
        let mut output = walk(
            &frames,
            &[addr(0x1000), addr(0x2000), addr(0x3000)],
            &[addr(0x2000), addr(0x3000), addr(SHIM)],
        );
        let (_, stored) = cache.store_full_walk(ts, 7, &mut output);
        assert!(stored);

        let CacheLookup::Candidate(reuse) = cache.lookup_cached_tail(ts, bookmark(0x2000, 8))
        else {
            panic!("expected partial reuse");
        };
        assert_eq!(cache.cached_entry_for_group(reuse), Some(addr(0x1800)));
    }

    #[test]
    fn seq_comparison_wraps_like_uintptr() {
        let mut cache = FrameCache::default();
        let ts = tstate(0x10);
        let _ = store_walk(
            &mut cache,
            ts,
            usize::MAX,
            &[("leaf", 0x1000, 0x2000), ("mid", 0x2000, SHIM)],
        );
        // One real pop from usize::MAX wraps to 0.
        let _ = candidate(cache.lookup_cached_tail(ts, bookmark(0x2000, 0)), 0, 1);
    }

    #[test]
    fn synthetic_null_addrs_do_not_count_as_pops() {
        let mut cache = FrameCache::default();
        let ts = tstate(0x10);
        let _ = store_walk(
            &mut cache,
            ts,
            7,
            &[
                ("leaf", 0x1000, 0x2000),
                ("<GC>", 0, 0),
                ("mid", 0x2000, 0x3000),
                ("base", 0x3000, SHIM),
            ],
        );
        // Match at index 2 with one REAL frame (leaf) below it => seq 8.
        let _ = candidate(cache.lookup_cached_tail(ts, bookmark(0x2000, 8)), 0, 2);
    }

    #[test]
    fn grow_at_leaf_partial_reuses_via_match_at_zero() {
        let mut cache = FrameCache::default();
        let ts = tstate(0x10);
        let _ = store_walk(
            &mut cache,
            ts,
            3,
            &[("mid", 0x2000, 0x3000), ("base", 0x3000, SHIM)],
        );

        // Thread called deeper: bookmark still at "mid" (slot index 0), new
        // frames above it. lookup_cached_tail must NOT demand top == bookmark.frame.
        let lookup = cache.lookup_cached_tail(ts, bookmark(0x2000, 3));
        let _ = candidate(lookup, 0, 0);
        let fresh = [frame("new_leaf"), frame("mid2")];
        let (frames, stored) = commit_candidate(
            &mut cache,
            3,
            lookup,
            walk(
                &fresh,
                &[addr(0x1500), addr(0x2000)],
                &[addr(0x2000), addr(0x3000)],
            ),
        );
        assert!(stored);
        assert_eq!(names(&frames), ["new_leaf", "mid2", "base"]);
        assert_eq!(cache.stats().hits, 1);
    }

    #[test]
    fn interior_partial_commit_splices_with_tail_shift() {
        let mut cache = FrameCache::default();
        let ts = tstate(0x10);
        let _ = store_walk(
            &mut cache,
            ts,
            7,
            &[
                ("leaf", 0x1000, 0x2000),
                ("mid", 0x2000, 0x3000),
                ("base", 0x3000, SHIM),
            ],
        );

        // Bookmark popped to "mid" (seq 8); thread then called two new frames.
        let lookup = cache.lookup_cached_tail(ts, bookmark(0x2000, 8));
        let _ = candidate(lookup, 0, 1);
        let fresh = [frame("n1"), frame("n2"), frame("mid2")];
        let (frames, stored) = commit_candidate(
            &mut cache,
            8,
            lookup,
            walk(
                &fresh,
                &[addr(0x500), addr(0x600), addr(0x2000)],
                &[addr(0x600), addr(0x2000), addr(0x3000)],
            ),
        );
        assert!(stored);
        assert_eq!(names(&frames), ["n1", "n2", "mid2", "base"]);
        assert_eq!(cache.stats().partial_hits, 1);
        // The slot now classifies against the spliced content.
        let _ = candidate(cache.lookup_cached_tail(ts, bookmark(0x500, 8)), 0, 0);
    }

    #[test]
    fn refused_overflow_store_leaves_slot_untouched() {
        let mut cache = FrameCache::new(config(4, 3));
        let ts = tstate(0x10);
        let _ = store_walk(
            &mut cache,
            ts,
            7,
            &[
                ("leaf", 0x1000, 0x2000),
                ("mid", 0x2000, 0x3000),
                ("base", 0x3000, SHIM),
            ],
        );

        let lookup = cache.lookup_cached_tail(ts, bookmark(0x1000, 7));
        // Fresh segment of 2 + tail of 2 exceeds capacity 3.
        let fresh = [frame("a"), frame("b")];
        let (frames, stored) = commit_candidate(
            &mut cache,
            7,
            lookup,
            walk(
                &fresh,
                &[addr(0x500), addr(0x1000)],
                &[addr(0x1000), addr(0x2000)],
            ),
        );
        assert!(!stored);
        assert_eq!(cache.stats().overflows, 1);

        // Output still complete: scratch + original tail.
        assert_eq!(names(&frames), ["a", "b", "mid", "base"]);

        // Slot untouched: the old pair still classifies.
        let _ = candidate(cache.lookup_cached_tail(ts, bookmark(0x1000, 7)), 0, 0);
    }

    #[test]
    fn walk_commit_refuses_chains_beyond_capacity() {
        let mut cache = FrameCache::new(config(4, 2));
        let refused = store_walk(
            &mut cache,
            tstate(0x10),
            0,
            &[
                ("a", 0x1000, 0x2000),
                ("b", 0x2000, 0x3000),
                ("c", 0x3000, SHIM),
            ],
        );
        assert!(!refused);
        assert_eq!(cache.stats().overflows, 1);
        assert_eq!(
            cache.lookup_cached_tail(tstate(0x10), bookmark(0x1000, 0)),
            CacheLookup::Miss {
                cause: MissCause::NoSlot
            }
        );
    }

    #[test]
    fn eviction_is_pressure_only_and_never_recent() {
        let mut cache = FrameCache::new(config(2, 16));
        cache.begin_sweep();
        let _ = store_walk(&mut cache, tstate(0x10), 0, &[("a", 0x1000, SHIM)]);
        let _ = store_walk(&mut cache, tstate(0x20), 0, &[("b", 0x2000, SHIM)]);

        // Both victims are too recent for the third thread in this epoch.
        let refused = store_walk(&mut cache, tstate(0x30), 0, &[("c", 0x3000, SHIM)]);
        assert!(!refused);
        assert_eq!(cache.stats().evict_refused, 1);
        let _ = candidate(
            cache.lookup_cached_tail(tstate(0x10), bookmark(0x1000, 0)),
            0,
            0,
        );

        // Two epochs later the min-epoch slot is evictable.
        cache.begin_sweep();
        cache.begin_sweep();
        let stored = store_walk(&mut cache, tstate(0x30), 0, &[("c", 0x3000, SHIM)]);
        assert!(stored);
        assert_eq!(cache.stats().evictions, 1);
    }

    #[test]
    fn evicted_thread_full_hits_after_restore() {
        let mut cache = FrameCache::new(config(1, 16));
        cache.begin_sweep();
        let _ = store_walk(&mut cache, tstate(0x10), 5, &[("a", 0x1000, SHIM)]);
        cache.begin_sweep();
        cache.begin_sweep();
        // Pressure evicts thread 0x10's slot.
        let _ = store_walk(&mut cache, tstate(0x20), 0, &[("b", 0x2000, SHIM)]);
        assert_eq!(
            cache.lookup_cached_tail(tstate(0x10), bookmark(0x1000, 5)),
            CacheLookup::Miss {
                cause: MissCause::NoSlot
            }
        );
        // Thread 0x10 re-stores (its remote seq is unchanged) and hits again.
        cache.begin_sweep();
        cache.begin_sweep();
        let _ = store_walk(&mut cache, tstate(0x10), 5, &[("a", 0x1000, SHIM)]);
        let _ = candidate(
            cache.lookup_cached_tail(tstate(0x10), bookmark(0x1000, 5)),
            0,
            0,
        );
    }

    #[test]
    fn slots_are_keyed_by_tstate_and_skip_synthetic_tops() {
        let mut cache = FrameCache::default();
        let _ = store_walk(
            &mut cache,
            tstate(0x10),
            0,
            &[("<GC>", 0, 0), ("a", 0x1000, SHIM)],
        );
        let _ = store_walk(&mut cache, tstate(0x20), 0, &[("b", 0x2000, SHIM)]);

        // predicted_top_frame skips the leading NULL synthetic address.
        assert_eq!(cache.predicted_top_frame(tstate(0x10)), Some(addr(0x1000)));
        assert_eq!(cache.predicted_top_frame(tstate(0x20)), Some(addr(0x2000)));
        assert_eq!(cache.predicted_top_frame(tstate(0x30)), None);
    }
}
