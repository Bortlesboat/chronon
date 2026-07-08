//! Stack encoding and decoding for delta compression.

use std::collections::HashMap;
use std::hash::{BuildHasher, Hash};

use chronon_unwind::NativeThreadId;

use super::super::utils::ThreadKey;
use super::error::{Error, Result};
use super::fields::FieldBuf;
use super::types::{ProfileProcessId, StackEncoding, StatusFlags};
use super::varint;
use super::varint::ReadCursor;

const RECORD_PREFIX_SIZE: usize = 13;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RecordPrefix {
    pub(crate) thread_id: NativeThreadId,
    pub(crate) process_id: ProfileProcessId,
    pub(crate) encoding: StackEncoding,
}

impl RecordPrefix {
    pub(crate) fn decode(cursor: &mut ReadCursor, needs_swap: bool) -> Result<Self> {
        cursor.check_remaining(RECORD_PREFIX_SIZE)?;
        let mut fields = FieldBuf::new(cursor, needs_swap);
        let raw_thread_id = fields.read_u64()?;
        let thread_id =
            NativeThreadId::try_from(raw_thread_id).map_err(|_| Error::InvalidThreadId {
                value: raw_thread_id,
            })?;
        let process_id = ProfileProcessId::from_wire(fields.read_u32()?)?;
        let encoding_byte = fields.read_u8()?;
        let encoding = StackEncoding::from_byte(encoding_byte).ok_or(Error::InvalidEncoding {
            byte: encoding_byte,
        })?;
        Ok(Self {
            thread_id,
            process_id,
            encoding,
        })
    }
}

/// Decoded sample metadata from the binary stream.
///
/// Frame indices are stored in per-thread decoder state and borrowed through
/// the lending cursor API to avoid per-sample heap allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodedSample {
    pub thread_id: NativeThreadId,
    pub process_id: ProfileProcessId,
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

fn validate_stack_count(count: u32) -> Result<usize> {
    usize::try_from(count).map_err(|_| Error::ResourceLimit("stack depth"))
}

/// Per-thread state for delta decoding.
#[derive(Debug, Default)]
pub struct ThreadDecoderState {
    pub prev_timestamp: u64,
    pub current_stack: Vec<u32>,
    /// Scratch buffer reused across decode calls to avoid per-sample allocation.
    /// Decoders build the new stack here, then swap with `current_stack` on success.
    scratch: Vec<u32>,
}

/// Decode a sample record from bytes and report which record shape was seen.
pub fn decode_sample_record_into<S: BuildHasher>(
    cursor: &mut ReadCursor,
    start_timestamp: u64,
    thread_states: &mut HashMap<(NativeThreadId, ProfileProcessId), ThreadDecoderState, S>,
    needs_swap: bool,
    out: &mut Vec<DecodedSample>,
) -> Result<DecodedRecordKind> {
    decode_sample_record_into_with_key(
        cursor,
        start_timestamp,
        thread_states,
        needs_swap,
        out,
        |thread_id, process_id| (thread_id, process_id),
    )
}

pub(crate) fn decode_sample_record_into_keyed<S: BuildHasher>(
    cursor: &mut ReadCursor,
    start_timestamp: u64,
    thread_states: &mut HashMap<ThreadKey, ThreadDecoderState, S>,
    needs_swap: bool,
    out: &mut Vec<DecodedSample>,
) -> Result<DecodedRecordKind> {
    decode_sample_record_into_with_key(
        cursor,
        start_timestamp,
        thread_states,
        needs_swap,
        out,
        ThreadKey::from_profile_ids,
    )
}

