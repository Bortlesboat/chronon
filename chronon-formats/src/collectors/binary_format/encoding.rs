//! Stack encoding and decoding for delta compression.

use std::collections::HashMap;
use std::hash::BuildHasher;

use super::error::{Error, Result};
use super::types::{StackEncoding, StatusFlags};
use super::varint;

/// Decoded sample from the binary stream.
#[derive(Debug, PartialEq, Eq)]
pub struct DecodedSample {
    pub thread_id: u64,
    pub interpreter_id: u32,
    pub timestamp_us: u64,
    pub status: StatusFlags,
    pub frames: Vec<u32>,
}

/// Per-thread state for delta decoding.
#[derive(Debug, Default)]
pub struct ThreadDecoderState {
    pub prev_timestamp: u64,
    pub current_stack: Vec<u32>,
}

/// Decode a sample record from bytes.
///
/// Updates `pos` to point past the decoded record.
/// Returns decoded samples (may be multiple for REPEAT encoding).
///
/// # Errors
/// Returns an error if the data is truncated or contains invalid encoding.
pub fn decode_sample<S: BuildHasher>(
    data: &[u8],
    pos: &mut usize,
    start_timestamp: u64,
    thread_states: &mut HashMap<(u64, u32), ThreadDecoderState, S>,
    needs_swap: bool,
) -> Result<Vec<DecodedSample>> {
    // Read fixed-size fields: thread_id (8 bytes) + interpreter_id (4 bytes) + encoding (1 byte)
    if *pos + 13 > data.len() {
        return Err(Error::UnexpectedEof);
    }

    // Thread ID (8 bytes, little-endian)
    let thread_id = if needs_swap {
        u64::from_le_bytes([
            data[*pos],
            data[*pos + 1],
            data[*pos + 2],
            data[*pos + 3],
            data[*pos + 4],
            data[*pos + 5],
            data[*pos + 6],
            data[*pos + 7],
        ])
        .swap_bytes()
    } else {
        u64::from_le_bytes([
            data[*pos],
            data[*pos + 1],
            data[*pos + 2],
            data[*pos + 3],
            data[*pos + 4],
            data[*pos + 5],
            data[*pos + 6],
            data[*pos + 7],
        ])
    };
    *pos += 8;

    // Interpreter ID (4 bytes, little-endian)
    let interpreter_id = if needs_swap {
        u32::from_le_bytes([data[*pos], data[*pos + 1], data[*pos + 2], data[*pos + 3]])
            .swap_bytes()
    } else {
        u32::from_le_bytes([data[*pos], data[*pos + 1], data[*pos + 2], data[*pos + 3]])
    };
    *pos += 4;

    // Encoding type (1 byte)
    let encoding_byte = data[*pos];
    *pos += 1;

    let encoding = StackEncoding::from_byte(encoding_byte).ok_or(Error::InvalidEncoding {
        byte: encoding_byte,
    })?;

    let key = (thread_id, interpreter_id);
    let state = thread_states
        .entry(key)
        .or_insert_with(|| ThreadDecoderState {
            prev_timestamp: start_timestamp,
            current_stack: Vec::with_capacity(64),
        });

    match encoding {
        StackEncoding::Repeat => decode_repeat(data, pos, thread_id, interpreter_id, state),
        StackEncoding::Full => decode_full(data, pos, thread_id, interpreter_id, state),
        StackEncoding::Suffix => decode_suffix(data, pos, thread_id, interpreter_id, state),
        StackEncoding::PopPush => decode_pop_push(data, pos, thread_id, interpreter_id, state),
    }
}

/// Decode REPEAT (RLE) encoding.
///
/// Format: [count: varint][delta: varint, status: u8]... (repeated count times)
fn decode_repeat(
    data: &[u8],
    pos: &mut usize,
    thread_id: u64,
    interpreter_id: u32,
    state: &mut ThreadDecoderState,
) -> Result<Vec<DecodedSample>> {
    let count = varint::decode_u32(data, pos)? as usize;

    let mut samples = Vec::with_capacity(count);
    for _ in 0..count {
        let delta = varint::decode_u64(data, pos)?;
        if *pos >= data.len() {
            return Err(Error::UnexpectedEof);
        }
        let status = StatusFlags::from_bits_truncate(data[*pos]);
        *pos += 1;

        state.prev_timestamp += delta;

        samples.push(DecodedSample {
            thread_id,
            interpreter_id,
            timestamp_us: state.prev_timestamp,
            status,
            frames: state.current_stack.clone(),
        });
    }

    Ok(samples)
}

