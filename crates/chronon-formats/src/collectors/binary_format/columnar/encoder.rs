//! Accumulate samples into independent blocks, then compress and write them.

use rustc_hash::FxHashMap;
use std::hash::{Hash, Hasher};
use std::io::Write;

use super::super::error::{Error, Result};
use super::super::types::{DecodedSample, ProfileProcessId};
use super::super::varint;
use super::columns::pack_statuses;
use super::header::{BlockHeader, ColumnCodec, ColumnLayout, MAX_HEADER_SIZE};
use super::{
    StreamState, COLUMN_COUNT, COPY_STACK, DICTIONARY, EDITS, FRAMES, MAX_BLOCK_BYTES,
    MAX_BLOCK_SAMPLES, MAX_STACK_CACHE_ENTRIES, MAX_STACK_FRAMES, STATUSES, STREAMS,
    TARGET_BLOCK_BYTES, TIMESTAMPS,
};
use chronon_model::NativeThreadId;

// These buffers are only used when a block is flushed. Keep their handles off
// the collector's inline state so other collector variants stay compact.
#[derive(Default)]
struct EncodeBuffers {
    packed_statuses: Vec<u8>,
    output: Vec<u8>,
    header: Vec<u8>,
    compressed: Vec<u8>,
}

pub(in super::super) struct BlockEncoder {
    pub(super) columns: [Vec<u8>; COLUMN_COUNT],
    pub(super) frames: Vec<u32>,
    frame_width: usize,
    pub(super) full_stacks: FxHashMap<u64, (usize, usize)>,
    streams: FxHashMap<(NativeThreadId, ProfileProcessId), u32>,
    pub(super) states: Vec<StreamState>,
    pub(super) count: u32,
    pub(super) stack_frames: usize,
    base_timestamp: u64,
    interval: u64,
    compressor: Option<zstd::bulk::Compressor<'static>>,
    buffers: Box<EncodeBuffers>,
    write_failed: bool,
}

impl BlockEncoder {
    pub(in super::super) fn new(compression: bool) -> Result<Self> {
        Ok(Self {
            columns: std::array::from_fn(|_| Vec::new()),
            frames: Vec::new(),
            frame_width: 1,
            full_stacks: FxHashMap::default(),
            streams: FxHashMap::default(),
            states: Vec::new(),
            count: 0,
            stack_frames: 0,
            base_timestamp: 0,
            interval: 0,
            compressor: if compression {
                Some(zstd::bulk::Compressor::new(3)?)
            } else {
                None
            },
            buffers: Box::default(),
            write_failed: false,
        })
    }

    fn raw_size(&self) -> usize {
        self.columns.iter().map(Vec::len).sum::<usize>() + self.frames.len() * self.frame_width + 1
    }

