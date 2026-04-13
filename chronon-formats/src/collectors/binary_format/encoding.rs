//! Stack encoding and decoding for delta compression.

use std::collections::HashMap;
use std::hash::BuildHasher;

use super::error::{Error, Result};
use super::types::{StackEncoding, StatusFlags};
use super::varint;
use super::varint::ReadCursor;

/// Decoded sample metadata from the binary stream.
///
/// Frame indices are not stored here — they live in
/// [`ThreadDecoderState::current_stack`] and are borrowed via the
/// lending cursor API to avoid per-sample heap allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodedSample {
    pub thread_id: u64,
    pub process_id: u32,
    pub timestamp_us: u64,
    pub status: StatusFlags,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodedRecordKind {
    Single,
    Repeat,
}

/// Maximum number of logical samples kept in one in-memory REPEAT batch.
///
/// Writer-side RLE flushes at this limit so live profiling never retains an
/// unbounded identical-stack run, and reader-side replay uses the same bound
/// when chunking historical oversized REPEAT records.
pub const MAX_REPEAT_RUN_LEN: usize = 4_096;

/// Per-thread state for delta decoding.
#[derive(Debug, Default)]
pub struct ThreadDecoderState {
    pub prev_timestamp: u64,
    pub current_stack: Vec<u32>,
    /// Scratch buffer reused across decode calls to avoid per-sample allocation.
    /// Decoders build the new stack here, then swap with `current_stack` on success.
    scratch: Vec<u32>,
}

/// Decode a sample record from bytes.
///
/// Advances the cursor past the decoded record.  On error, the cursor
/// is restored to its position at entry and `out` is cleared, making
/// the call safe to retry after appending more data to the buffer.
///
/// # Errors
/// Returns an error if the data is truncated or contains invalid encoding.
pub fn decode_sample_into<S: BuildHasher>(
    cursor: &mut ReadCursor,
    start_timestamp: u64,
    thread_states: &mut HashMap<(u64, u32), ThreadDecoderState, S>,
    needs_swap: bool,
    out: &mut Vec<DecodedSample>,
) -> Result<()> {
    decode_sample_record_into(cursor, start_timestamp, thread_states, needs_swap, out).map(|_| ())
}

/// Decode a sample record from bytes and report which record shape was seen.
///
/// This is identical to [`decode_sample_into`] but preserves whether the input
/// record was a single sample or a REPEAT run.
pub fn decode_sample_record_into<S: BuildHasher>(
    cursor: &mut ReadCursor,
    start_timestamp: u64,
    thread_states: &mut HashMap<(u64, u32), ThreadDecoderState, S>,
    needs_swap: bool,
    out: &mut Vec<DecodedSample>,
) -> Result<DecodedRecordKind> {
    let saved_pos = cursor.pos();
    out.clear();

    match decode_record(cursor, start_timestamp, thread_states, needs_swap, out) {
        Ok(kind) => Ok(kind),
        Err(e) => {
            cursor.set_pos(saved_pos);
            out.clear();
            Err(e)
        }
    }
}