/// Decode common sample header (delta timestamp and status flags).
///
/// This is shared across FULL, SUFFIX, and `POP_PUSH` decoding types.
#[inline]
fn decode_sample_header(data: &[u8], pos: &mut usize) -> Result<(u64, StatusFlags)> {
    let delta = varint::decode_u64(data, pos)?;
    if *pos >= data.len() {
        return Err(Error::UnexpectedEof);
    }
    let status = StatusFlags::from_bits_truncate(data[*pos]);
    *pos += 1;
    Ok((delta, status))
}

/// Decode FULL encoding.
///
/// Format: [delta: varint][status: u8][depth: varint][frame_idx: varint]...
fn decode_full(
    data: &[u8],
    pos: &mut usize,
    thread_id: u64,
    interpreter_id: u32,
    state: &mut ThreadDecoderState,
) -> Result<Vec<DecodedSample>> {
    let (delta, status) = decode_sample_header(data, pos)?;

    let depth = varint::decode_u32(data, pos)? as usize;

    state.current_stack.clear();
    state.current_stack.reserve(depth);
    for _ in 0..depth {
        let frame_idx = varint::decode_u32(data, pos)?;
        state.current_stack.push(frame_idx);
    }

    state.prev_timestamp += delta;

    Ok(vec![DecodedSample {
        thread_id,
        interpreter_id,
        timestamp_us: state.prev_timestamp,
        status,
        frames: state.current_stack.clone(),
    }])
}

/// Decode SUFFIX encoding.
///
/// Format: [delta: varint][status: u8][`shared_count`: varint][new_count: varint][`new_frames`: varint]...
fn decode_suffix(
    data: &[u8],
    pos: &mut usize,
    thread_id: u64,
    interpreter_id: u32,
    state: &mut ThreadDecoderState,
) -> Result<Vec<DecodedSample>> {
    let (delta, status) = decode_sample_header(data, pos)?;

    let shared_count = varint::decode_u32(data, pos)? as usize;
    let new_count = varint::decode_u32(data, pos)? as usize;

    let mut new_frames = Vec::with_capacity(new_count);
    for _ in 0..new_count {
        new_frames.push(varint::decode_u32(data, pos)?);
    }

    // Reconstruct stack: new frames at top, shared frames from bottom of previous
    // Stacks are innermost-first, so:
    // Previous: [leaf, ..., shared_frames]
    // New: [new_leaf, ..., shared_frames from prev]
    let prev_len = state.current_stack.len();
    if shared_count > prev_len {
        return Err(Error::StackError(format!(
            "shared_count {shared_count} exceeds previous stack depth {prev_len}"
        )));
    }

    let shared_start = prev_len - shared_count;
    state.current_stack.drain(..shared_start);

    let mut new_stack = new_frames;
    new_stack.append(&mut state.current_stack);
    state.current_stack = new_stack;

    state.prev_timestamp += delta;

    Ok(vec![DecodedSample {
        thread_id,
        interpreter_id,
        timestamp_us: state.prev_timestamp,
        status,
        frames: state.current_stack.clone(),
    }])
}

/// Decode `POP_PUSH` encoding.
///
/// Format: [delta: varint][status: u8][`pop_count`: varint][push_count: varint][`new_frames`: varint]...
fn decode_pop_push(
    data: &[u8],
    pos: &mut usize,
    thread_id: u64,
    interpreter_id: u32,
    state: &mut ThreadDecoderState,
) -> Result<Vec<DecodedSample>> {
    let (delta, status) = decode_sample_header(data, pos)?;

    let pop_count = varint::decode_u32(data, pos)? as usize;
    let push_count = varint::decode_u32(data, pos)? as usize;

    let mut new_frames = Vec::with_capacity(push_count);
    for _ in 0..push_count {
        new_frames.push(varint::decode_u32(data, pos)?);
    }

    if pop_count > state.current_stack.len() {
        return Err(Error::StackError(format!(
            "pop_count {} exceeds stack depth {}",
            pop_count,
            state.current_stack.len()
        )));
    }
    state.current_stack.drain(..pop_count);

    let mut new_stack = new_frames;
    new_stack.append(&mut state.current_stack);
    state.current_stack = new_stack;

    state.prev_timestamp += delta;

    Ok(vec![DecodedSample {
        thread_id,
        interpreter_id,
        timestamp_us: state.prev_timestamp,
        status,
        frames: state.current_stack.clone(),
    }])
}

