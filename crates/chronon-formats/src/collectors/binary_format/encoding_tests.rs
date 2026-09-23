use super::*;

fn tid(value: u64) -> NativeThreadId {
    NativeThreadId::try_from(value).expect("nonzero test thread ID")
}

fn pid(value: u32) -> ProfileProcessId {
    ProfileProcessId::from_wire(value).expect("valid test process ID")
}
use rustc_hash::FxHashMap;

fn thread_key(thread_id: u64) -> ThreadKey {
    ThreadKey::from_wire(1, thread_id)
}

fn decode_sample_into<S: BuildHasher>(
    cursor: &mut ReadCursor,
    start_timestamp: u64,
    thread_states: &mut HashMap<ThreadKey, ThreadDecoderState, S>,
    needs_swap: bool,
    out: &mut Vec<DecodedSample>,
) -> Result<()> {
    decode_sample_record_into_keyed(cursor, start_timestamp, thread_states, needs_swap, out)
        .map(|_| ())
}

#[test]
fn status_wire_bits_and_unknown_bit_truncation() {
    for (status, byte) in [
        (ThreadStatus::HAS_GIL, 0x01),
        (ThreadStatus::ON_CPU, 0x02),
        (ThreadStatus::UNKNOWN, 0x04),
        (ThreadStatus::GIL_REQUESTED, 0x08),
        (ThreadStatus::HAS_EXCEPTION, 0x10),
        (ThreadStatus::IN_GC, 0x20),
    ] {
        assert_eq!(status.bits(), byte);
    }
    assert_eq!(ThreadStatus::all().bits(), 0x3f);

    for byte in 0..=u8::MAX {
        let status = ThreadStatus::from_bits_retain(u32::from(byte) | (1 << 31));
        let mut encoded = Vec::new();
        let mut encoder = ThreadEncoderState::default();
        encode_sample(&mut encoded, tid(1), pid(1), 7, status, &[42], &mut encoder).unwrap();
        assert_eq!(
            encoded,
            [1, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 7, byte, 1, 42]
        );
        let repeat_start = encoded.len();
        encode_sample(&mut encoded, tid(1), pid(1), 3, status, &[42], &mut encoder).unwrap();
        flush_rle(&mut encoded, tid(1), pid(1), &mut encoder).unwrap();
        assert_eq!(
            encoded[repeat_start..],
            [1, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 3, byte]
        );

        let mut cursor = ReadCursor::new(&encoded);
        let mut states = HashMap::new();
        let mut samples = Vec::new();
        for timestamp in [7, 10] {
            decode_sample_into(&mut cursor, 0, &mut states, false, &mut samples).unwrap();
            assert_eq!(samples.len(), 1);
            assert_eq!(samples[0].timestamp_us, timestamp);
            assert_eq!(samples[0].status.bits(), u32::from(byte & 0x3f));
        }
        assert_eq!(cursor.pos(), encoded.len());
    }
}

#[test]
fn test_choose_encoding_empty_prev() {
    assert_eq!(
        choose_encoding_choice(&[], &[1, 2, 3]),
        EncodingChoice::Full
    );
}

#[test]
fn test_choose_encoding_identical() {
    assert_eq!(
        choose_encoding_choice(&[1, 2, 3], &[1, 2, 3]),
        EncodingChoice::Repeat
    );
}

#[test]
fn test_choose_encoding_no_shared() {
    assert_eq!(
        choose_encoding_choice(&[1, 2, 3], &[4, 5, 6]),
        EncodingChoice::Full
    );
}

#[test]
fn test_choose_encoding_suffix() {
    // Previous: [1, 2, 3] (root-to-leaf)
    // Current:  [4, 5, 2, 3] (prepends 4, 5, keeps the suffix 2, 3)
    assert_eq!(
        choose_encoding_choice(&[1, 2, 3], &[4, 5, 2, 3]),
        EncodingChoice::PopPush { pop: 1, shared: 2 }
    );
}

#[test]
fn test_choose_encoding_pure_suffix() {
    // Previous: [1, 2] (root-to-leaf)
    // Current:  [3, 1, 2] (prepends 3, keeps 1, 2)
    assert_eq!(
        choose_encoding_choice(&[1, 2], &[3, 1, 2]),
        EncodingChoice::Suffix { shared: 2 }
    );
}