/// Inner decode logic.  All sub-decoders build into scratch buffers and
/// only commit to `ThreadDecoderState` after every byte has been parsed
/// successfully, so the caller can safely restore the cursor on error
/// without leaving thread state corrupted.
fn decode_record<S: BuildHasher>(
    cursor: &mut ReadCursor,
    start_timestamp: u64,
    thread_states: &mut HashMap<(u64, u32), ThreadDecoderState, S>,
    needs_swap: bool,
    out: &mut Vec<DecodedSample>,
) -> Result<DecodedRecordKind> {
    // Fixed header: thread_id (8) + process_id (4) + encoding (1) = 13 bytes.
    cursor.check_remaining(13)?;

    let read_u64 = if needs_swap {
        u64::from_be_bytes
    } else {
        u64::from_le_bytes
    };
    let read_u32 = if needs_swap {
        u32::from_be_bytes
    } else {
        u32::from_le_bytes
    };

    let thread_id = read_u64(cursor.read_bytes(8)?.try_into().unwrap());
    let process_id = read_u32(cursor.read_bytes(4)?.try_into().unwrap());
    let encoding_byte = cursor.read_u8()?;

    let encoding = StackEncoding::from_byte(encoding_byte).ok_or(Error::InvalidEncoding {
        byte: encoding_byte,
    })?;

    let key = (thread_id, process_id);
    let state = thread_states
        .entry(key)
        .or_insert_with(|| ThreadDecoderState {
            prev_timestamp: start_timestamp,
            current_stack: Vec::with_capacity(64),
            scratch: Vec::with_capacity(64),
        });

    match encoding {
        StackEncoding::Repeat => {
            decode_repeat(cursor, thread_id, process_id, state, out)?;
            Ok(DecodedRecordKind::Repeat)
        }
        StackEncoding::Full => {
            decode_full(cursor, thread_id, process_id, state, out)?;
            Ok(DecodedRecordKind::Single)
        }
        StackEncoding::Suffix => {
            decode_suffix(cursor, thread_id, process_id, state, out)?;
            Ok(DecodedRecordKind::Single)
        }
        StackEncoding::PopPush => {
            decode_pop_push(cursor, thread_id, process_id, state, out)?;
            Ok(DecodedRecordKind::Single)
        }
    }
}

/// Decode a sample record from bytes and return owned decoded samples.
///
/// This is a convenience wrapper over [`decode_sample_into`] used in tests.
#[cfg(test)]
fn decode_sample<S: BuildHasher>(
    cursor: &mut ReadCursor,
    start_timestamp: u64,
    thread_states: &mut HashMap<(u64, u32), ThreadDecoderState, S>,
    needs_swap: bool,
) -> Result<Vec<DecodedSample>> {
    let mut out = Vec::new();
    decode_sample_into(cursor, start_timestamp, thread_states, needs_swap, &mut out)?;
    Ok(out)
}

/// Commit a successfully decoded stack sample.
///
/// Swaps `scratch` into `current_stack` (preserving both allocations),
/// advances the timestamp, and emits the `DecodedSample` metadata.
/// Frame indices are left in `current_stack` for callers to borrow.
/// This is shared across FULL, SUFFIX, and POP_PUSH decoders.
#[inline]
fn commit_stack_sample(
    state: &mut ThreadDecoderState,
    delta: u64,
    thread_id: u64,
    process_id: u32,
    status: StatusFlags,
    out: &mut Vec<DecodedSample>,
) {
    std::mem::swap(&mut state.current_stack, &mut state.scratch);
    state.prev_timestamp += delta;
    out.push(DecodedSample {
        thread_id,
        process_id,
        timestamp_us: state.prev_timestamp,
        status,
    });
}

/// Decode REPEAT (RLE) encoding.
///
/// Format: [count: varint][delta: varint, status: u8]... (repeated count times)
///
/// State is only committed (`prev_timestamp` updated) after all records are
/// successfully parsed, making this safe to retry on buffer-boundary errors.
fn decode_repeat(
    cursor: &mut ReadCursor,
    thread_id: u64,
    process_id: u32,
    state: &mut ThreadDecoderState,
    out: &mut Vec<DecodedSample>,
) -> Result<()> {
    let count = varint::decode_u32(cursor)? as usize;
    if count == 0 {
        return Ok(());
    }

    // Parse all (delta, status) pairs and accumulate the timestamp locally.
    // Only commit to state.prev_timestamp after the entire loop succeeds.
    // Frame indices stay in current_stack (unchanged for REPEAT) — callers
    // borrow them via the lending cursor, so no Arc allocation needed.
    let mut ts = state.prev_timestamp;
    out.reserve(count);
    for _ in 0..count {
        let delta = varint::decode_u64(cursor)?;
        let status = StatusFlags::from_bits_truncate(cursor.read_u8()?);

        ts += delta;

        out.push(DecodedSample {
            thread_id,
            process_id,
            timestamp_us: ts,
            status,
        });
    }

    // Commit: all parsing succeeded.
    state.prev_timestamp = ts;
    Ok(())
}

