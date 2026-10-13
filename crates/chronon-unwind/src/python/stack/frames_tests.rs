use super::*;
use chronon_process::RemoteAddress;
use chronon_python_engine::offsets::STACK_CHUNK_DATA_OFFSET;
use chronon_python_engine::{StackChunkInfo, StackChunkList};

fn addr(val: usize) -> FrameAddr {
    FrameAddr::new(val)
}

#[test]
fn base_frame_skips_reads_but_preserves_gc_and_entry_frames() {
    use chronon_python_engine::EntryFrameState;

    let base = addr(0x4000);
    for gc in [false, true] {
        for gc_frame in [FrameAddr::NULL, base] {
            let offsets = chronon_python_engine::offsets::test_support::debug_offsets();
            let mock = chronon_test_support::MockProcess::new(1);
            let emit_gc = gc && gc_frame == base;
            if emit_gc {
                // A null-code sentinel is enough to emit the GC marker.
                mock.set_memory(
                    base.as_usize(),
                    &[0; chronon_python_engine::constants::SIZEOF_INTERP_FRAME],
                );
            }
            // Otherwise leave the sentinel unmapped: any read must fail.
            let mut unwinder =
                crate::unwinder::RemoteUnwinder::new_for_test(mock, offsets).unwrap();
            unwinder.state.python_config.gc = gc;
            unwinder.state.collect_stats = true;
            let ctx = FrameWalkContext {
                track_entry_frames: true,
                initial_frame: base,
                base_frame: base,
                gc_frame,
                thread_id: NativeThreadId::try_from(1u64).unwrap(),
            };
            let mut walker =
                chain::FrameWalker::new(&mut unwinder.state, ctx, ThreadStateAddr::NULL, None);
            let mut frame = make_frame("test.py", "outer");
            frame.entry_frame = EntryFrameState::PENDING;
            walker.buffer.frames.push(frame);
            walker.current_group_start = Some(0);

            let outcome = walker.continue_from(base, addr(0x3000)).unwrap();
            assert!(matches!(outcome, chain::WalkOutcome::ReachedStackBase));
            assert_eq!(walker.state.stats.memory_reads, u64::from(emit_gc));
            assert_eq!(walker.buffer.walked_frames, 1);
            assert_eq!(walker.buffer.frames.len(), 1 + usize::from(emit_gc));
            if emit_gc {
                assert_eq!(walker.buffer.frames[1].func_name.as_ref(), "<GC>");
            } else {
                assert_eq!(
                    walker.buffer.frames[0].entry_frame,
                    EntryFrameState::complete(base)
                );
            }
        }
    }
}

#[test]
fn reused_chunk_buffers_refresh_contents_and_hide_failed_reads() {
    use chronon_python_engine::offsets::{
        PY_DATA_STACK_CHUNK_SIZE, STACK_CHUNK_PREVIOUS_OFFSET, STACK_CHUNK_SIZE_OFFSET,
    };
    let offsets = chronon_python_engine::offsets::test_support::debug_offsets();
    let mock = chronon_test_support::MockProcess::new(1);
    let tstate = ThreadStateAddr::new(0x1000);
    mock.set_value(
        0x1000 + offsets.thread_state.datastack_chunk.as_usize(),
        0x8000_usize,
    );
    let mut bytes = vec![0; PY_DATA_STACK_CHUNK_SIZE];
    bytes[STACK_CHUNK_SIZE_OFFSET..STACK_CHUNK_SIZE_OFFSET + 8]
        .copy_from_slice(&PY_DATA_STACK_CHUNK_SIZE.to_ne_bytes());
    mock.set_memory(0x8000, &bytes);
    let mut unwinder = crate::unwinder::RemoteUnwinder::new_for_test(mock, offsets).unwrap();
    let state = &mut unwinder.state;
    let mut output = Vec::new();
    chunks::copy_stack_chunks(state, tstate, &mut output).unwrap();
    let buffer = output[0].local_copy.as_ptr();
    state.stack_chunk_scratch = std::mem::take(&mut output);

    // A corrupt new observation must not leave the old valid snapshot usable.
    bytes[STACK_CHUNK_PREVIOUS_OFFSET..STACK_CHUNK_PREVIOUS_OFFSET + 8]
        .copy_from_slice(&0x8000_usize.to_ne_bytes());
    state.handle.set_memory(0x8000, &bytes);
    assert!(chunks::copy_stack_chunks(state, tstate, &mut output).is_err());
    assert!(output.is_empty());

    bytes[STACK_CHUNK_PREVIOUS_OFFSET..STACK_CHUNK_PREVIOUS_OFFSET + 8].fill(0);
    bytes[STACK_CHUNK_DATA_OFFSET] = 42;
    state.handle.set_memory(0x8000, &bytes);
    chunks::copy_stack_chunks(state, tstate, &mut output).unwrap();
    assert_eq!(output[0].local_copy.as_ptr(), buffer);
    assert_eq!(output[0].local_copy[STACK_CHUNK_DATA_OFFSET], 42);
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
    let mut buffer = crate::cache::FrameWalkBuffer::default();
    tracker.flush(&mut buffer);
    assert!(buffer.frames.is_empty());
}