#[test]
fn test_record_prefix_cross_endian() {
    let mut buf = Vec::new();
    buf.extend_from_slice(&0x0102_0304_0506_0708u64.to_be_bytes());
    buf.extend_from_slice(&0x1112_1314u32.to_be_bytes());
    buf.push(StackEncoding::PopPush.as_byte());

    let mut cursor = ReadCursor::new(&buf);
    assert_eq!(
        RecordPrefix::decode(&mut cursor, true).unwrap(),
        RecordPrefix {
            thread_id: tid(0x0102_0304_0506_0708),
            process_id: pid(0x1112_1314),
            encoding: StackEncoding::PopPush,
        }
    );
    assert_eq!(cursor.pos(), RECORD_PREFIX_SIZE);
}

#[test]
fn record_prefix_rejects_invalid_identities() {
    for (thread_id, process_id, expected) in [
        (0_u64, 1_u32, Error::InvalidThreadId { value: 0 }),
        (1, 0, Error::InvalidProcessId { value: 0 }),
        (
            1,
            i32::MAX as u32 + 1,
            Error::InvalidProcessId {
                value: i64::from(i32::MAX) + 1,
            },
        ),
    ] {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&thread_id.to_le_bytes());
        bytes.extend_from_slice(&process_id.to_le_bytes());
        bytes.push(StackEncoding::Full.as_byte());

        let error = RecordPrefix::decode(&mut ReadCursor::new(&bytes), false)
            .expect_err("invalid identity must fail decoding");
        assert_eq!(error.to_string(), expected.to_string());
    }
}

#[test]
fn test_full_roundtrip() {
    let frames = vec![1, 2, 3];
    let mut buf = Vec::new();
    encode_full(&mut buf, 123, 1, 1000, ThreadStatus::HAS_GIL, &frames).unwrap();

    let mut cursor = ReadCursor::new(&buf);
    let mut states = FxHashMap::default();
    let samples = decode_sample(&mut cursor, 0, &mut states, false).unwrap();

    assert_eq!(samples.len(), 1);
    assert_eq!(
        samples[0],
        DecodedSample {
            thread_id: tid(123),
            process_id: pid(1),
            timestamp_us: 1000,
            status: ThreadStatus::HAS_GIL,
        }
    );
    assert_eq!(states[&thread_key(123)].current_stack, &[1, 2, 3]);
}

#[test]
fn test_repeat_roundtrip() {
    let mut buf = Vec::new();
    let mut state = ThreadEncoderState {
        prev_stack: vec![1, 2, 3],
        ..Default::default()
    };

    // First sample (FULL)
    encode_full(
        &mut buf,
        123,
        1,
        1000,
        ThreadStatus::HAS_GIL,
        &state.prev_stack,
    )
    .unwrap();

    // Repeated samples (RLE)
    state.pending_rle.push((100, ThreadStatus::ON_CPU));
    state.pending_rle.push((100, ThreadStatus::ON_CPU));
    state.pending_rle.push((100, ThreadStatus::HAS_GIL));
    flush_rle(&mut buf, tid(123), pid(1), &mut state).unwrap();

    let mut cursor = ReadCursor::new(&buf);
    let mut states = FxHashMap::default();

    // First sample
    let samples1 = decode_sample(&mut cursor, 0, &mut states, false).unwrap();
    assert_eq!(samples1.len(), 1);
    assert_eq!(
        samples1[0],
        DecodedSample {
            thread_id: tid(123),
            process_id: pid(1),
            timestamp_us: 1000,
            status: ThreadStatus::HAS_GIL,
        }
    );
    assert_eq!(states[&thread_key(123)].current_stack, &[1, 2, 3]);

    // RLE samples - timestamps accumulate: 1000 + 100, 1100 + 100, 1200 + 100
    let samples2 = decode_sample(&mut cursor, 0, &mut states, false).unwrap();
    assert_eq!(samples2.len(), 3);
    assert_eq!(
        samples2[0],
        DecodedSample {
            thread_id: tid(123),
            process_id: pid(1),
            timestamp_us: 1100,
            status: ThreadStatus::ON_CPU,
        }
    );
    assert_eq!(
        samples2[1],
        DecodedSample {
            thread_id: tid(123),
            process_id: pid(1),
            timestamp_us: 1200,
            status: ThreadStatus::ON_CPU,
        }
    );
    assert_eq!(
        samples2[2],
        DecodedSample {
            thread_id: tid(123),
            process_id: pid(1),
            timestamp_us: 1300,
            status: ThreadStatus::HAS_GIL,
        }
    );
    // All REPEAT samples share the same stack (unchanged in current_stack).
    assert_eq!(states[&thread_key(123)].current_stack, &[1, 2, 3]);
}