/// Decode common sample header (delta timestamp and status flags).
///
/// This is shared across FULL, SUFFIX, and `POP_PUSH` decoding types.
#[inline]
fn decode_sample_header(cursor: &mut ReadCursor) -> Result<(u64, StatusFlags)> {
    let delta = varint::decode_u64(cursor)?;
    let status = StatusFlags::from_bits_truncate(cursor.read_u8()?);
    Ok((delta, status))
}

/// Read `count` varint-encoded frame indices into `out`.
#[inline]
fn read_varint_frames_into(
    cursor: &mut ReadCursor,
    out: &mut Vec<u32>,
    count: usize,
) -> Result<()> {
    for _ in 0..count {
        out.push(varint::decode_u32(cursor)?);
    }
    Ok(())
}

/// Decode FULL encoding.
///
/// Format: [delta: varint][status: u8][depth: varint][frame_idx: varint]...
///
/// Builds the new stack in `scratch`, then swaps into `current_stack` on
/// success so that a mid-parse failure leaves state untouched.
fn decode_full(
    cursor: &mut ReadCursor,
    thread_id: u64,
    process_id: u32,
    state: &mut ThreadDecoderState,
    out: &mut Vec<DecodedSample>,
) -> Result<()> {
    let (delta, status) = decode_sample_header(cursor)?;

    let depth = varint::decode_u32(cursor)? as usize;

    state.scratch.clear();
    state.scratch.reserve(depth);
    read_varint_frames_into(cursor, &mut state.scratch, depth)?;

    commit_stack_sample(state, delta, thread_id, process_id, status, out);
    Ok(())
}

/// Decode SUFFIX encoding.
///
/// Format: [delta: varint][status: u8][`shared_count`: varint][new_count: varint][`new_frames`: varint]...
///
/// Builds the new stack in `scratch`, then swaps into `current_stack` on
/// success.  The scratch allocation is reused across calls, eliminating
/// the per-sample `Vec` that the old `rebuilt` approach required.
fn decode_suffix(
    cursor: &mut ReadCursor,
    thread_id: u64,
    process_id: u32,
    state: &mut ThreadDecoderState,
    out: &mut Vec<DecodedSample>,
) -> Result<()> {
    let (delta, status) = decode_sample_header(cursor)?;

    let shared_count = varint::decode_u32(cursor)? as usize;
    let new_count = varint::decode_u32(cursor)? as usize;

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
    state.scratch.clear();
    state.scratch.reserve(new_count + shared_count);
    read_varint_frames_into(cursor, &mut state.scratch, new_count)?;
    state
        .scratch
        .extend_from_slice(&state.current_stack[shared_start..]);

    commit_stack_sample(state, delta, thread_id, process_id, status, out);
    Ok(())
}