/// Encoder state for writing samples.
#[derive(Debug, Default)]
pub struct ThreadEncoderState {
    pub prev_timestamp: u64,
    pub prev_stack: Vec<u32>,
    /// Pending RLE samples (same stack repeated).
    pub pending_rle: Vec<(u64, StatusFlags)>, // (delta, status)
}

/// Compare two stacks and determine the best encoding.
///
/// Returns (encoding, `pop_count`, `shared_count`) where:
/// - For REPEAT: counts not used
/// - For FULL: counts not used
/// - For SUFFIX: `shared_count` = frames shared from bottom
/// - For `POP_PUSH`: `pop_count` = frames to remove, shared via (prev.len - `pop_count`)
#[inline]
#[must_use]
pub fn choose_encoding(prev: &[u32], curr: &[u32]) -> (StackEncoding, usize, usize) {
    // Empty previous -> must use FULL
    if prev.is_empty() {
        return (StackEncoding::Full, 0, 0);
    }

    // Identical stacks -> REPEAT
    if prev == curr {
        return (StackEncoding::Repeat, 0, 0);
    }

    // Find suffix match (shared frames from bottom)
    // Stacks are innermost-first, so bottom frames are at the end
    let mut shared = 0;
    let prev_len = prev.len();
    let curr_len = curr.len();

    let min_len = prev_len.min(curr_len);
    for i in 0..min_len {
        if prev[prev_len - 1 - i] == curr[curr_len - 1 - i] {
            shared += 1;
        } else {
            break;
        }
    }

    if shared == 0 {
        // No common suffix -> FULL
        return (StackEncoding::Full, 0, 0);
    }

    let pop_count = prev_len - shared;

    // If only pushing (no pops), use SUFFIX
    if pop_count == 0 {
        return (StackEncoding::Suffix, 0, shared);
    }

    // Only worth it if we save bytes (shared > overhead)
    // Heuristic: use POP_PUSH if shared >= 50% of smaller stack
    if shared * 2 >= min_len {
        return (StackEncoding::PopPush, pop_count, shared);
    }

    // Fall back to FULL
    (StackEncoding::Full, 0, 0)
}

/// Encode a sample to bytes.
///
/// The encoder state should be looked up/created by (`thread_id`, `interpreter_id`).
/// Caller should flush pending RLE before switching to a different encoding.
pub fn encode_sample(
    buf: &mut Vec<u8>,
    thread_id: u64,
    interpreter_id: u32,
    timestamp_delta: u64,
    status: StatusFlags,
    frames: &[u32],
    state: &mut ThreadEncoderState,
) {
    let (encoding, pop_count, shared_count) = choose_encoding(&state.prev_stack, frames);

    match encoding {
        StackEncoding::Repeat => {
            // Buffer for RLE - will be flushed later
            state.pending_rle.push((timestamp_delta, status));
            // Must update timestamp even for REPEAT to keep delta calculation correct
            state.prev_timestamp += timestamp_delta;
            return; // Don't update prev_stack yet
        }
        StackEncoding::Full => {
            // Flush any pending RLE first
            if !state.pending_rle.is_empty() {
                flush_rle(buf, thread_id, interpreter_id, state);
            }
            encode_full(
                buf,
                thread_id,
                interpreter_id,
                timestamp_delta,
                status,
                frames,
            );
        }
        StackEncoding::Suffix => {
            if !state.pending_rle.is_empty() {
                flush_rle(buf, thread_id, interpreter_id, state);
            }
            let new_count = frames.len() - shared_count;
            encode_suffix(
                buf,
                thread_id,
                interpreter_id,
                timestamp_delta,
                status,
                shared_count,
                &frames[..new_count],
            );
        }
        StackEncoding::PopPush => {
            if !state.pending_rle.is_empty() {
                flush_rle(buf, thread_id, interpreter_id, state);
            }
            let push_count = frames.len() - shared_count;
            encode_pop_push(
                buf,
                thread_id,
                interpreter_id,
                timestamp_delta,
                status,
                pop_count,
                &frames[..push_count],
            );
        }
    }

    state.prev_stack.clear();
    state.prev_stack.extend_from_slice(frames);
    state.prev_timestamp += timestamp_delta;
}

