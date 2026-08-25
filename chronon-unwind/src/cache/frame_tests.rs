use super::*;
use crate::types::LocationInfo;

trait FrameCacheTestExt {
    fn full_candidate(
        &self,
        thread_id: NativeThreadId,
        thread_state_addr: ThreadStateAddr,
        frame_addr: FrameAddr,
        anchor: FrameCacheAnchor,
    ) -> Option<Rc<Vec<FrameInfo>>>;

    fn extend_above(
        &mut self,
        thread_id: NativeThreadId,
        thread_state_addr: ThreadStateAddr,
        anchor: FrameCacheAnchor,
        frames: &mut Vec<FrameInfo>,
        frame_addrs: &mut Vec<FrameAddr>,
        max_addrs: usize,
    ) -> Option<usize>;
}

impl FrameCacheTestExt for FrameCache {
    fn full_candidate(
        &self,
        thread_id: NativeThreadId,
        thread_state_addr: ThreadStateAddr,
        frame_addr: FrameAddr,
        anchor: FrameCacheAnchor,
    ) -> Option<Rc<Vec<FrameInfo>>> {
        self.full_candidate_with_entries(thread_id, thread_state_addr, frame_addr, anchor)
            .map(|(frames, _)| frames)
    }

    fn extend_above(
        &mut self,
        thread_id: NativeThreadId,
        thread_state_addr: ThreadStateAddr,
        anchor: FrameCacheAnchor,
        frames: &mut Vec<FrameInfo>,
        frame_addrs: &mut Vec<FrameAddr>,
        max_addrs: usize,
    ) -> Option<usize> {
        let candidate = self.partial_candidate(thread_id, thread_state_addr, anchor)?;
        self.extend_above_with_entries(
            candidate,
            FrameCacheExtension {
                frames,
                frame_addrs,
                entry_frame_addrs: None,
            },
            max_addrs,
        )
    }
}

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

fn make_entry_frame(name: &str) -> FrameInfo {
    FrameInfo {
        is_entry: true,
        ..make_frame(name)
    }
}

fn addr(val: usize) -> FrameAddr {
    FrameAddr::new(val)
}

fn frame_names(frames: &[FrameInfo]) -> Vec<&str> {
    frames
        .iter()
        .map(|frame| frame.func_name.as_ref())
        .collect()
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
    CompleteChain::from_parts_with_entries_for_test(frames, addrs, Vec::new())
}

fn complete_chain_with_entries(
    frames: Vec<FrameInfo>,
    addrs: Vec<FrameAddr>,
    entry_frame_addrs: Vec<FrameAddr>,
) -> CompleteChain {
    CompleteChain::from_parts_with_entries_for_test(frames, addrs, entry_frame_addrs)
}

#[test]
fn full_hit_preserves_entry_frame_addresses() {
    let mut cache = FrameCache::default();
    let entries = vec![addr(0x1800), addr(0x2800)];
    cache.store_chain_with_anchor(
        tid(1),
        ThreadStateAddr::new(0xCAFE),
        7,
        complete_chain_with_entries(
            vec![make_frame("leaf"), make_entry_frame("caller")],
            vec![addr(0x1000), addr(0x2000)],
            entries.clone(),
        ),
    );

    let (_, cached_entries) = cache
        .full_candidate_with_entries(
            tid(1),
            ThreadStateAddr::new(0xCAFE),
            addr(0x1000),
            anchor(addr(0x1000), 7),
        )
        .expect("cached chain should match");
    assert_eq!(cached_entries.as_slice(), entries);
}