#[test]
fn import_tracker_flush_emits_synthetic_with_module_name() {
    let mut tracker = ImportTracker::new(true);
    tracker.pending_name = Some("foo.bar".into());

    let mut buffer = crate::cache::FrameWalkBuffer::with_link_capacity(1);
    tracker.flush(&mut buffer);

    assert_eq!(buffer.frames.len(), 1);
    assert_eq!(buffer.frames[0].func_name.as_ref(), "<import foo.bar>");
    assert!(buffer.frames[0].is_synthetic());

    // Pending should be cleared after a flush so a second call is a no-op.
    let frame_count = buffer.frames.len();
    tracker.flush(&mut buffer);
    assert_eq!(buffer.frames.len(), frame_count);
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

#[test]
fn returned_top_cannot_publish_a_stack_from_a_newer_chunk() {
    use crate::cache::{FrameBookmark, PythonCaches};
    use crate::python::stack::bookmark::BookmarkOffsets;
    use chronon_process::{ProcessMemory, StructOffset};
    use chronon_python_engine::intern::CodeMeta;
    use chronon_python_engine::offsets::{PY_DATA_STACK_CHUNK_SIZE, STACK_CHUNK_SIZE_OFFSET};
    use chronon_test_support::MockProcess;
    use std::cell::Cell;

    const TSTATE: usize = 0x1000;
    const CHUNK: usize = 0x3000;
    const LEAF: usize = 0x3100;
    const MIDDLE: usize = 0x3200;
    const OUTER: usize = 0x3300;
    const NEW_LEAF: usize = 0x3400;
    const BOOKMARK: usize = 40;
    const SEQUENCE: usize = 48;

    struct ReturningFrame {
        memory: MockProcess,
        return_on_chunk_read: Cell<bool>,
    }
    impl ProcessMemory for ReturningFrame {
        fn read(&self, addr: RemoteAddress, buf: &mut [u8]) -> chronon_process::Result<()> {
            if addr.as_usize() == CHUNK && self.return_on_chunk_read.replace(false) {
                // Model the captured leaf and its caller returning: the bookmark
                // advances twice. A later call has a different top; the retired
                // leaf slot can retain its code but lose its caller link.
                self.memory
                    .write(RemoteAddress::new(NEW_LEAF + 8), &0usize.to_ne_bytes())?;
                self.memory
                    .set_value(TSTATE, [LEAF, 0, 42, CHUNK, 0x2000, OUTER, 10]);
            }
            self.memory.read(addr, buf)
        }
        fn write(&self, addr: RemoteAddress, data: &[u8]) -> chronon_process::Result<()> {
            self.memory.write(addr, data)
        }
        fn pid(&self) -> chronon_process::Pid {
            self.memory.pid()
        }
        #[cfg(target_os = "macos")]
        fn task(&self) -> mach2::mach_types::task_t {
            0
        }
    }

    let mut offsets = chronon_python_engine::offsets::test_support::thread_debug_offsets();
    offsets.thread_state.last_profiled_frame = Some(StructOffset::new(BOOKMARK));
    offsets.thread_state.last_profiled_frame_seq = Some(StructOffset::new(SEQUENCE));
    let memory = MockProcess::new(1);
    memory.set_value(TSTATE, [LEAF, 0, 42, CHUNK, 0x2000, 0, 7]);
    let mut chunk = vec![0; PY_DATA_STACK_CHUNK_SIZE];
    chunk[STACK_CHUNK_SIZE_OFFSET..STACK_CHUNK_SIZE_OFFSET + 8]
        .copy_from_slice(&PY_DATA_STACK_CHUNK_SIZE.to_ne_bytes());
    for (frame, code, caller) in [
        (LEAF, 0x8000usize, MIDDLE),
        (MIDDLE, 0x9000, OUTER),
        (OUTER, 0xa000, 0),
        (NEW_LEAF, 0x8000, MIDDLE),
    ] {
        let index = frame - CHUNK;
        chunk[index..index + 8].copy_from_slice(&code.to_ne_bytes());
        chunk[index + 8..index + 16].copy_from_slice(&caller.to_ne_bytes());
    }
    memory.set_memory(CHUNK, &chunk);
    let mut unwinder = crate::unwinder::RemoteUnwinder::new_for_test(
        ReturningFrame {
            memory,
            return_on_chunk_read: Cell::new(false),
        },
        offsets,
    )
    .unwrap();
    let state = &mut unwinder.state;
    state.caches = PythonCaches::new(state.runtime, Some(Default::default()));
    let (interner, code_table) = state.caches.intern_state_mut();
    for (code, name) in [(0x8000, "leaf"), (0x9000, "middle"), (0xa000, "outer")] {
        let meta = CodeMeta {
            func_name: interner.intern(name).unwrap(),
            file_name: interner.intern("race.py").unwrap(),
            basename_start: 0,
            first_lineno: 1,
            linetable: [].into(),
            addr_code_adaptive: RemoteAddress::new(0),
        };
        code_table.insert(CodeObjectAddr::new(code), meta).unwrap();
    }
    let collect = |state: &mut crate::unwinder::RemoteUnwinderState<ReturningFrame>| {
        let snapshot: [usize; 7] = state.handle.read_value(RemoteAddress::new(TSTATE)).unwrap();
        collect_frames(
            state,
            FrameWalkContext {
                track_entry_frames: false,
                initial_frame: addr(snapshot[0]),
                base_frame: FrameAddr::NULL,
                gc_frame: FrameAddr::NULL,
                thread_id: NativeThreadId::try_from(42u64).unwrap(),
            },
            ThreadStateAddr::new(TSTATE),
            None,
            Some(FrameReuseInput {
                offsets: BookmarkOffsets {
                    frame: StructOffset::new(BOOKMARK),
                    sequence: StructOffset::new(SEQUENCE),
                },
                bookmark: FrameBookmark {
                    frame: addr(snapshot[5]),
                    sequence: snapshot[6],
                },
            }),
        )
    };
    let names = |result: CollectedFrames| {
        let CollectedFrames::Complete(frames) = result else {
            panic!("unexpected incomplete stack")
        };
        frames
            .iter()
            .map(|f| f.func_name.to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(names(collect(state).unwrap()), ["leaf", "middle", "outer"]);
    // LEAF returns, moving the cached anchor to MIDDLE. A new leaf call
    // starts before the next thread snapshot. Its top differs from the anchor.
    state
        .handle
        .memory
        .set_value(TSTATE, [NEW_LEAF, 0, 42, CHUNK, 0x2000, MIDDLE, 8]);
    state.handle.return_on_chunk_read.set(true);
    let raced = collect(state);
    match raced {
        Ok(frames) => panic!("published frames from a returned top: {:?}", names(frames)),
        Err(error) => assert!(
            chronon_process::error_chain(&error).any(|source| {
                matches!(
                    source.downcast_ref::<FrameStructureError>(),
                    Some(FrameStructureError::ChangedDuringRead)
                )
            }),
            "unexpected read failure: {error}"
        ),
    }
    assert!(!state.handle.return_on_chunk_read.get());
    assert_eq!(
        state
            .handle
            .read_value::<usize>(RemoteAddress::new(TSTATE + BOOKMARK))
            .unwrap(),
        0
    );
    assert_eq!(names(collect(state).unwrap()), ["leaf", "middle", "outer"]);
}