fn decode_sample_record_into_with_key<K, S, F>(
    cursor: &mut ReadCursor,
    start_timestamp: u64,
    thread_states: &mut HashMap<K, ThreadDecoderState, S>,
    needs_swap: bool,
    out: &mut Vec<DecodedSample>,
    key_from_wire: F,
) -> Result<DecodedRecordKind>
where
    K: Eq + Hash,
    S: BuildHasher,
    F: Fn(NativeThreadId, ProfileProcessId) -> K,
{
    let saved_pos = cursor.pos();
    out.clear();

    match decode_record(
        cursor,
        start_timestamp,
        thread_states,
        needs_swap,
        out,
        key_from_wire,
    ) {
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
fn decode_record<K, S, F>(
    cursor: &mut ReadCursor,
    start_timestamp: u64,
    thread_states: &mut HashMap<K, ThreadDecoderState, S>,
    needs_swap: bool,
    out: &mut Vec<DecodedSample>,
    key_from_wire: F,
) -> Result<DecodedRecordKind>
where
    K: Eq + Hash,
    S: BuildHasher,
    F: Fn(NativeThreadId, ProfileProcessId) -> K,
{
    let RecordPrefix {
        thread_id,
        process_id,
        encoding,
    } = RecordPrefix::decode(cursor, needs_swap)?;

    let key = key_from_wire(thread_id, process_id);
    if !thread_states.contains_key(&key) {
        thread_states
            .try_reserve(1)
            .map_err(|_| Error::ResourceLimit("thread state table"))?;
    }
    let state = thread_states
        .entry(key)
        .or_insert_with(|| ThreadDecoderState {
            prev_timestamp: start_timestamp,
            current_stack: Vec::new(),
            scratch: Vec::new(),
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
    thread_states: &mut HashMap<ThreadKey, ThreadDecoderState, S>,
    needs_swap: bool,
) -> Result<Vec<DecodedSample>> {
    let mut out = Vec::new();
    decode_sample_record_into_keyed(cursor, start_timestamp, thread_states, needs_swap, &mut out)?;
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
    thread_id: NativeThreadId,
    process_id: ProfileProcessId,
    status: StatusFlags,
    out: &mut Vec<DecodedSample>,
) -> Result<()> {
    let timestamp_us = state
        .prev_timestamp
        .checked_add(delta)
        .ok_or(Error::IntegerOverflow("sample timestamp"))?;
    out.try_reserve(1)
        .map_err(|_| Error::ResourceLimit("decoded sample"))?;
    std::mem::swap(&mut state.current_stack, &mut state.scratch);
    state.prev_timestamp = timestamp_us;
    out.push(DecodedSample {
        thread_id,
        process_id,
        timestamp_us,
        status,
    });
    Ok(())
}

/// Decode REPEAT (RLE) encoding.
///
/// Format: [count: varint][delta: varint, status: u8]... (repeated count times)
///
/// State is only committed (`prev_timestamp` updated) after all records are
/// successfully parsed, making this safe to retry on buffer-boundary errors.
fn decode_repeat(
    cursor: &mut ReadCursor,
    thread_id: NativeThreadId,
    process_id: ProfileProcessId,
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
    for _ in 0..count {
        let delta = varint::decode_u64(cursor)?;
        let status = StatusFlags::from_bits_truncate(cursor.read_u8()?);

        ts = ts
            .checked_add(delta)
            .ok_or(Error::IntegerOverflow("sample timestamp"))?;

        out.try_reserve(1)
            .map_err(|_| Error::ResourceLimit("decoded sample"))?;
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
        let frame = varint::decode_u32(cursor)?;
        out.try_reserve(1)
            .map_err(|_| Error::ResourceLimit("stack depth"))?;
        out.push(frame);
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
    thread_id: NativeThreadId,
    process_id: ProfileProcessId,
    state: &mut ThreadDecoderState,
    out: &mut Vec<DecodedSample>,
) -> Result<()> {
    let (delta, status) = decode_sample_header(cursor)?;

    let depth = validate_stack_count(varint::decode_u32(cursor)?)?;

    state.scratch.clear();
    read_varint_frames_into(cursor, &mut state.scratch, depth)?;

    commit_stack_sample(state, delta, thread_id, process_id, status, out)?;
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
    thread_id: NativeThreadId,
    process_id: ProfileProcessId,
    state: &mut ThreadDecoderState,
    out: &mut Vec<DecodedSample>,
) -> Result<()> {
    let (delta, status) = decode_sample_header(cursor)?;

    let shared_count = validate_stack_count(varint::decode_u32(cursor)?)?;
    let new_count = validate_stack_count(varint::decode_u32(cursor)?)?;

    // Reconstruct stack: new frames at top, shared frames from bottom of previous
    // Stacks are innermost-first, so:
    // Previous: [leaf, ..., shared_frames]
    // New: [new_leaf, ..., shared_frames from prev]
    let prev_len = state.current_stack.len();
    if shared_count > prev_len {
        return Err(Error::SharedFramesExceedStack {
            shared_count,
            stack_depth: prev_len,
        });
    }

    let shared_start = prev_len - shared_count;
    state.scratch.clear();
    let rebuilt_len = new_count
        .checked_add(shared_count)
        .ok_or(Error::IntegerOverflow("stack depth"))?;
    read_varint_frames_into(cursor, &mut state.scratch, new_count)?;
    state
        .scratch
        .try_reserve(rebuilt_len.saturating_sub(state.scratch.len()))
        .map_err(|_| Error::ResourceLimit("stack depth"))?;
    state
        .scratch
        .extend_from_slice(&state.current_stack[shared_start..]);

    commit_stack_sample(state, delta, thread_id, process_id, status, out)?;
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
    thread_id: NativeThreadId,
    process_id: ProfileProcessId,
    state: &mut ThreadDecoderState,
    out: &mut Vec<DecodedSample>,
) -> Result<()> {
    let (delta, status) = decode_sample_header(cursor)?;

    let pop_count = validate_stack_count(varint::decode_u32(cursor)?)?;
    let push_count = validate_stack_count(varint::decode_u32(cursor)?)?;

    if pop_count > state.current_stack.len() {
        return Err(Error::PopCountExceedsStack {
            pop_count,
            stack_depth: state.current_stack.len(),
        });
    }
    let keep_count = state.current_stack.len() - pop_count;
    state.scratch.clear();
    let rebuilt_len = push_count
        .checked_add(keep_count)
        .ok_or(Error::IntegerOverflow("stack depth"))?;
    read_varint_frames_into(cursor, &mut state.scratch, push_count)?;
    state
        .scratch
        .try_reserve(rebuilt_len.saturating_sub(state.scratch.len()))
        .map_err(|_| Error::ResourceLimit("stack depth"))?;
    state
        .scratch
        .extend_from_slice(&state.current_stack[pop_count..]);

    commit_stack_sample(state, delta, thread_id, process_id, status, out)?;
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EncodingChoice {
    Repeat,
    Full,
    Suffix { shared: usize },
    PopPush { pop: usize, shared: usize },
}

/// Compare two stacks and determine the best encoding.
///
#[inline]
#[must_use]
fn choose_encoding_choice(prev: &[u32], curr: &[u32]) -> EncodingChoice {
    // Empty previous -> must use FULL
    if prev.is_empty() {
        return EncodingChoice::Full;
    }

    // Identical stacks -> REPEAT
    if prev == curr {
        return EncodingChoice::Repeat;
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
        return EncodingChoice::Full;
    }

    let pop_count = prev_len - shared;

    // If only pushing (no pops), use SUFFIX
    if pop_count == 0 {
        return EncodingChoice::Suffix { shared };
    }

    // Only worth it if we save bytes (shared > overhead)
    // Heuristic: use POP_PUSH if shared >= 50% of smaller stack
    if shared * 2 >= min_len {
        return EncodingChoice::PopPush {
            pop: pop_count,
            shared,
        };
    }

    // Fall back to FULL
    EncodingChoice::Full
}

/// Encode a sample to bytes.
///
/// The encoder state should be looked up/created by (`thread_id`, `process_id`).
/// Caller should flush pending RLE before switching to a different encoding.
pub fn encode_sample(
    buf: &mut Vec<u8>,
    thread_id: NativeThreadId,
    process_id: ProfileProcessId,
    timestamp_delta: u64,
    status: StatusFlags,
    frames: &[u32],
    state: &mut ThreadEncoderState,
) -> Result<()> {
    let next_timestamp = state
        .prev_timestamp
        .checked_add(timestamp_delta)
        .ok_or(Error::IntegerOverflow("sample timestamp"))?;
    let encoding = choose_encoding_choice(&state.prev_stack, frames);
    if !matches!(encoding, EncodingChoice::Repeat) && frames.len() > state.prev_stack.len() {
        state
            .prev_stack
            .try_reserve(frames.len() - state.prev_stack.len())
            .map_err(|_| Error::ResourceLimit("stack depth"))?;
    }
    match encoding {
        EncodingChoice::Repeat => {
            if state.pending_rle.len() >= MAX_REPEAT_RUN_LEN {
                flush_rle(buf, thread_id, process_id, state)?;
            }
            state
                .pending_rle
                .try_reserve(1)
                .map_err(|_| Error::ResourceLimit("RLE sample count"))?;
            state.pending_rle.push((timestamp_delta, status));
            state.prev_timestamp = next_timestamp;
            return Ok(());
        }
        EncodingChoice::Full => {
            flush_rle(buf, thread_id, process_id, state)?;
            encode_full(
                buf,
                thread_id.as_u64(),
                process_id.as_u32(),
                timestamp_delta,
                status,
                frames,
            )?;
        }
        EncodingChoice::Suffix { shared } => {
            flush_rle(buf, thread_id, process_id, state)?;
            let new_count = frames.len() - shared;
            encode_suffix(
                buf,
                thread_id.as_u64(),
                process_id.as_u32(),
                timestamp_delta,
                status,
                shared,
                &frames[..new_count],
            )?;
        }
        EncodingChoice::PopPush { pop, shared } => {
            flush_rle(buf, thread_id, process_id, state)?;
            let push_count = frames.len() - shared;
            encode_pop_push(
                buf,
                thread_id.as_u64(),
                process_id.as_u32(),
                timestamp_delta,
                status,
                pop,
                &frames[..push_count],
            )?;
        }
    }

    state.prev_stack.clear();
    state.prev_stack.extend_from_slice(frames);
    state.prev_timestamp = next_timestamp;
    Ok(())
}

/// Flush pending RLE samples to buffer.
pub fn flush_rle(
    buf: &mut Vec<u8>,
    thread_id: NativeThreadId,
    process_id: ProfileProcessId,
    state: &mut ThreadEncoderState,
) -> Result<()> {
    if state.pending_rle.is_empty() {
        return Ok(());
    }

    let count = u32::try_from(state.pending_rle.len())
        .map_err(|_| Error::IntegerOverflow("RLE sample count"))?;
    let entries_size = state
        .pending_rle
        .len()
        .checked_mul(11)
        .ok_or(Error::IntegerOverflow("RLE byte length"))?;
    let record_size = RECORD_PREFIX_SIZE
        .checked_add(5)
        .and_then(|size| size.checked_add(entries_size))
        .ok_or(Error::IntegerOverflow("RLE byte length"))?;
    buf.try_reserve(record_size)
        .map_err(|_| Error::ResourceLimit("sample encoding buffer"))?;

    buf.extend_from_slice(&thread_id.as_u64().to_le_bytes());
    buf.extend_from_slice(&process_id.as_u32().to_le_bytes());
    buf.push(StackEncoding::Repeat.as_byte());

    varint::write_u32(buf, count);

    for &(delta, status) in &state.pending_rle {
        varint::write_u64(buf, delta);
        buf.push(status.bits());
    }

    // Note: prev_timestamp was already updated when samples were added to pending_rle
    state.pending_rle.clear();
    Ok(())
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
) -> Result<()> {
    let depth = u32::try_from(frames.len()).map_err(|_| Error::IntegerOverflow("stack depth"))?;
    reserve_stack_record(buf, frames.len(), 1)?;
    write_record_header(
        buf,
        thread_id,
        process_id,
        StackEncoding::Full,
        timestamp_delta,
        status,
    );
    varint::write_u32(buf, depth);
    write_varint_frames(buf, frames);
    Ok(())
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
) -> Result<()> {
    let shared_count =
        u32::try_from(shared_count).map_err(|_| Error::IntegerOverflow("shared frame count"))?;
    let new_count =
        u32::try_from(new_frames.len()).map_err(|_| Error::IntegerOverflow("new frame count"))?;
    reserve_stack_record(buf, new_frames.len(), 2)?;
    write_record_header(
        buf,
        thread_id,
        process_id,
        StackEncoding::Suffix,
        timestamp_delta,
        status,
    );
    varint::write_u32(buf, shared_count);
    varint::write_u32(buf, new_count);
    write_varint_frames(buf, new_frames);
    Ok(())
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
) -> Result<()> {
    let pop_count =
        u32::try_from(pop_count).map_err(|_| Error::IntegerOverflow("popped frame count"))?;
    let push_count = u32::try_from(new_frames.len())
        .map_err(|_| Error::IntegerOverflow("pushed frame count"))?;
    reserve_stack_record(buf, new_frames.len(), 2)?;
    write_record_header(
        buf,
        thread_id,
        process_id,
        StackEncoding::PopPush,
        timestamp_delta,
        status,
    );
    varint::write_u32(buf, pop_count);
    varint::write_u32(buf, push_count);
    write_varint_frames(buf, new_frames);
    Ok(())
}

fn reserve_stack_record(buf: &mut Vec<u8>, frame_count: usize, count_fields: usize) -> Result<()> {
    let frame_bytes = frame_count
        .checked_mul(5)
        .ok_or(Error::IntegerOverflow("sample record size"))?;
    let count_bytes = count_fields
        .checked_mul(5)
        .ok_or(Error::IntegerOverflow("sample record size"))?;
    let record_size = RECORD_PREFIX_SIZE
        .checked_add(11)
        .and_then(|size| size.checked_add(count_bytes))
        .and_then(|size| size.checked_add(frame_bytes))
        .ok_or(Error::IntegerOverflow("sample record size"))?;
    buf.try_reserve(record_size)
        .map_err(|_| Error::ResourceLimit("sample encoding buffer"))
}

#[cfg(test)]
mod tests {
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
        // Previous: [1, 2, 3] (innermost-first)
        // Current:  [4, 5, 2, 3] (adds 4, 5 at top, keeps 2, 3 at bottom)
        assert_eq!(
            choose_encoding_choice(&[1, 2, 3], &[4, 5, 2, 3]),
            EncodingChoice::PopPush { pop: 1, shared: 2 }
        );
    }

    #[test]
    fn test_choose_encoding_pure_suffix() {
        // Previous: [1, 2] (innermost-first)
        // Current:  [3, 1, 2] (adds 3 at top, keeps 1, 2)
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
        encode_full(&mut buf, 123, 1, 1000, StatusFlags::HAS_GIL, &frames).unwrap();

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
                status: StatusFlags::HAS_GIL,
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
            StatusFlags::HAS_GIL,
            &state.prev_stack,
        )
        .unwrap();

        // Repeated samples (RLE)
        state.pending_rle.push((100, StatusFlags::ON_CPU));
        state.pending_rle.push((100, StatusFlags::ON_CPU));
        state.pending_rle.push((100, StatusFlags::HAS_GIL));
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
                status: StatusFlags::HAS_GIL,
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
                status: StatusFlags::ON_CPU,
            }
        );
        assert_eq!(
            samples2[1],
            DecodedSample {
                thread_id: tid(123),
                process_id: pid(1),
                timestamp_us: 1200,
                status: StatusFlags::ON_CPU,
            }
        );
        assert_eq!(
            samples2[2],
            DecodedSample {
                thread_id: tid(123),
                process_id: pid(1),
                timestamp_us: 1300,
                status: StatusFlags::HAS_GIL,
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
        encode_full(&mut buf, 100, 1, 1000, StatusFlags::empty(), &[1, 2, 3]).unwrap();

        // Second sample: [4, 5, 2, 3] - keeps 2,3 at bottom, adds 4,5 at top
        // This should use SUFFIX encoding (shared=2, new=[4, 5])
        encode_suffix(&mut buf, 100, 1, 500, StatusFlags::HAS_GIL, 2, &[4, 5]).unwrap();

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
                status: StatusFlags::empty(),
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
                status: StatusFlags::HAS_GIL,
            }
        );
        assert_eq!(states[&thread_key(100)].current_stack, &[4, 5, 2, 3]);
    }

    #[test]
    fn test_pop_push_roundtrip() {
        // Test POP_PUSH encoding: remove frames from top, add new frames
        let mut buf = Vec::new();

        // First sample: [1, 2, 3, 4] (innermost-first)
        encode_full(&mut buf, 200, 1, 2000, StatusFlags::empty(), &[1, 2, 3, 4]).unwrap();

        // Second sample: [5, 6, 3, 4] - pops 1,2 from top, pushes 5,6
        // pop_count=2, new_frames=[5, 6], shared via bottom
        encode_pop_push(&mut buf, 200, 1, 300, StatusFlags::ON_CPU, 2, &[5, 6]).unwrap();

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
                status: StatusFlags::empty(),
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
                status: StatusFlags::ON_CPU,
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
            StatusFlags::empty(),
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
            StatusFlags::empty(),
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
            StatusFlags::empty(),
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
            StatusFlags::empty(),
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
        encode_full(&mut buf, 1, 1, 100, StatusFlags::empty(), &[]).unwrap();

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
                status: StatusFlags::empty(),
            }
        );
        assert!(states[&thread_key(1)].current_stack.is_empty());
    }

    #[test]
    fn rejects_timestamp_overflow() {
        let mut buf = Vec::new();
        encode_full(&mut buf, 1, 1, u64::MAX, StatusFlags::empty(), &[99]).unwrap();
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
        encode_full(&mut buf, 1, 1, 100, StatusFlags::empty(), &frames).unwrap();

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
                status: StatusFlags::empty(),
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

        encode_full(&mut buf, 1, 1, 100, StatusFlags::empty(), &[1, 2]).unwrap();
        encode_full(&mut buf, 2, 1, 200, StatusFlags::HAS_GIL, &[3, 4, 5]).unwrap();
        encode_full(&mut buf, 1, 1, 150, StatusFlags::ON_CPU, &[6, 7]).unwrap();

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
                status: StatusFlags::empty(),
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
                status: StatusFlags::HAS_GIL,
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
                status: StatusFlags::ON_CPU,
            }
        );
        assert_eq!(states[&thread_key(1)].current_stack, &[6, 7]);
    }

    #[test]
    fn test_suffix_error_on_invalid_shared_count() {
        // Create a SUFFIX record with shared_count > previous stack depth
        let mut buf = Vec::new();

        // First sample with 2 frames
        encode_full(&mut buf, 1, 1, 100, StatusFlags::empty(), &[1, 2]).unwrap();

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
        encode_full(&mut buf, 1, 1, 100, StatusFlags::empty(), &[1, 2]).unwrap();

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
        encode_full(&mut buf, 1, 1, 100, StatusFlags::empty(), &[10, 20, 30]).unwrap();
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
        encode_full(&mut buf, 1, 1, 1000, StatusFlags::empty(), &[1, 2, 3]).unwrap();
        let mut enc_state = ThreadEncoderState {
            prev_stack: vec![1, 2, 3],
            ..Default::default()
        };
        enc_state.pending_rle.push((100, StatusFlags::ON_CPU));
        enc_state.pending_rle.push((200, StatusFlags::HAS_GIL));
        enc_state.pending_rle.push((300, StatusFlags::empty()));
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
            StatusFlags::HAS_GIL,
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
                StatusFlags::HAS_GIL,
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

        assert!(cursor.is_empty());
    }
}