/// Flush pending RLE samples to buffer.
pub fn flush_rle(
    buf: &mut Vec<u8>,
    thread_id: u64,
    interpreter_id: u32,
    state: &mut ThreadEncoderState,
) {
    if state.pending_rle.is_empty() {
        return;
    }

    buf.extend_from_slice(&thread_id.to_le_bytes());
    buf.extend_from_slice(&interpreter_id.to_le_bytes());
    buf.push(StackEncoding::Repeat.as_byte());

    // RLE count fits in u32
    let rle_count = state.pending_rle.len() as u32;
    varint::write_u32(buf, rle_count);

    for (delta, status) in &state.pending_rle {
        varint::write_u64(buf, *delta);
        buf.push(status.bits());
    }

    // Note: prev_timestamp was already updated when samples were added to pending_rle
    state.pending_rle.clear();
}

/// Write common record header (`thread_id`, `interpreter_id`, encoding, delta, status).
///
/// This is shared across FULL, SUFFIX, and `POP_PUSH` encoding types.
#[inline]
fn write_record_header(
    buf: &mut Vec<u8>,
    thread_id: u64,
    interpreter_id: u32,
    encoding: StackEncoding,
    timestamp_delta: u64,
    status: StatusFlags,
) {
    buf.extend_from_slice(&thread_id.to_le_bytes());
    buf.extend_from_slice(&interpreter_id.to_le_bytes());
    buf.push(encoding.as_byte());
    varint::write_u64(buf, timestamp_delta);
    buf.push(status.bits());
}

/// Encode FULL record.
fn encode_full(
    buf: &mut Vec<u8>,
    thread_id: u64,
    interpreter_id: u32,
    timestamp_delta: u64,
    status: StatusFlags,
    frames: &[u32],
) {
    write_record_header(
        buf,
        thread_id,
        interpreter_id,
        StackEncoding::Full,
        timestamp_delta,
        status,
    );
    // Frame count fits in u32
    let frame_count = frames.len() as u32;
    varint::write_u32(buf, frame_count);
    for &frame in frames {
        varint::write_u32(buf, frame);
    }
}

/// Encode SUFFIX record.
fn encode_suffix(
    buf: &mut Vec<u8>,
    thread_id: u64,
    interpreter_id: u32,
    timestamp_delta: u64,
    status: StatusFlags,
    shared_count: usize,
    new_frames: &[u32],
) {
    write_record_header(
        buf,
        thread_id,
        interpreter_id,
        StackEncoding::Suffix,
        timestamp_delta,
        status,
    );
    // Frame/string count fits in target type
    let shared = shared_count as u32;
    // Frame/string count fits in target type
    let new_count = new_frames.len() as u32;
    varint::write_u32(buf, shared);
    varint::write_u32(buf, new_count);
    for &frame in new_frames {
        varint::write_u32(buf, frame);
    }
}