    pub(in super::super) fn write_sample(
        &mut self,
        out: &mut impl Write,
        sample: DecodedSample,
        frames: &[u32],
        interval: u64,
    ) -> Result<()> {
        self.check_write_state()?;
        // Reserve enough room for a full stack, including a new dictionary entry.
        // A single unusually deep stack can exceed the usual block target.
        let maximum = frames
            .len()
            .checked_mul(4)
            .and_then(|n| n.checked_add(48))
            .ok_or(Error::IntegerOverflow("sample byte length"))?;
        if maximum > MAX_BLOCK_BYTES {
            return Err(Error::ResourceLimit("sample byte length"));
        }
        if (self.count != 0 && self.interval != interval)
            || self.count == MAX_BLOCK_SAMPLES
            || self.raw_size() >= TARGET_BLOCK_BYTES
            || self.stack_frames + frames.len() > MAX_STACK_FRAMES
            // A new index can widen every earlier frame in this block.
            || self.columns.iter().map(Vec::len).sum::<usize>()
                + self.frames.len() * 4
                + maximum > MAX_BLOCK_BYTES
        {
            self.flush(out)?;
        }
        if self.count == 0 {
            self.base_timestamp = sample.timestamp_us;
            self.interval = interval;
        }
        let key = (sample.thread_id, sample.process_id);
        let stream = match self.streams.entry(key) {
            std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let index = self.states.len() as u32;
                entry.insert(index);
                varint::write_u64(&mut self.columns[DICTIONARY], sample.thread_id.as_u64());
                varint::write_u32(&mut self.columns[DICTIONARY], sample.process_id.as_u32());
                self.states.push(StreamState {
                    thread_id: sample.thread_id,
                    process_id: sample.process_id,
                    timestamp: self.base_timestamp.wrapping_sub(interval),
                    stack: Vec::new(),
                    max_depth: 0,
                    initialized: false,
                });
                index
            }
        };
        let state = &mut self.states[stream as usize];
        varint::write_u32(&mut self.columns[STREAMS], stream);
        // Wrapping arithmetic is reversible over all u64 timestamps, including
        // out-of-order input and differences outside the signed integer range.
        let residual = sample
            .timestamp_us
            .wrapping_sub(state.timestamp)
            .wrapping_sub(interval) as i64;
        varint::write_u64(
            &mut self.columns[TIMESTAMPS],
            ((residual << 1) ^ (residual >> 63)) as u64,
        );
        self.columns[STATUSES].push(sample.status.bits() as u8);
        if state.initialized && state.stack == frames {
            varint::write_u32(&mut self.columns[EDITS], 0);
        } else {
            self.stack_frames += frames.len().saturating_sub(state.max_depth);
            state.max_depth = state.max_depth.max(frames.len());
            let shared = shared_prefix(&state.stack, frames);
            // Only consider complete stacks. Prefix edits already avoid copying
            // shared roots. Stop probing high-churn blocks after 256 candidates.
            let existing = if shared == 0
                && frames.len() >= 8
                && self.full_stacks.len() < MAX_STACK_CACHE_ENTRIES
            {
                find_or_remember_stack(frames, &self.frames, &mut self.full_stacks)
            } else {
                None
            };
            if let Some((start, len)) = existing {
                varint::write_u32(&mut self.columns[EDITS], COPY_STACK);
                varint::write_u32(&mut self.columns[EDITS], start as u32);
                varint::write_u32(&mut self.columns[EDITS], len as u32);
            } else {
                varint::write_u32(&mut self.columns[EDITS], shared as u32 + 1);
                varint::write_u32(&mut self.columns[EDITS], (frames.len() - shared) as u32);
                let added = &frames[shared..];
                self.frames.extend_from_slice(added);
                let highest = added.iter().copied().max().unwrap_or(0);
                let width = (32 - highest.leading_zeros()).max(1).div_ceil(8) as usize;
                self.frame_width = self.frame_width.max(width);
            }
            state.stack.truncate(shared);
            state.stack.extend_from_slice(&frames[shared..]);
        }
        state.timestamp = sample.timestamp_us;
        state.initialized = true;
        self.count += 1;
        Ok(())
    }

    pub(in super::super) fn flush(&mut self, out: &mut impl Write) -> Result<()> {
        self.check_write_state()?;
        if self.count == 0 {
            return Ok(());
        }
        let frames = &mut self.columns[FRAMES];
        frames.clear();
        if !self.frames.is_empty() {
            frames.push(self.frame_width as u8);
            for plane in 0..self.frame_width {
                frames.extend(self.frames.iter().map(|frame| (frame >> (plane * 8)) as u8));
            }
        }
        pack_statuses(&self.columns[STATUSES], &mut self.buffers.packed_statuses);
        self.buffers.output.clear();
        // Reserve header space before the payloads. Right-align the compact
        // header afterward, so one write needs no copy of the block payload.
        self.buffers.output.resize(MAX_HEADER_SIZE, 0);
        let mut header = BlockHeader {
            base: self.base_timestamp,
            interval: self.interval,
            count: self.count,
            streams: self.states.len() as u32,
            columns: [ColumnLayout::default(); COLUMN_COUNT],
        };
        if let Some(compressor) = &mut self.compressor {
            compressor.set_parameter(zstd::zstd_safe::CParameter::CompressionLevel(3))?;
        }
        for (i, column) in self.columns.iter().enumerate() {
            let column = if i == STATUSES {
                &self.buffers.packed_statuses
            } else {
                column
            };
            let (stored, codec) = if column.len() > 1
                && column.iter().all(|byte| *byte == column[0])
            {
                (&column[..1], ColumnCodec::Constant)
            } else if let Some(compressor) = &mut self.compressor {
                self.buffers.compressed.clear();
                self.buffers
                    .compressed
                    .reserve(zstd::zstd_safe::compress_bound(column.len()));
                if i == FRAMES {
                    let level =
                        frame_compression_level(column, compressor, &mut self.buffers.compressed)?;
                    compressor
                        .set_parameter(zstd::zstd_safe::CParameter::CompressionLevel(level))?;
                    self.buffers.compressed.clear();
                }
                compressor.compress_to_buffer(column, &mut self.buffers.compressed)?;
                if self.buffers.compressed.len() < column.len() {
                    (self.buffers.compressed.as_slice(), ColumnCodec::Zstd)
                } else {
                    (column.as_slice(), ColumnCodec::Raw)
                }
            } else {
                (column.as_slice(), ColumnCodec::Raw)
            };
            header.columns[i] = ColumnLayout {
                raw: column.len(),
                stored: stored.len(),
                codec,
            };
            self.buffers.output.extend_from_slice(stored);
        }
        header.encode(&mut self.buffers.header);
        let start = MAX_HEADER_SIZE - self.buffers.header.len();
        self.buffers.output[start..MAX_HEADER_SIZE].copy_from_slice(&self.buffers.header);
        if let Err(error) = out.write_all(&self.buffers.output[start..]) {
            self.write_failed = true;
            return Err(error.into());
        }
        for column in &mut self.columns {
            column.clear();
        }
        self.frames.clear();
        self.full_stacks.clear();
        self.frame_width = 1;
        self.streams.clear();
        self.states.clear();
        self.count = 0;
        self.stack_frames = 0;
        Ok(())
    }

    fn check_write_state(&self) -> Result<()> {
        if self.write_failed {
            return Err(std::io::Error::other("sample block write previously failed").into());
        }
        Ok(())
    }
}