/// Decode `POP_PUSH` encoding.
///
/// Format: [delta: varint][status: u8][`pop_count`: varint][push_count: varint][`new_frames`: varint]...
///
/// Builds the new stack in `scratch`, then swaps into `current_stack` on
/// success.  The scratch allocation is reused across calls.
fn decode_pop_push(
    cursor: &mut ReadCursor,
    thread_id: u64,
    process_id: u32,
    state: &mut ThreadDecoderState,
    out: &mut Vec<DecodedSample>,
) -> Result<()> {
    let (delta, status) = decode_sample_header(cursor)?;

    let pop_count = varint::decode_u32(cursor)? as usize;
    let push_count = varint::decode_u32(cursor)? as usize;

    if pop_count > state.current_stack.len() {
        return Err(Error::StackError(format!(
            "pop_count {} exceeds stack depth {}",
            pop_count,
            state.current_stack.len()
        )));
    }
    let keep_count = state.current_stack.len() - pop_count;
    state.scratch.clear();
    state.scratch.reserve(push_count + keep_count);
    read_varint_frames_into(cursor, &mut state.scratch, push_count)?;
    state
        .scratch
        .extend_from_slice(&state.current_stack[pop_count..]);

    commit_stack_sample(state, delta, thread_id, process_id, status, out);
    Ok(())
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
/// The encoder state should be looked up/created by (`thread_id`, `process_id`).
/// Caller should flush pending RLE before switching to a different encoding.
pub fn encode_sample(
    buf: &mut Vec<u8>,
    thread_id: u64,
    process_id: u32,
    timestamp_delta: u64,
    status: StatusFlags,
    frames: &[u32],
    state: &mut ThreadEncoderState,
) {
    let (encoding, pop_count, shared_count) = choose_encoding(&state.prev_stack, frames);

    if encoding == StackEncoding::Repeat {
        if state.pending_rle.len() >= MAX_REPEAT_RUN_LEN {
            flush_rle(buf, thread_id, process_id, state);
        }
        // Buffer for RLE — will be flushed when the stack changes.
        state.pending_rle.push((timestamp_delta, status));
        state.prev_timestamp += timestamp_delta;
        return;
    }

    // Non-repeat: flush any pending RLE first (no-op if empty).
    flush_rle(buf, thread_id, process_id, state);

    match encoding {
        StackEncoding::Full => {
            encode_full(buf, thread_id, process_id, timestamp_delta, status, frames);
        }
        StackEncoding::Suffix => {
            let new_count = frames.len() - shared_count;
            encode_suffix(
                buf,
                thread_id,
                process_id,
                timestamp_delta,
                status,
                shared_count,
                &frames[..new_count],
            );
        }
        StackEncoding::PopPush => {
            let push_count = frames.len() - shared_count;
            encode_pop_push(
                buf,
                thread_id,
                process_id,
                timestamp_delta,
                status,
                pop_count,
                &frames[..push_count],
            );
        }
        StackEncoding::Repeat => unreachable!("handled above; if you're here, physics broke"),
    }

    state.prev_stack.clear();
    state.prev_stack.extend_from_slice(frames);
    state.prev_timestamp += timestamp_delta;
}

/// Flush pending RLE samples to buffer.
pub fn flush_rle(
    buf: &mut Vec<u8>,
    thread_id: u64,
    process_id: u32,
    state: &mut ThreadEncoderState,
) {
    if state.pending_rle.is_empty() {
        return;
    }

    buf.extend_from_slice(&thread_id.to_le_bytes());
    buf.extend_from_slice(&process_id.to_le_bytes());
    buf.push(StackEncoding::Repeat.as_byte());

    varint::write_u32(
        buf,
        u32::try_from(state.pending_rle.len()).expect("RLE count overflow"),
    );

    for &(delta, status) in &state.pending_rle {
        varint::write_u64(buf, delta);
        buf.push(status.bits());
    }

    // Note: prev_timestamp was already updated when samples were added to pending_rle
    state.pending_rle.clear();
}

/// Write common record header (`thread_id`, `process_id`, encoding, delta, status).
///
/// This is shared across FULL, SUFFIX, and `POP_PUSH` encoding types.
#[inline]
fn write_record_header(
    buf: &mut Vec<u8>,
    thread_id: u64,
    process_id: u32,
    encoding: StackEncoding,
    timestamp_delta: u64,
    status: StatusFlags,
) {
    buf.extend_from_slice(&thread_id.to_le_bytes());
    buf.extend_from_slice(&process_id.to_le_bytes());
    buf.push(encoding.as_byte());
    varint::write_u64(buf, timestamp_delta);
    buf.push(status.bits());
}

/// Write a sequence of frame indices as varints.
#[inline]
fn write_varint_frames(buf: &mut Vec<u8>, frames: &[u32]) {
    for &frame in frames {
        varint::write_u32(buf, frame);
    }
}

/// Encode FULL record.
fn encode_full(
    buf: &mut Vec<u8>,
    thread_id: u64,
    process_id: u32,
    timestamp_delta: u64,
    status: StatusFlags,
    frames: &[u32],
) {
    write_record_header(
        buf,
        thread_id,
        process_id,
        StackEncoding::Full,
        timestamp_delta,
        status,
    );
    varint::write_u32(buf, frames.len() as u32);
    write_varint_frames(buf, frames);
}

/// Encode SUFFIX record.
fn encode_suffix(
    buf: &mut Vec<u8>,
    thread_id: u64,
    process_id: u32,
    timestamp_delta: u64,
    status: StatusFlags,
    shared_count: usize,
    new_frames: &[u32],
) {
    write_record_header(
        buf,
        thread_id,
        process_id,
        StackEncoding::Suffix,
        timestamp_delta,
        status,
    );
    varint::write_u32(buf, shared_count as u32);
    varint::write_u32(buf, new_frames.len() as u32);
    write_varint_frames(buf, new_frames);
}

/// Encode `POP_PUSH` record.
fn encode_pop_push(
    buf: &mut Vec<u8>,
    thread_id: u64,
    process_id: u32,
    timestamp_delta: u64,
    status: StatusFlags,
    pop_count: usize,
    new_frames: &[u32],
) {
    write_record_header(
        buf,
        thread_id,
        process_id,
        StackEncoding::PopPush,
        timestamp_delta,
        status,
    );
    varint::write_u32(buf, pop_count as u32);
    varint::write_u32(buf, new_frames.len() as u32);
    write_varint_frames(buf, new_frames);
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

        let mut cursor = ReadCursor::new(&buf);
        let mut states = FxHashMap::default();
        let samples = decode_sample(&mut cursor, 0, &mut states, false).unwrap();

        assert_eq!(samples.len(), 1);
        assert_eq!(
            samples[0],
            DecodedSample {
                thread_id: 123,
                process_id: 0,
                timestamp_us: 1000,
                status: StatusFlags::HAS_GIL,
            }
        );
        assert_eq!(states[&(123, 0)].current_stack, &[1, 2, 3]);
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

        let mut cursor = ReadCursor::new(&buf);
        let mut states = FxHashMap::default();

        // First sample
        let samples1 = decode_sample(&mut cursor, 0, &mut states, false).unwrap();
        assert_eq!(samples1.len(), 1);
        assert_eq!(
            samples1[0],
            DecodedSample {
                thread_id: 123,
                process_id: 0,
                timestamp_us: 1000,
                status: StatusFlags::HAS_GIL,
            }
        );
        assert_eq!(states[&(123, 0)].current_stack, &[1, 2, 3]);

        // RLE samples - timestamps accumulate: 1000 + 100, 1100 + 100, 1200 + 100
        let samples2 = decode_sample(&mut cursor, 0, &mut states, false).unwrap();
        assert_eq!(samples2.len(), 3);
        assert_eq!(
            samples2[0],
            DecodedSample {
                thread_id: 123,
                process_id: 0,
                timestamp_us: 1100,
                status: StatusFlags::ON_CPU,
            }
        );
        assert_eq!(
            samples2[1],
            DecodedSample {
                thread_id: 123,
                process_id: 0,
                timestamp_us: 1200,
                status: StatusFlags::ON_CPU,
            }
        );
        assert_eq!(
            samples2[2],
            DecodedSample {
                thread_id: 123,
                process_id: 0,
                timestamp_us: 1300,
                status: StatusFlags::HAS_GIL,
            }
        );
        // All REPEAT samples share the same stack (unchanged in current_stack).
        assert_eq!(states[&(123, 0)].current_stack, &[1, 2, 3]);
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

        let mut cursor = ReadCursor::new(&buf);
        let mut states = FxHashMap::default();

        let s1 = decode_sample(&mut cursor, 0, &mut states, false).unwrap();
        assert_eq!(s1.len(), 1);
        assert_eq!(
            s1[0],
            DecodedSample {
                thread_id: 100,
                process_id: 0,
                timestamp_us: 1000,
                status: StatusFlags::empty(),
            }
        );
        assert_eq!(states[&(100, 0)].current_stack, &[1, 2, 3]);

        let s2 = decode_sample(&mut cursor, 0, &mut states, false).unwrap();
        assert_eq!(s2.len(), 1);
        assert_eq!(
            s2[0],
            DecodedSample {
                thread_id: 100,
                process_id: 0,
                timestamp_us: 1500,
                status: StatusFlags::HAS_GIL,
            }
        );
        assert_eq!(states[&(100, 0)].current_stack, &[4, 5, 2, 3]);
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

        let mut cursor = ReadCursor::new(&buf);
        let mut states = FxHashMap::default();

        let s1 = decode_sample(&mut cursor, 0, &mut states, false).unwrap();
        assert_eq!(s1.len(), 1);
        assert_eq!(
            s1[0],
            DecodedSample {
                thread_id: 200,
                process_id: 0,
                timestamp_us: 2000,
                status: StatusFlags::empty(),
            }
        );
        assert_eq!(states[&(200, 0)].current_stack, &[1, 2, 3, 4]);

        let s2 = decode_sample(&mut cursor, 0, &mut states, false).unwrap();
        assert_eq!(s2.len(), 1);
        assert_eq!(
            s2[0],
            DecodedSample {
                thread_id: 200,
                process_id: 0,
                timestamp_us: 2300,
                status: StatusFlags::ON_CPU,
            }
        );
        assert_eq!(states[&(200, 0)].current_stack, &[5, 6, 3, 4]);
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

        let mut cursor = ReadCursor::new(&buf);
        let mut states = FxHashMap::default();
        let samples = decode_sample(&mut cursor, 0, &mut states, false).unwrap();

        assert_eq!(samples.len(), 1);
        assert_eq!(
            samples[0],
            DecodedSample {
                thread_id: 1,
                process_id: 0,
                timestamp_us: 100,
                status: StatusFlags::empty(),
            }
        );
        assert!(states[&(1, 0)].current_stack.is_empty());
    }

    #[test]
    fn test_decode_large_frame_indices() {
        // Test with frame indices that require multi-byte varint
        let mut buf = Vec::new();
        let frames = vec![1000, 50000, 1_000_000];
        encode_full(&mut buf, 1, 0, 100, StatusFlags::empty(), &frames);

        let mut cursor = ReadCursor::new(&buf);
        let mut states = FxHashMap::default();
        let samples = decode_sample(&mut cursor, 0, &mut states, false).unwrap();

        assert_eq!(samples.len(), 1);
        assert_eq!(
            samples[0],
            DecodedSample {
                thread_id: 1,
                process_id: 0,
                timestamp_us: 100,
                status: StatusFlags::empty(),
            }
        );
        assert_eq!(states[&(1, 0)].current_stack, &[1000, 50000, 1_000_000]);
    }

    #[test]
    fn test_multiple_threads_independent_state() {
        let mut buf = Vec::new();

        encode_full(&mut buf, 1, 0, 100, StatusFlags::empty(), &[1, 2]);
        encode_full(&mut buf, 2, 0, 200, StatusFlags::HAS_GIL, &[3, 4, 5]);
        encode_full(&mut buf, 1, 0, 150, StatusFlags::ON_CPU, &[6, 7]);

        let mut cursor = ReadCursor::new(&buf);
        let mut states = FxHashMap::default();

        let s1 = decode_sample(&mut cursor, 0, &mut states, false).unwrap();
        assert_eq!(s1.len(), 1);
        assert_eq!(
            s1[0],
            DecodedSample {
                thread_id: 1,
                process_id: 0,
                timestamp_us: 100,
                status: StatusFlags::empty(),
            }
        );
        assert_eq!(states[&(1, 0)].current_stack, &[1, 2]);

        let s2 = decode_sample(&mut cursor, 0, &mut states, false).unwrap();
        assert_eq!(s2.len(), 1);
        assert_eq!(
            s2[0],
            DecodedSample {
                thread_id: 2,
                process_id: 0,
                timestamp_us: 200,
                status: StatusFlags::HAS_GIL,
            }
        );
        assert_eq!(states[&(2, 0)].current_stack, &[3, 4, 5]);

        let s3 = decode_sample(&mut cursor, 0, &mut states, false).unwrap();
        assert_eq!(s3.len(), 1);
        assert_eq!(
            s3[0],
            DecodedSample {
                thread_id: 1,
                process_id: 0,
                timestamp_us: 250,
                status: StatusFlags::ON_CPU,
            }
        );
        assert_eq!(states[&(1, 0)].current_stack, &[6, 7]);
    }

    #[test]
    fn test_suffix_error_on_invalid_shared_count() {
        // Create a SUFFIX record with shared_count > previous stack depth
        let mut buf = Vec::new();

        // First sample with 2 frames
        encode_full(&mut buf, 1, 0, 100, StatusFlags::empty(), &[1, 2]);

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
        encode_full(&mut buf, 1, 0, 100, StatusFlags::empty(), &[1, 2]);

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
        encode_full(&mut buf, 1, 0, 100, StatusFlags::empty(), &[10, 20, 30]);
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
        assert_eq!(states[&(1, 0)].current_stack, &[10, 20, 30]);
    }

    #[test]
    fn test_decode_repeat_does_not_corrupt_state_on_truncation() {
        // GIVEN
        let mut buf = Vec::new();
        encode_full(&mut buf, 1, 0, 1000, StatusFlags::empty(), &[1, 2, 3]);
        let mut enc_state = ThreadEncoderState {
            prev_stack: vec![1, 2, 3],
            ..Default::default()
        };
        enc_state.pending_rle.push((100, StatusFlags::ON_CPU));
        enc_state.pending_rle.push((200, StatusFlags::HAS_GIL));
        enc_state.pending_rle.push((300, StatusFlags::empty()));
        flush_rle(&mut buf, 1, 0, &mut enc_state);
        let full_len = buf.len();

        let mut cursor = ReadCursor::new(&buf);
        let mut states = FxHashMap::default();
        let mut out = Vec::new();
        decode_sample_into(&mut cursor, 0, &mut states, false, &mut out).unwrap();
        let pos_after_full = cursor.pos();
        let ts_after_full = states[&(1, 0)].prev_timestamp;

        // WHEN
        let truncated = &buf[..pos_after_full + 17];
        let mut cursor = ReadCursor::from_offset(truncated, pos_after_full);
        let result = decode_sample_into(&mut cursor, 0, &mut states, false, &mut out);

        // THEN
        assert!(result.is_err());
        assert_eq!(cursor.pos(), pos_after_full);
        assert_eq!(states[&(1, 0)].prev_timestamp, ts_after_full);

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
            7,
            0,
            1000,
            StatusFlags::HAS_GIL,
            &[42],
            &mut state,
        );
        for _ in 0..(MAX_REPEAT_RUN_LEN + 2) {
            encode_sample(
                &mut buf,
                7,
                0,
                1000,
                StatusFlags::HAS_GIL,
                &[42],
                &mut state,
            );
        }
        flush_rle(&mut buf, 7, 0, &mut state);

        let mut cursor = ReadCursor::new(&buf);
        let mut states = FxHashMap::default();

        let first = decode_sample(&mut cursor, 0, &mut states, false).unwrap();
        assert_eq!(first.len(), 1);

        let second = decode_sample(&mut cursor, 0, &mut states, false).unwrap();
        assert_eq!(second.len(), MAX_REPEAT_RUN_LEN);

        let third = decode_sample(&mut cursor, 0, &mut states, false).unwrap();
        assert_eq!(third.len(), 2);

        assert!(cursor.is_empty());
    }
}
