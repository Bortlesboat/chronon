use super::*;
use crate::types::frame::{StackChunkInfo, StackChunkList};
use chronon_process::{RemoteAddress, StructOffset};
use chronon_python_engine::offsets::STACK_CHUNK_DATA_OFFSET;
use chronon_test_support::MockProcess;

fn addr(val: usize) -> FrameAddr {
    FrameAddr::new(val)
}

#[test]
fn live_frame_cache_anchor_read_observes_sequence_change() {
    let process = MockProcess::new(1);
    let tstate = ThreadStateAddr::new(0x1_000);
    let frame_offset = StructOffset::new(0x20);
    let sequence_offset = StructOffset::new(0x20 + std::mem::size_of::<usize>());
    process.set_value(0x1_020, [0x2_000_usize, 17]);

    let (original, reads) =
        read_frame_cache_anchor(&process, tstate, frame_offset, sequence_offset)
            .expect("read original anchor");
    process.set_value(0x1_020, [0x2_000_usize, 18]);
    let (changed, _) = read_frame_cache_anchor(&process, tstate, frame_offset, sequence_offset)
        .expect("read changed anchor");

    assert_eq!(reads, 1);
    assert_eq!(
        original,
        FrameCacheAnchor {
            frame: FrameAddr::new(0x2_000),
            sequence: 17,
        }
    );
    assert_eq!(
        changed,
        FrameCacheAnchor {
            frame: FrameAddr::new(0x2_000),
            sequence: 18,
        }
    );
}

#[test]
fn live_frame_cache_anchor_read_supports_split_offsets() {
    let process = MockProcess::new(1);
    let tstate = ThreadStateAddr::new(0x1_000);
    let frame_offset = StructOffset::new(0x20);
    let sequence_offset = StructOffset::new(0x80);
    process.set_value(0x1_020, 0x2_000_usize);
    process.set_value(0x1_080, 17_usize);

    let (anchor, reads) = read_frame_cache_anchor(&process, tstate, frame_offset, sequence_offset)
        .expect("read split anchor");

    assert_eq!(
        anchor,
        FrameCacheAnchor {
            frame: FrameAddr::new(0x2_000),
            sequence: 17,
        }
    );
    assert_eq!(reads, 2);
}

/// Create a test stack chunk with specified parameters
fn create_test_chunk(remote_addr: usize, size: usize) -> StackChunkInfo {
    let local_copy = vec![0u8; size];
    StackChunkInfo {
        remote_addr: RemoteAddress::new(remote_addr),
        size,
        local_copy,
    }
}

/// Create a chunk list with the specified chunks
fn create_chunk_list(chunks: Vec<StackChunkInfo>) -> StackChunkList {
    chunks
}

fn make_frame(file: &str, func: &str) -> FrameInfo {
    FrameInfo {
        file_name: file.into(),
        location: chronon_python_engine::LocationInfo::default(),
        func_name: func.into(),
        opcode: None,
        entry_frame: Default::default(),
        basename_start: u32::try_from(chronon_process::basename_start(file)).unwrap_or(u32::MAX),
    }
}

fn frame_with_entry(file: &str, func: &str, address: usize) -> FrameInfo {
    FrameInfo {
        entry_frame: chronon_python_engine::EntryFrameState::complete(addr(address)),
        ..make_frame(file, func)
    }
}

#[test]
fn refreshed_cached_top_keeps_its_group_entry_address() {
    let cached = std::rc::Rc::new(vec![frame_with_entry("test.py", "leaf", 0x1800)]);

    let refreshed = refresh_cached_top(cached, Some(make_frame("test.py", "leaf"))).into_vec();

    assert_eq!(refreshed, vec![frame_with_entry("test.py", "leaf", 0x1800)]);
}

#[test]
fn discarded_cached_top_group_drops_its_entry_address() {
    let cached = std::rc::Rc::new(vec![
        frame_with_entry("test.py", "leaf", 0x1800),
        frame_with_entry("test.py", "caller", 0x2800),
    ]);

    let retained = refresh_cached_top(cached, None).into_vec();

    assert_eq!(
        retained,
        vec![frame_with_entry("test.py", "caller", 0x2800)]
    );
}