/// Encode `POP_PUSH` record.
fn encode_pop_push(
    buf: &mut Vec<u8>,
    thread_id: u64,
    interpreter_id: u32,
    timestamp_delta: u64,
    status: StatusFlags,
    pop_count: usize,
    new_frames: &[u32],
) {
    write_record_header(
        buf,
        thread_id,
        interpreter_id,
        StackEncoding::PopPush,
        timestamp_delta,
        status,
    );
    // Frame/string count fits in target type
    let pop = pop_count as u32;
    // Frame/string count fits in target type
    let new_count = new_frames.len() as u32;
    varint::write_u32(buf, pop);
    varint::write_u32(buf, new_count);
    for &frame in new_frames {
        varint::write_u32(buf, frame);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustc_hash::FxHashMap;

    #[test]
    fn test_choose_encoding_empty_prev() {
        let (enc, _, _) = choose_encoding(&[], &[1, 2, 3]);
        assert_eq!(enc, StackEncoding::Full);
    }

    #[test]
    fn test_choose_encoding_identical() {
        let (enc, _, _) = choose_encoding(&[1, 2, 3], &[1, 2, 3]);
        assert_eq!(enc, StackEncoding::Repeat);
    }

    #[test]
    fn test_choose_encoding_no_shared() {
        let (enc, _, _) = choose_encoding(&[1, 2, 3], &[4, 5, 6]);
        assert_eq!(enc, StackEncoding::Full);
    }

    #[test]
    fn test_choose_encoding_suffix() {
        // Previous: [1, 2, 3] (innermost-first)
        // Current:  [4, 5, 2, 3] (adds 4, 5 at top, keeps 2, 3 at bottom)
        let (enc, pop, shared) = choose_encoding(&[1, 2, 3], &[4, 5, 2, 3]);
        assert_eq!(enc, StackEncoding::PopPush); // Has pop (removes 1)
        assert_eq!(pop, 1);
        assert_eq!(shared, 2);
    }

    #[test]
    fn test_choose_encoding_pure_suffix() {
        // Previous: [1, 2] (innermost-first)
        // Current:  [3, 1, 2] (adds 3 at top, keeps 1, 2)
        let (enc, _, shared) = choose_encoding(&[1, 2], &[3, 1, 2]);
        assert_eq!(enc, StackEncoding::Suffix);
        assert_eq!(shared, 2);
    }

    #[test]
    fn test_full_roundtrip() {
        let frames = vec![1, 2, 3];
        let mut buf = Vec::new();
        encode_full(&mut buf, 123, 0, 1000, StatusFlags::HAS_GIL, &frames);

        let mut pos = 0;
        let mut states = FxHashMap::default();
        let samples = decode_sample(&buf, &mut pos, 0, &mut states, false).unwrap();

        let expected = vec![DecodedSample {
            thread_id: 123,
            interpreter_id: 0,
            timestamp_us: 1000,
            status: StatusFlags::HAS_GIL,
            frames,
        }];
        assert_eq!(samples, expected);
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
            0,
            1000,
            StatusFlags::HAS_GIL,
            &state.prev_stack,
        );

        // Repeated samples (RLE)
        state.pending_rle.push((100, StatusFlags::ON_CPU));
        state.pending_rle.push((100, StatusFlags::ON_CPU));
        state.pending_rle.push((100, StatusFlags::HAS_GIL));
        flush_rle(&mut buf, 123, 0, &mut state);

        let mut pos = 0;
        let mut states = FxHashMap::default();

        // First sample
        let samples1 = decode_sample(&buf, &mut pos, 0, &mut states, false).unwrap();
        let expected1 = vec![DecodedSample {
            thread_id: 123,
            interpreter_id: 0,
            timestamp_us: 1000,
            status: StatusFlags::HAS_GIL,
            frames: vec![1, 2, 3],
        }];
        assert_eq!(samples1, expected1);

        // RLE samples - timestamps accumulate: 1000 + 100, 1100 + 100, 1200 + 100
        let samples2 = decode_sample(&buf, &mut pos, 0, &mut states, false).unwrap();
        let expected2 = vec![
            DecodedSample {
                thread_id: 123,
                interpreter_id: 0,
                timestamp_us: 1100,
                status: StatusFlags::ON_CPU,
                frames: vec![1, 2, 3],
            },
            DecodedSample {
                thread_id: 123,
                interpreter_id: 0,
                timestamp_us: 1200,
                status: StatusFlags::ON_CPU,
                frames: vec![1, 2, 3],
            },
            DecodedSample {
                thread_id: 123,
                interpreter_id: 0,
                timestamp_us: 1300,
                status: StatusFlags::HAS_GIL,
                frames: vec![1, 2, 3],
            },
        ];
        assert_eq!(samples2, expected2);
    }

    #[test]
    fn test_suffix_roundtrip() {
        // Test SUFFIX encoding: new frames at top, shared frames from bottom
        let mut buf = Vec::new();

        // First sample: [1, 2, 3] (full stack)
        encode_full(&mut buf, 100, 0, 1000, StatusFlags::empty(), &[1, 2, 3]);

        // Second sample: [4, 5, 2, 3] - keeps 2,3 at bottom, adds 4,5 at top
        // This should use SUFFIX encoding (shared=2, new=[4, 5])
        encode_suffix(&mut buf, 100, 0, 500, StatusFlags::HAS_GIL, 2, &[4, 5]);

        let mut pos = 0;
        let mut states = FxHashMap::default();

        let s1 = decode_sample(&buf, &mut pos, 0, &mut states, false).unwrap();
        let expected1 = vec![DecodedSample {
            thread_id: 100,
            interpreter_id: 0,
            timestamp_us: 1000,
            status: StatusFlags::empty(),
            frames: vec![1, 2, 3],
        }];
        assert_eq!(s1, expected1);

        let s2 = decode_sample(&buf, &mut pos, 0, &mut states, false).unwrap();
        let expected2 = vec![DecodedSample {
            thread_id: 100,
            interpreter_id: 0,
            timestamp_us: 1500, // 1000 + 500
            status: StatusFlags::HAS_GIL,
            frames: vec![4, 5, 2, 3],
        }];
        assert_eq!(s2, expected2);
    }

    #[test]
    fn test_pop_push_roundtrip() {
        // Test POP_PUSH encoding: remove frames from top, add new frames
        let mut buf = Vec::new();

        // First sample: [1, 2, 3, 4] (innermost-first)
        encode_full(&mut buf, 200, 0, 2000, StatusFlags::empty(), &[1, 2, 3, 4]);

        // Second sample: [5, 6, 3, 4] - pops 1,2 from top, pushes 5,6
        // pop_count=2, new_frames=[5, 6], shared via bottom
        encode_pop_push(&mut buf, 200, 0, 300, StatusFlags::ON_CPU, 2, &[5, 6]);

        let mut pos = 0;
        let mut states = FxHashMap::default();

        let s1 = decode_sample(&buf, &mut pos, 0, &mut states, false).unwrap();
        let expected1 = vec![DecodedSample {
            thread_id: 200,
            interpreter_id: 0,
            timestamp_us: 2000,
            status: StatusFlags::empty(),
            frames: vec![1, 2, 3, 4],
        }];
        assert_eq!(s1, expected1);

        let s2 = decode_sample(&buf, &mut pos, 0, &mut states, false).unwrap();
        let expected2 = vec![DecodedSample {
            thread_id: 200,
            interpreter_id: 0,
            timestamp_us: 2300, // 2000 + 300
            status: StatusFlags::ON_CPU,
            frames: vec![5, 6, 3, 4],
        }];
        assert_eq!(s2, expected2);
    }

    #[test]
    fn test_encode_sample_chooses_optimal_encoding() {
        // Test that encode_sample correctly picks encodings based on stack changes
        let mut buf = Vec::new();
        let mut state = ThreadEncoderState::default();

        // First sample -> FULL (empty prev)
        encode_sample(
            &mut buf,
            1,
            0,
            100,
            StatusFlags::empty(),
            &[10, 20, 30],
            &mut state,
        );
        assert_eq!(state.prev_stack, vec![10, 20, 30]);

        // Identical -> REPEAT (buffered)
        encode_sample(
            &mut buf,
            1,
            0,
            100,
            StatusFlags::empty(),
            &[10, 20, 30],
            &mut state,
        );
        assert_eq!(state.pending_rle.len(), 1);

        // Another identical -> REPEAT (buffered)
        encode_sample(
            &mut buf,
            1,
            0,
            100,
            StatusFlags::empty(),
            &[10, 20, 30],
            &mut state,
        );
        assert_eq!(state.pending_rle.len(), 2);

        // Different stack -> flushes RLE, then encodes new
        encode_sample(
            &mut buf,
            1,
            0,
            100,
            StatusFlags::empty(),
            &[40, 50, 60],
            &mut state,
        );
        assert!(state.pending_rle.is_empty()); // Flushed
        assert_eq!(state.prev_stack, vec![40, 50, 60]);
    }

    #[test]
    fn test_decode_empty_stack() {
        let mut buf = Vec::new();
        encode_full(&mut buf, 1, 0, 100, StatusFlags::empty(), &[]);

        let mut pos = 0;
        let mut states = FxHashMap::default();
        let samples = decode_sample(&buf, &mut pos, 0, &mut states, false).unwrap();

        let expected = vec![DecodedSample {
            thread_id: 1,
            interpreter_id: 0,
            timestamp_us: 100,
            status: StatusFlags::empty(),
            frames: vec![],
        }];
        assert_eq!(samples, expected);
    }

    #[test]
    fn test_decode_large_frame_indices() {
        // Test with frame indices that require multi-byte varint
        let mut buf = Vec::new();
        let frames = vec![1000, 50000, 1_000_000];
        encode_full(&mut buf, 1, 0, 100, StatusFlags::empty(), &frames);

        let mut pos = 0;
        let mut states = FxHashMap::default();
        let samples = decode_sample(&buf, &mut pos, 0, &mut states, false).unwrap();

        let expected = vec![DecodedSample {
            thread_id: 1,
            interpreter_id: 0,
            timestamp_us: 100,
            status: StatusFlags::empty(),
            frames,
        }];
        assert_eq!(samples, expected);
    }

    #[test]
    fn test_multiple_threads_independent_state() {
        let mut buf = Vec::new();

        encode_full(&mut buf, 1, 0, 100, StatusFlags::empty(), &[1, 2]);
        encode_full(&mut buf, 2, 0, 200, StatusFlags::HAS_GIL, &[3, 4, 5]);
        encode_full(&mut buf, 1, 0, 150, StatusFlags::ON_CPU, &[6, 7]);

        let mut pos = 0;
        let mut states = FxHashMap::default();

        let s1 = decode_sample(&buf, &mut pos, 0, &mut states, false).unwrap();
        let expected1 = vec![DecodedSample {
            thread_id: 1,
            interpreter_id: 0,
            timestamp_us: 100,
            status: StatusFlags::empty(),
            frames: vec![1, 2],
        }];
        assert_eq!(s1, expected1);

        let s2 = decode_sample(&buf, &mut pos, 0, &mut states, false).unwrap();
        let expected2 = vec![DecodedSample {
            thread_id: 2,
            interpreter_id: 0,
            timestamp_us: 200,
            status: StatusFlags::HAS_GIL,
            frames: vec![3, 4, 5],
        }];
        assert_eq!(s2, expected2);

        let s3 = decode_sample(&buf, &mut pos, 0, &mut states, false).unwrap();
        let expected3 = vec![DecodedSample {
            thread_id: 1,
            interpreter_id: 0,
            timestamp_us: 250, // 100 + 150 (delta accumulated per-thread)
            status: StatusFlags::ON_CPU,
            frames: vec![6, 7],
        }];
        assert_eq!(s3, expected3);
    }

    #[test]
    fn test_suffix_error_on_invalid_shared_count() {
        // Create a SUFFIX record with shared_count > previous stack depth
        let mut buf = Vec::new();

        // First sample with 2 frames
        encode_full(&mut buf, 1, 0, 100, StatusFlags::empty(), &[1, 2]);

        // Manually craft invalid SUFFIX with shared_count=5 (exceeds stack depth of 2)
        buf.extend_from_slice(&1u64.to_le_bytes()); // thread_id
        buf.extend_from_slice(&0u32.to_le_bytes()); // interpreter_id
        buf.push(StackEncoding::Suffix.as_byte());
        super::varint::write_u64(&mut buf, 50); // delta
        buf.push(0); // status
        super::varint::write_u32(&mut buf, 5); // shared_count (invalid!)
        super::varint::write_u32(&mut buf, 1); // new_count
        super::varint::write_u32(&mut buf, 99); // new frame

        let mut pos = 0;
        let mut states = FxHashMap::default();

        // First sample should succeed
        let _ = decode_sample(&buf, &mut pos, 0, &mut states, false).unwrap();

        // Second sample should fail
        let result = decode_sample(&buf, &mut pos, 0, &mut states, false);
        assert!(result.is_err());
    }

    #[test]
    fn test_pop_push_error_on_invalid_pop_count() {
        let mut buf = Vec::new();

        // First sample with 2 frames
        encode_full(&mut buf, 1, 0, 100, StatusFlags::empty(), &[1, 2]);

        // Manually craft invalid POP_PUSH with pop_count=5 (exceeds stack depth of 2)
        buf.extend_from_slice(&1u64.to_le_bytes()); // thread_id
        buf.extend_from_slice(&0u32.to_le_bytes()); // interpreter_id
        buf.push(StackEncoding::PopPush.as_byte());
        super::varint::write_u64(&mut buf, 50); // delta
        buf.push(0); // status
        super::varint::write_u32(&mut buf, 5); // pop_count (invalid!)
        super::varint::write_u32(&mut buf, 1); // push_count
        super::varint::write_u32(&mut buf, 99); // new frame

        let mut pos = 0;
        let mut states = FxHashMap::default();

        // First sample should succeed
        let _ = decode_sample(&buf, &mut pos, 0, &mut states, false).unwrap();

        // Second sample should fail
        let result = decode_sample(&buf, &mut pos, 0, &mut states, false);
        assert!(result.is_err());
    }
}