// Probe with a small fingerprint, then compare every frame before reuse.
// A collision only misses an optimization. It cannot select the wrong stack.
// A new entry records the range the caller must append before another lookup.
fn find_or_remember_stack(
    frames: &[u32],
    encoded: &[u32],
    cache: &mut FxHashMap<u64, (usize, usize)>,
) -> Option<(usize, usize)> {
    let mut hash = rustc_hash::FxHasher::default();
    (
        frames.len(),
        frames[0],
        frames[frames.len() / 2],
        frames[frames.len() - 1],
    )
        .hash(&mut hash);
    match cache.entry(hash.finish()) {
        std::collections::hash_map::Entry::Occupied(entry) => {
            let &(start, len) = entry.get();
            (encoded[start..start + len] == *frames).then_some((start, len))
        }
        std::collections::hash_map::Entry::Vacant(entry) => {
            entry.insert((encoded.len(), frames.len()));
            None
        }
    }
}

// Probe both halves of every byte plane. Use the faster compressor only when
// most probe bytes remain and level 3 saves less than 1%. Low-entropy probes
// keep level 3: long periodic stacks benefit from its larger match search.
fn frame_compression_level(
    column: &[u8],
    compressor: &mut zstd::bulk::Compressor<'_>,
    scratch: &mut Vec<u8>,
) -> Result<i32> {
    if column.len() < 64 * 1024 {
        return Ok(3);
    }
    let width = usize::from(column[0]);
    let plane_len = (column.len() - 1) / width;
    let mut probe = [0; 8 * 1024];
    let mut size = 0;
    for plane in 0..width {
        for offset in [0, plane_len / 2] {
            let start = 1 + plane * plane_len + offset;
            probe[size..size + 1024].copy_from_slice(&column[start..start + 1024]);
            size += 1024;
        }
    }
    compressor.set_parameter(zstd::zstd_safe::CParameter::CompressionLevel(1))?;
    scratch.clear();
    compressor.compress_to_buffer(&probe[..size], scratch)?;
    let fast_size = scratch.len();
    if fast_size < size * 3 / 4 {
        return Ok(3);
    }
    compressor.set_parameter(zstd::zstd_safe::CParameter::CompressionLevel(3))?;
    scratch.clear();
    compressor.compress_to_buffer(&probe[..size], scratch)?;
    Ok(if scratch.len() + fast_size / 100 < fast_size {
        3
    } else {
        1
    })
}

// Compare fixed-size slices so the compiler can compare several frame indices
// at once. Only the first differing chunk needs a frame-by-frame search.
pub(super) fn shared_prefix(previous: &[u32], current: &[u32]) -> usize {
    let limit = previous.len().min(current.len());
    let mut shared = 0;
    while shared + 8 <= limit && previous[shared..shared + 8] == current[shared..shared + 8] {
        shared += 8;
    }
    shared
        + previous[shared..limit]
            .iter()
            .zip(&current[shared..limit])
            .take_while(|(a, b)| a == b)
            .count()
}