#[test]
fn discarded_cached_top_frame_moves_its_group_entry_address() {
    let cached = std::rc::Rc::new(vec![
        frame_with_entry("test.py", "leaf", 0x1800),
        FrameInfo::synthetic("<import package>"),
        make_frame("test.py", "caller"),
    ]);

    let retained = refresh_cached_top(cached, None).into_vec();

    assert_eq!(
        retained,
        vec![
            FrameInfo::synthetic("<import package>"),
            frame_with_entry("test.py", "caller", 0x1800),
        ]
    );
}

#[test]
fn import_predicates_match_frozen_importlib() {
    let f = make_frame("<frozen importlib._bootstrap>", "_find_and_load_unlocked");
    assert!(is_find_and_load_unlocked(&f));
    assert!(is_in_frozen_importlib_bootstrap(&f));

    let other = make_frame("<frozen importlib._bootstrap>", "_handle_fromlist");
    assert!(!is_find_and_load_unlocked(&other));
    assert!(is_in_frozen_importlib_bootstrap(&other));

    let user = make_frame("/app/main.py", "main");
    assert!(!is_find_and_load_unlocked(&user));
    assert!(!is_in_frozen_importlib_bootstrap(&user));
}

#[test]
fn import_tracker_disabled_is_a_noop() {
    let mut tracker = ImportTracker::new(false);
    // Even with a queued name, a disabled tracker should never emit anything.
    tracker.pending_name = Some("foo".into());
    let mut info = Vec::new();
    let mut addrs = Vec::new();
    tracker.flush(64, &mut info, &mut addrs);
    assert!(info.is_empty());
    assert!(addrs.is_empty());
}

#[test]
fn import_tracker_flush_emits_synthetic_with_module_name() {
    let mut tracker = ImportTracker::new(true);
    tracker.pending_name = Some("foo.bar".into());

    let mut info = Vec::new();
    let mut addrs = Vec::new();
    tracker.flush(64, &mut info, &mut addrs);

    assert_eq!(info.len(), 1);
    assert_eq!(info[0].func_name.as_ref(), "<import foo.bar>");
    assert!(info[0].is_synthetic());
    assert_eq!(addrs, vec![FrameAddr::NULL]);

    // Pending should be cleared after a flush so a second call is a no-op.
    let info_len = info.len();
    tracker.flush(64, &mut info, &mut addrs);
    assert_eq!(info.len(), info_len);
}

#[test]
fn import_tracker_flush_respects_max_addrs() {
    let mut tracker = ImportTracker::new(true);
    tracker.pending_name = Some("os".into());

    let mut info = Vec::new();
    let mut addrs = vec![FrameAddr::new(0x1); 4];
    // addrs is already at the cap; info still grows but addrs must not.
    tracker.flush(4, &mut info, &mut addrs);
    assert_eq!(info.len(), 1);
    assert_eq!(addrs.len(), 4);
}

#[test]
fn test_find_frame_in_chunks_empty_list() {
    let chunks = create_chunk_list(vec![]);
    let result = find_frame_in_chunks(&chunks, addr(0x1000));
    assert!(result.is_none());
}

#[test]
fn test_find_frame_in_chunks_null_address() {
    let chunks = create_chunk_list(vec![create_test_chunk(0x1000, 4096)]);
    let result = find_frame_in_chunks(&chunks, FrameAddr::NULL);
    assert!(result.is_none());
}

#[test]
fn test_find_frame_in_chunks_found_in_single_chunk() {
    let chunk_addr = 0x1000;
    let chunk_size = 4096;
    let mut chunk = create_test_chunk(chunk_addr, chunk_size);

    // Put recognizable data in the data region
    chunk.local_copy[STACK_CHUNK_DATA_OFFSET + 100] = 0xAB;
    chunk.local_copy[STACK_CHUNK_DATA_OFFSET + 101] = 0xCD;

    let chunks = create_chunk_list(vec![chunk]);

    let frame_addr = addr(chunk_addr + STACK_CHUNK_DATA_OFFSET + 100);
    let result = find_frame_in_chunks(&chunks, frame_addr);

    assert!(result.is_some());
    let data = result.unwrap();
    assert_eq!(data[0], 0xAB);
    assert_eq!(data[1], 0xCD);
}

#[test]
fn test_find_frame_in_chunks_found_at_data_boundary() {
    let chunk_addr = 0x1000;
    let chunk_size = 4096;
    let mut chunk = create_test_chunk(chunk_addr, chunk_size);
    chunk.local_copy[STACK_CHUNK_DATA_OFFSET] = 0x42;

    let chunks = create_chunk_list(vec![chunk]);

    let frame_addr = addr(chunk_addr + STACK_CHUNK_DATA_OFFSET);
    let result = find_frame_in_chunks(&chunks, frame_addr);

    assert!(result.is_some());
    assert_eq!(result.unwrap()[0], 0x42);
}