#[test]
fn partial_hit_preserves_entries_for_every_returned_group() {
    let mut cache = FrameCache::default();
    cache.store_chain_with_anchor(
        tid(1),
        ThreadStateAddr::new(0xCAFE),
        0,
        complete_chain_with_entries(
            vec![
                make_frame("leaf"),
                make_frame("inner"),
                make_entry_frame("outer"),
                make_frame("root"),
            ],
            vec![addr(0x1000), addr(0x2000), addr(0x3000), addr(0x4000)],
            vec![addr(0x2800), addr(0x4800)],
        ),
    );

    let mut frames = vec![make_frame("live leaf"), make_frame("live inner")];
    let mut addrs = vec![addr(0x1000), addr(0x2000)];
    let mut entries = Vec::new();
    let candidate = cache
        .partial_candidate(
            tid(1),
            ThreadStateAddr::new(0xCAFE),
            anchor(addr(0x2000), 1),
        )
        .expect("cached anchor should match");
    let extended = cache.extend_above_with_entries(
        candidate,
        FrameCacheExtension {
            frames: &mut frames,
            frame_addrs: &mut addrs,
            entry_frame_addrs: Some(&mut entries),
        },
        usize::MAX,
    );

    assert_eq!(
        (extended, frame_names(&frames), addrs, entries),
        (
            Some(2),
            vec!["live leaf", "live inner", "outer", "root"],
            vec![addr(0x1000), addr(0x2000), addr(0x3000), addr(0x4000)],
            vec![addr(0x2800), addr(0x4800)],
        )
    );
}

#[test]
fn partial_hit_limits_entries_to_groups_in_the_returned_prefix() {
    let mut cache = FrameCache::default();
    cache.store_chain_with_anchor(
        tid(1),
        ThreadStateAddr::new(0xCAFE),
        0,
        complete_chain_with_entries(
            vec![
                make_frame("leaf"),
                make_frame("anchor"),
                make_entry_frame("middle"),
                make_frame("middle caller"),
                make_entry_frame("omitted outer"),
                make_frame("omitted root"),
            ],
            vec![
                addr(0x1000),
                addr(0x2000),
                addr(0x3000),
                addr(0x4000),
                addr(0x5000),
                addr(0x6000),
            ],
            vec![addr(0x2800), addr(0x4800), addr(0x6800)],
        ),
    );

    let mut frames = vec![make_frame("live leaf"), make_frame("live anchor")];
    let mut addrs = vec![addr(0x1000), addr(0x2000)];
    let mut entries = Vec::new();
    let candidate = cache
        .partial_candidate(
            tid(1),
            ThreadStateAddr::new(0xCAFE),
            anchor(addr(0x2000), 1),
        )
        .expect("cached anchor should match");
    let extended = cache.extend_above_with_entries(
        candidate,
        FrameCacheExtension {
            frames: &mut frames,
            frame_addrs: &mut addrs,
            entry_frame_addrs: Some(&mut entries),
        },
        4,
    );

    assert_eq!(
        (extended, frame_names(&frames), addrs, entries),
        (
            Some(2),
            vec!["live leaf", "live anchor", "middle", "middle caller"],
            vec![addr(0x1000), addr(0x2000), addr(0x3000), addr(0x4000)],
            vec![addr(0x2800), addr(0x4800)],
        )
    );
}

#[test]
fn partial_hit_without_entry_metadata_reuses_cached_frames() {
    let mut cache = FrameCache::default();
    cache.store_chain_with_anchor(
        tid(1),
        ThreadStateAddr::new(0xCAFE),
        0,
        complete_chain_with_entries(
            vec![make_frame("leaf"), make_frame("caller")],
            vec![addr(0x1000), addr(0x2000)],
            Vec::new(),
        ),
    );

    let mut frames = vec![make_frame("live leaf")];
    let mut addrs = vec![addr(0x1000)];
    let candidate = cache
        .partial_candidate(
            tid(1),
            ThreadStateAddr::new(0xCAFE),
            anchor(addr(0x1000), 0),
        )
        .expect("cached anchor should match");
    let extended = cache.extend_above_with_entries(
        candidate,
        FrameCacheExtension {
            frames: &mut frames,
            frame_addrs: &mut addrs,
            entry_frame_addrs: None,
        },
        usize::MAX,
    );

    assert_eq!(
        (extended, frame_names(&frames), addrs),
        (
            Some(1),
            vec!["live leaf", "caller"],
            vec![addr(0x1000), addr(0x2000)],
        )
    );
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

    let mut extended_frames = Vec::new();
    let mut extended_addrs = Vec::new();
    assert_eq!(
        cache.extend_above(
            tid(1),
            ThreadStateAddr::NULL,
            anchor(addr(0x2000), 1),
            &mut extended_frames,
            &mut extended_addrs,
            10,
        ),
        Some(3)
    );
    assert_eq!(frame_names(&extended_frames), ["c", "d", "e"]);
    assert_eq!(extended_addrs, [addr(0x3000)]);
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