#[test]
fn test_suffix_roundtrip() {
    // Test SUFFIX encoding: new frames at top, shared frames from bottom
    let mut buf = Vec::new();

    // First sample: [1, 2, 3] (full stack)
    encode_full(&mut buf, 100, 1, 1000, ThreadStatus::empty(), &[1, 2, 3]).unwrap();

    // Second sample: [4, 5, 2, 3] - keeps 2,3 at bottom, adds 4,5 at top
    // This should use SUFFIX encoding (shared=2, new=[4, 5])
    encode_suffix(&mut buf, 100, 1, 500, ThreadStatus::HAS_GIL, 2, &[4, 5]).unwrap();

    let mut cursor = ReadCursor::new(&buf);
    let mut states = FxHashMap::default();

    let s1 = decode_sample(&mut cursor, 0, &mut states, false).unwrap();
    assert_eq!(s1.len(), 1);
    assert_eq!(
        s1[0],
        DecodedSample {
            thread_id: tid(100),
            process_id: pid(1),
            timestamp_us: 1000,
            status: ThreadStatus::empty(),
        }
    );
    assert_eq!(states[&thread_key(100)].current_stack, &[1, 2, 3]);

    let s2 = decode_sample(&mut cursor, 0, &mut states, false).unwrap();
    assert_eq!(s2.len(), 1);
    assert_eq!(
        s2[0],
        DecodedSample {
            thread_id: tid(100),
            process_id: pid(1),
            timestamp_us: 1500,
            status: ThreadStatus::HAS_GIL,
        }
    );
    assert_eq!(states[&thread_key(100)].current_stack, &[4, 5, 2, 3]);
}

#[test]
fn test_pop_push_roundtrip() {
    // Test POP_PUSH encoding: remove frames from the front, prepend new frames
    let mut buf = Vec::new();

    // First sample: [1, 2, 3, 4] (root-to-leaf)
    encode_full(&mut buf, 200, 1, 2000, ThreadStatus::empty(), &[1, 2, 3, 4]).unwrap();

    // Second sample: [5, 6, 3, 4] - removes 1,2 from the front, prepends 5,6
    // pop_count=2, new_frames=[5, 6], shared via bottom
    encode_pop_push(&mut buf, 200, 1, 300, ThreadStatus::ON_CPU, 2, &[5, 6]).unwrap();

    let mut cursor = ReadCursor::new(&buf);
    let mut states = FxHashMap::default();

    let s1 = decode_sample(&mut cursor, 0, &mut states, false).unwrap();
    assert_eq!(s1.len(), 1);
    assert_eq!(
        s1[0],
        DecodedSample {
            thread_id: tid(200),
            process_id: pid(1),
            timestamp_us: 2000,
            status: ThreadStatus::empty(),
        }
    );
    assert_eq!(states[&thread_key(200)].current_stack, &[1, 2, 3, 4]);

    let s2 = decode_sample(&mut cursor, 0, &mut states, false).unwrap();
    assert_eq!(s2.len(), 1);
    assert_eq!(
        s2[0],
        DecodedSample {
            thread_id: tid(200),
            process_id: pid(1),
            timestamp_us: 2300,
            status: ThreadStatus::ON_CPU,
        }
    );
    assert_eq!(states[&thread_key(200)].current_stack, &[5, 6, 3, 4]);
}