#[test]
fn test_find_frame_in_chunks_found_in_second_chunk() {
    let chunk1 = create_test_chunk(0x1000, 4096);
    let mut chunk2 = create_test_chunk(0x5000, 4096);
    chunk2.local_copy[STACK_CHUNK_DATA_OFFSET + 50] = 0xEF;

    let stack_chunks = create_chunk_list(vec![chunk1, chunk2]);

    let frame_addr = addr(0x5000 + STACK_CHUNK_DATA_OFFSET + 50);
    let result = find_frame_in_chunks(&stack_chunks, frame_addr);

    assert!(result.is_some());
    assert_eq!(result.unwrap()[0], 0xEF);
}

#[test]
fn test_find_frame_in_chunks_before_chunk() {
    let chunks = create_chunk_list(vec![create_test_chunk(0x5000, 1024)]);
    let result = find_frame_in_chunks(&chunks, addr(0x4000));
    assert!(result.is_none());
}

#[test]
fn test_find_frame_in_chunks_after_chunk() {
    let chunks = create_chunk_list(vec![create_test_chunk(0x6000, 1024)]);
    let result = find_frame_in_chunks(&chunks, addr(0x6000 + 2000));
    assert!(result.is_none());
}

#[test]
fn test_find_frame_in_chunks_in_metadata_region() {
    let chunks = create_chunk_list(vec![create_test_chunk(0x7000, 1024)]);
    // Address in the metadata region (before STACK_CHUNK_DATA_OFFSET)
    let frame_addr = addr(0x7000 + 8);
    let result = find_frame_in_chunks(&chunks, frame_addr);
    assert!(result.is_none());
}

#[test]
fn test_find_frame_in_chunks_at_exact_chunk_end() {
    let chunk_addr = 0xc000;
    let chunk_size = 1024;
    let chunks = create_chunk_list(vec![create_test_chunk(chunk_addr, chunk_size)]);

    // Frame exactly at chunk end boundary (exclusive)
    let frame_addr = addr(chunk_addr + chunk_size);
    let result = find_frame_in_chunks(&chunks, frame_addr);
    assert!(result.is_none());
}

#[test]
fn test_find_frame_in_chunks_in_gap_between_chunks() {
    let chunk1 = create_test_chunk(0x1000, 1024);
    let chunk2 = create_test_chunk(0x3000, 1024);
    let stack_chunks = create_chunk_list(vec![chunk1, chunk2]);

    // Address in the gap between chunks
    let result = find_frame_in_chunks(&stack_chunks, addr(0x2000));
    assert!(result.is_none());
}

#[test]
fn test_find_frame_in_chunks_last_byte() {
    let chunk_addr = 0x4000;
    let chunk_size = 1024;
    let mut chunk = create_test_chunk(chunk_addr, chunk_size);
    chunk.local_copy[chunk_size - 1] = 0xFF;

    let chunks = create_chunk_list(vec![chunk]);

    // Frame at the very last valid byte
    let frame_addr = addr(chunk_addr + chunk_size - 1);
    let result = find_frame_in_chunks(&chunks, frame_addr);

    assert!(result.is_some());
    let slice = result.unwrap();
    assert_eq!(slice.len(), 1);
    assert_eq!(slice[0], 0xFF);
}

#[test]
fn test_frame_chain_termination_incomplete() {
    let term = FrameChainTermination::IncompleteWalk {
        expected_base: addr(0x9000),
        got: addr(0x1000),
    };

    assert!(!matches!(
        term,
        FrameChainTermination::StoppedAtCachedFrame { .. }
    ));
    assert!(term.is_incomplete());
    assert!(term.seal(Vec::new(), Vec::new()).is_none());
    assert!(FrameChainTermination::FullyWalked
        .seal(Vec::new(), Vec::new())
        .is_some());
}

#[test]
fn test_find_frame_malformed_chunk_size() {
    // Chunk with size smaller than STACK_CHUNK_DATA_OFFSET
    // This is malformed - should be skipped
    let chunk = StackChunkInfo {
        remote_addr: RemoteAddress::new(0x8000),
        size: STACK_CHUNK_DATA_OFFSET - 1, // Smaller than header
        local_copy: vec![0u8; STACK_CHUNK_DATA_OFFSET - 1],
    };

    let chunks = create_chunk_list(vec![chunk]);

    // Any address in this malformed chunk should not be found
    let result = find_frame_in_chunks(&chunks, addr(0x8000 + STACK_CHUNK_DATA_OFFSET));
    assert!(result.is_none());
}

#[test]
fn test_find_frame_multiple_chunks_last() {
    // Create multiple chunks and find frame in the last one
    let chunk1 = create_test_chunk(0x1000, 1024);
    let chunk2 = create_test_chunk(0x3000, 1024);
    let mut chunk3 = create_test_chunk(0x5000, 1024);
    chunk3.local_copy[STACK_CHUNK_DATA_OFFSET + 10] = 0x99;

    let stack_chunks = create_chunk_list(vec![chunk1, chunk2, chunk3]);

    let frame_addr = addr(0x5000 + STACK_CHUNK_DATA_OFFSET + 10);
    let result = find_frame_in_chunks(&stack_chunks, frame_addr);

    assert!(result.is_some());
    assert_eq!(result.unwrap()[0], 0x99);
}

#[test]
fn test_find_frame_first_byte_of_data() {
    // Test finding the very first valid byte of data region
    let chunk_addr = 0xa000;
    let chunk_size = 2048;
    let mut chunk = create_test_chunk(chunk_addr, chunk_size);
    chunk.local_copy[STACK_CHUNK_DATA_OFFSET] = 0x11;

    let chunks = create_chunk_list(vec![chunk]);

    let frame_addr = addr(chunk_addr + STACK_CHUNK_DATA_OFFSET);
    let result = find_frame_in_chunks(&chunks, frame_addr);

    assert!(result.is_some());
    assert_eq!(result.unwrap()[0], 0x11);
}

#[test]
fn test_find_frame_chunk_size_equals_header() {
    // Chunk size exactly equals STACK_CHUNK_DATA_OFFSET (zero payload)
    let chunk = StackChunkInfo {
        remote_addr: RemoteAddress::new(0xb000),
        size: STACK_CHUNK_DATA_OFFSET,
        local_copy: vec![0u8; STACK_CHUNK_DATA_OFFSET],
    };

    let chunks = create_chunk_list(vec![chunk]);

    // No valid data region, so any lookup should fail
    let result = find_frame_in_chunks(&chunks, addr(0xb000 + STACK_CHUNK_DATA_OFFSET));
    assert!(result.is_none());
}

#[test]
fn test_find_frame_large_offset_within_chunk() {
    // Test with large offset near end of chunk
    let chunk_addr = 0xd000;
    let chunk_size = 8192;
    let mut chunk = create_test_chunk(chunk_addr, chunk_size);

    // Put data near the end
    let offset = chunk_size - 10;
    chunk.local_copy[offset] = 0x77;

    let chunks = create_chunk_list(vec![chunk]);

    let frame_addr = addr(chunk_addr + offset);
    let result = find_frame_in_chunks(&chunks, frame_addr);

    assert!(result.is_some());
    let slice = result.unwrap();
    assert_eq!(slice[0], 0x77);
    assert_eq!(slice.len(), 10); // Should have 10 bytes remaining
}

#[test]
fn test_validate_frame_result_reports_the_offending_owner_byte() {
    let code = CodeObjectAddr::new(0x1000);

    for (code_object, owner, expected) in [
        (code, FRAME_OWNED_BY_THREAD, Ok(())),
        (code, FRAME_OWNED_BY_GENERATOR, Ok(())),
        (
            code,
            FRAME_OWNED_BY_INTERPRETER,
            Err(FrameSkipReason::InterpreterOwned),
        ),
        (
            code,
            FRAME_OWNED_BY_FRAME_OBJECT,
            Err(FrameSkipReason::FrameObjectOwned),
        ),
        (code, 0x7f, Err(FrameSkipReason::GarbageOwner(0x7f))),
        (code, 0xff, Err(FrameSkipReason::GarbageOwner(0xff))),
        (
            CodeObjectAddr::NULL,
            FRAME_OWNED_BY_THREAD,
            Err(FrameSkipReason::NullCodeObject),
        ),
        // A null code object outranks a bad owner, so this row fails if the
        // checks are ever reordered.
        (
            CodeObjectAddr::NULL,
            0x7f,
            Err(FrameSkipReason::NullCodeObject),
        ),
    ] {
        assert_eq!(
            validate_frame_result(code_object, owner),
            expected,
            "owner {owner:#x}"
        );
    }
}