#[test]
fn test_encode_sample_chooses_optimal_encoding() {
    // Test that encode_sample correctly picks encodings based on stack changes
    let mut buf = Vec::new();
    let mut state = ThreadEncoderState::default();

    // First sample -> FULL (empty prev)
    encode_sample(
        &mut buf,
        tid(1),
        pid(1),
        100,
        ThreadStatus::empty(),
        &[10, 20, 30],
        &mut state,
    )
    .unwrap();
    assert_eq!(state.prev_stack, vec![10, 20, 30]);

    // Identical -> REPEAT (buffered)
    encode_sample(
        &mut buf,
        tid(1),
        pid(1),
        100,
        ThreadStatus::empty(),
        &[10, 20, 30],
        &mut state,
    )
    .unwrap();
    assert_eq!(state.pending_rle.len(), 1);

    // Another identical -> REPEAT (buffered)
    encode_sample(
        &mut buf,
        tid(1),
        pid(1),
        100,
        ThreadStatus::empty(),
        &[10, 20, 30],
        &mut state,
    )
    .unwrap();
    assert_eq!(state.pending_rle.len(), 2);

    // Different stack -> flushes RLE, then encodes new
    encode_sample(
        &mut buf,
        tid(1),
        pid(1),
        100,
        ThreadStatus::empty(),
        &[40, 50, 60],
        &mut state,
    )
    .unwrap();
    assert!(state.pending_rle.is_empty()); // Flushed
    assert_eq!(state.prev_stack, vec![40, 50, 60]);
}

#[test]
fn test_decode_empty_stack() {
    let mut buf = Vec::new();
    encode_full(&mut buf, 1, 1, 100, ThreadStatus::empty(), &[]).unwrap();

    let mut cursor = ReadCursor::new(&buf);
    let mut states = FxHashMap::default();
    let samples = decode_sample(&mut cursor, 0, &mut states, false).unwrap();

    assert_eq!(samples.len(), 1);
    assert_eq!(
        samples[0],
        DecodedSample {
            thread_id: tid(1),
            process_id: pid(1),
            timestamp_us: 100,
            status: ThreadStatus::empty(),
        }
    );
    assert!(states[&thread_key(1)].current_stack.is_empty());
}

#[test]
fn rejects_timestamp_overflow() {
    let mut buf = Vec::new();
    encode_full(&mut buf, 1, 1, u64::MAX, ThreadStatus::empty(), &[99]).unwrap();
    let mut cursor = ReadCursor::new(&buf);
    let mut states = FxHashMap::default();

    let error = decode_sample(&mut cursor, 1, &mut states, false).unwrap_err();

    assert!(matches!(error, Error::IntegerOverflow("sample timestamp")));
    assert_eq!(cursor.pos(), 0);
    assert_eq!(states[&thread_key(1)].prev_timestamp, 1);
    assert!(states[&thread_key(1)].current_stack.is_empty());
}

#[test]
fn test_decode_large_frame_indices() {
    // Test with frame indices that require multi-byte varint
    let mut buf = Vec::new();
    let frames = vec![1000, 50000, 1_000_000];
    encode_full(&mut buf, 1, 1, 100, ThreadStatus::empty(), &frames).unwrap();

    let mut cursor = ReadCursor::new(&buf);
    let mut states = FxHashMap::default();
    let samples = decode_sample(&mut cursor, 0, &mut states, false).unwrap();

    assert_eq!(samples.len(), 1);
    assert_eq!(
        samples[0],
        DecodedSample {
            thread_id: tid(1),
            process_id: pid(1),
            timestamp_us: 100,
            status: ThreadStatus::empty(),
        }
    );
    assert_eq!(
        states[&thread_key(1)].current_stack,
        &[1000, 50000, 1_000_000]
    );
}

#[test]
fn test_multiple_threads_independent_state() {
    let mut buf = Vec::new();

    encode_full(&mut buf, 1, 1, 100, ThreadStatus::empty(), &[1, 2]).unwrap();
    encode_full(&mut buf, 2, 1, 200, ThreadStatus::HAS_GIL, &[3, 4, 5]).unwrap();
    encode_full(&mut buf, 1, 1, 150, ThreadStatus::ON_CPU, &[6, 7]).unwrap();

    let mut cursor = ReadCursor::new(&buf);
    let mut states = FxHashMap::default();

    let s1 = decode_sample(&mut cursor, 0, &mut states, false).unwrap();
    assert_eq!(s1.len(), 1);
    assert_eq!(
        s1[0],
        DecodedSample {
            thread_id: tid(1),
            process_id: pid(1),
            timestamp_us: 100,
            status: ThreadStatus::empty(),
        }
    );
    assert_eq!(states[&thread_key(1)].current_stack, &[1, 2]);

    let s2 = decode_sample(&mut cursor, 0, &mut states, false).unwrap();
    assert_eq!(s2.len(), 1);
    assert_eq!(
        s2[0],
        DecodedSample {
            thread_id: tid(2),
            process_id: pid(1),
            timestamp_us: 200,
            status: ThreadStatus::HAS_GIL,
        }
    );
    assert_eq!(states[&thread_key(2)].current_stack, &[3, 4, 5]);

    let s3 = decode_sample(&mut cursor, 0, &mut states, false).unwrap();
    assert_eq!(s3.len(), 1);
    assert_eq!(
        s3[0],
        DecodedSample {
            thread_id: tid(1),
            process_id: pid(1),
            timestamp_us: 250,
            status: ThreadStatus::ON_CPU,
        }
    );
    assert_eq!(states[&thread_key(1)].current_stack, &[6, 7]);
}

#[test]
fn test_suffix_error_on_invalid_shared_count() {
    // Create a SUFFIX record with shared_count > previous stack depth
    let mut buf = Vec::new();

    // First sample with 2 frames
    encode_full(&mut buf, 1, 1, 100, ThreadStatus::empty(), &[1, 2]).unwrap();

    // Manually craft invalid SUFFIX with shared_count=5 (exceeds stack depth of 2)
    buf.extend_from_slice(&1u64.to_le_bytes()); // thread_id
    buf.extend_from_slice(&0u32.to_le_bytes()); // process_id
    buf.push(StackEncoding::Suffix.as_byte());
    super::varint::write_u64(&mut buf, 50); // delta
    buf.push(0); // status
    super::varint::write_u32(&mut buf, 5); // shared_count (invalid!)
    super::varint::write_u32(&mut buf, 1); // new_count
    super::varint::write_u32(&mut buf, 99); // new frame

    let mut cursor = ReadCursor::new(&buf);
    let mut states = FxHashMap::default();

    // First sample should succeed
    let _ = decode_sample(&mut cursor, 0, &mut states, false).unwrap();

    // Second sample should fail
    let result = decode_sample(&mut cursor, 0, &mut states, false);
    assert!(result.is_err());
}

#[test]
fn test_pop_push_error_on_invalid_pop_count() {
    let mut buf = Vec::new();

    // First sample with 2 frames
    encode_full(&mut buf, 1, 1, 100, ThreadStatus::empty(), &[1, 2]).unwrap();

    // Manually craft invalid POP_PUSH with pop_count=5 (exceeds stack depth of 2)
    buf.extend_from_slice(&1u64.to_le_bytes()); // thread_id
    buf.extend_from_slice(&0u32.to_le_bytes()); // process_id
    buf.push(StackEncoding::PopPush.as_byte());
    super::varint::write_u64(&mut buf, 50); // delta
    buf.push(0); // status
    super::varint::write_u32(&mut buf, 5); // pop_count (invalid!)
    super::varint::write_u32(&mut buf, 1); // push_count
    super::varint::write_u32(&mut buf, 99); // new frame

    let mut cursor = ReadCursor::new(&buf);
    let mut states = FxHashMap::default();

    // First sample should succeed
    let _ = decode_sample(&mut cursor, 0, &mut states, false).unwrap();

    // Second sample should fail
    let result = decode_sample(&mut cursor, 0, &mut states, false);
    assert!(result.is_err());
}

#[test]
fn test_decode_sample_into_restores_pos_on_truncation() {
    // GIVEN
    let mut buf = Vec::new();
    encode_full(&mut buf, 1, 1, 100, ThreadStatus::empty(), &[10, 20, 30]).unwrap();
    // Truncate mid-record: past the 13-byte fixed header but inside
    // the variable-length varint section.
    let truncated = &buf[..16];

    let mut states = FxHashMap::default();
    let mut out = Vec::new();

    // WHEN
    let mut cursor = ReadCursor::new(truncated);
    let result = decode_sample_into(&mut cursor, 0, &mut states, false, &mut out);

    // THEN
    assert!(result.is_err());
    assert_eq!(cursor.pos(), 0);
    assert!(out.is_empty());

    // WHEN
    let mut cursor = ReadCursor::new(&buf);
    let result = decode_sample_into(&mut cursor, 0, &mut states, false, &mut out);

    // THEN
    assert!(result.is_ok());
    assert_eq!(out.len(), 1);
    assert_eq!(states[&thread_key(1)].current_stack, &[10, 20, 30]);
}

#[test]
fn test_decode_repeat_does_not_corrupt_state_on_truncation() {
    // GIVEN
    let mut buf = Vec::new();
    encode_full(&mut buf, 1, 1, 1000, ThreadStatus::empty(), &[1, 2, 3]).unwrap();
    let mut enc_state = ThreadEncoderState {
        prev_stack: vec![1, 2, 3],
        ..Default::default()
    };
    enc_state.pending_rle.push((100, ThreadStatus::ON_CPU));
    enc_state.pending_rle.push((200, ThreadStatus::HAS_GIL));
    enc_state.pending_rle.push((300, ThreadStatus::empty()));
    flush_rle(&mut buf, tid(1), pid(1), &mut enc_state).unwrap();
    let full_len = buf.len();

    let mut cursor = ReadCursor::new(&buf);
    let mut states = FxHashMap::default();
    let mut out = Vec::new();
    decode_sample_into(&mut cursor, 0, &mut states, false, &mut out).unwrap();
    let pos_after_full = cursor.pos();
    let ts_after_full = states[&thread_key(1)].prev_timestamp;

    // WHEN
    let truncated = &buf[..pos_after_full + 17];
    let mut cursor = ReadCursor::from_offset(truncated, pos_after_full);
    let result = decode_sample_into(&mut cursor, 0, &mut states, false, &mut out);

    // THEN
    assert!(result.is_err());
    assert_eq!(cursor.pos(), pos_after_full);
    assert_eq!(states[&thread_key(1)].prev_timestamp, ts_after_full);

    // WHEN
    let mut cursor = ReadCursor::from_offset(&buf[..full_len], pos_after_full);
    let result = decode_sample_into(&mut cursor, 0, &mut states, false, &mut out);

    // THEN
    assert!(result.is_ok());
    assert_eq!(out.len(), 3);
    assert_eq!(out[0].timestamp_us, 1100);
    assert_eq!(out[1].timestamp_us, 1300);
    assert_eq!(out[2].timestamp_us, 1600);
}

#[test]
fn test_encode_sample_flushes_large_repeat_runs_in_bounded_chunks() {
    let mut buf = Vec::new();
    let mut state = ThreadEncoderState::default();

    encode_sample(
        &mut buf,
        tid(7),
        pid(1),
        1000,
        ThreadStatus::HAS_GIL,
        &[42],
        &mut state,
    )
    .unwrap();
    for _ in 0..(MAX_REPEAT_RUN_LEN + 2) {
        encode_sample(
            &mut buf,
            tid(7),
            pid(1),
            1000,
            ThreadStatus::HAS_GIL,
            &[42],
            &mut state,
        )
        .unwrap();
    }
    flush_rle(&mut buf, tid(7), pid(1), &mut state).unwrap();

    let mut cursor = ReadCursor::new(&buf);
    let mut states = FxHashMap::default();

    let first = decode_sample(&mut cursor, 0, &mut states, false).unwrap();
    assert_eq!(first.len(), 1);

    let second = decode_sample(&mut cursor, 0, &mut states, false).unwrap();
    assert_eq!(second.len(), MAX_REPEAT_RUN_LEN);

    let third = decode_sample(&mut cursor, 0, &mut states, false).unwrap();
    assert_eq!(third.len(), 2);

    assert_eq!(cursor.remaining(), 0);
}
