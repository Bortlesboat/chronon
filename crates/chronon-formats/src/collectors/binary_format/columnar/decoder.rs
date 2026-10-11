//! Decode prepared block columns into stream stacks and bounded replay batches.

use super::super::error::{Error, Result};
use super::super::types::{
    DecodedSample, ProfileProcessId, RepeatRunRef, ReplayRecordRef, SampleRef,
};
use super::columns::DecodedColumns;
use super::header::BlockHeader;
use super::{
    DecodedRecordKind, StreamState, COPY_STACK, MAX_CACHED_FRAMES, MAX_REPEAT_RUN_LEN,
    MAX_STACK_CACHE_ENTRIES, MAX_STACK_FRAMES,
};
use chronon_model::{NativeThreadId, ThreadStatus};
use rustc_hash::FxHashMap;
use std::io::Read;

pub(in super::super) struct BlockDecoder {
    input: Box<dyn Read>,
    columns: DecodedColumns,
    states: Vec<StreamState>,
    remaining: u32,
    total_remaining: u32,
    interval: u64,
    frame_count: u32,
    compression: bool,
    // A decoded batch belongs to one stream and shares its unchanged stack.
    // Sample iteration consumes the batch before decoding another record.
    current_stream: usize,
    decoded: Vec<DecodedSample>,
    decoded_pos: usize,
    pub(super) stack_cache: FxHashMap<(usize, usize), Vec<u32>>,
    pub(super) cached_frames: usize,
    pub(super) stack_frames: usize,
}

impl BlockDecoder {
    pub(in super::super) fn new(
        input: Box<dyn Read>,
        sample_count: u32,
        frame_count: u32,
        compression: bool,
    ) -> Result<Self> {
        Ok(Self {
            input,
            columns: DecodedColumns::new()?,
            states: Vec::new(),
            remaining: 0,
            total_remaining: sample_count,
            interval: 0,
            frame_count,
            compression,
            current_stream: 0,
            decoded: Vec::new(),
            decoded_pos: 0,
            stack_cache: FxHashMap::default(),
            cached_frames: 0,
            stack_frames: 0,
        })
    }

    #[cold]
    fn load_block(&mut self) -> Result<bool> {
        if !self.columns.exhausted() {
            return Err(Error::InvalidLayout("trailing column data"));
        }
        let Some(header) = BlockHeader::read(&mut *self.input)? else {
            return if self.total_remaining == 0 {
                Ok(false)
            } else {
                Err(Error::UnexpectedEof)
            };
        };
        header.validate(self.total_remaining, self.compression)?;
        self.interval = header.interval;
        self.columns.load(&mut *self.input, &header)?;
        self.states.clear();
        self.stack_cache.clear();
        self.cached_frames = 0;
        self.stack_frames = 0;
        let mut identities = rustc_hash::FxHashSet::with_capacity_and_hasher(
            header.streams as usize,
            Default::default(),
        );
        for _ in 0..header.streams {
            let raw_tid = self.columns.dictionary.read_u64()?;
            let thread_id = NativeThreadId::try_from(raw_tid)
                .map_err(|_| Error::InvalidThreadId { value: raw_tid })?;
            let process_id = ProfileProcessId::from_wire(self.columns.dictionary.read_u32()?)?;
            if !identities.insert((thread_id, process_id)) {
                return Err(Error::InvalidLayout("duplicate stream identity"));
            }
            self.states.push(StreamState {
                thread_id,
                process_id,
                timestamp: header.base.wrapping_sub(self.interval),
                stack: Vec::new(),
                max_depth: 0,
                initialized: false,
            });
        }
        if !self.columns.dictionary.exhausted() {
            return Err(Error::InvalidLayout("trailing stream dictionary data"));
        }
        self.remaining = header.count;
        Ok(true)
    }

    fn decode_one(&mut self) -> Result<DecodedRecordKind> {
        let stream = self.columns.streams.read_u32()? as usize;
        let stream_count = self.states.len() as u32;
        let state = self
            .states
            .get_mut(stream)
            .ok_or(Error::InvalidStreamIndex {
                index: stream as u32,
                count: stream_count,
            })?;
        let encoded = self.columns.timestamps.read_u64()?;
        let residual = ((encoded >> 1) as i64) ^ -((encoded & 1) as i64);
        let timestamp = state
            .timestamp
            .wrapping_add(self.interval)
            .wrapping_add(residual as u64);
        let status =
            ThreadStatus::from_bits_truncate(u32::from(self.columns.statuses.read_byte()?));
        let edit = self.columns.edits.read_u32()?;
        if edit == 0 {
            if !state.initialized {
                return Err(Error::InvalidLayout("repeat before first stack"));
            }
        } else if edit == COPY_STACK {
            let start = self.columns.edits.read_u32()? as usize;
            let len = self.columns.edits.read_u32()? as usize;
            let frames = self.columns.frames.history(start, len)?;
            account_stack_growth(&mut self.stack_frames, &mut state.max_depth, len)?;
            state.stack.clear();
            if let Some(cached) = self.stack_cache.get(&(start, len)) {
                state.stack.extend_from_slice(cached);
            } else {
                frames.append_to(&mut state.stack, self.frame_count)?;
                if self.stack_cache.len() < MAX_STACK_CACHE_ENTRIES
                    && len <= MAX_CACHED_FRAMES - self.cached_frames
                {
                    self.stack_cache.insert((start, len), state.stack.clone());
                    self.cached_frames += len;
                }
            }
        } else {
            let shared = (edit - 1) as usize;
            if shared > state.stack.len() {
                return Err(Error::SharedFramesExceedStack {
                    shared_count: shared,
                    stack_depth: state.stack.len(),
                });
            }
            let added = self.columns.edits.read_u32()? as usize;
            let depth = shared
                .checked_add(added)
                .ok_or(Error::ResourceLimit("decoded stack frames"))?;
            account_stack_growth(&mut self.stack_frames, &mut state.max_depth, depth)?;
            state.stack.truncate(shared);
            self.columns
                .frames
                .append(&mut state.stack, added, self.frame_count)?;
        }
        state.initialized = true;
        state.timestamp = timestamp;
        self.current_stream = stream;
        self.decoded.push(DecodedSample {
            thread_id: state.thread_id,
            process_id: state.process_id,
            timestamp_us: timestamp,
            status,
        });
        self.remaining -= 1;
        self.total_remaining -= 1;
        if self.remaining == 0 && !self.columns.exhausted() {
            return Err(Error::InvalidLayout("trailing column data"));
        }
        Ok(if edit == 0 {
            DecodedRecordKind::Repeat
        } else {
            DecodedRecordKind::Single
        })
    }

    #[inline(always)]
    pub(in super::super) fn decode_next_record(&mut self) -> Option<Result<DecodedRecordKind>> {
        self.decoded.clear();
        self.decoded_pos = 0;
        if self.remaining == 0 {
            match self.load_block() {
                Ok(true) => {}
                Ok(false) => return None,
                Err(error) => return Some(Err(error)),
            }
        }
        Some(self.decode_record())
    }

    fn decode_record(&mut self) -> Result<DecodedRecordKind> {
        if matches!(self.decode_one()?, DecodedRecordKind::Single) {
            return Ok(DecodedRecordKind::Single);
        }
        while self.remaining > 0
            && self.decoded.len() < MAX_REPEAT_RUN_LEN
            && self.columns.streams.peek_u32()? as usize == self.current_stream
            && self.columns.edits.peek_u32()? == 0
        {
            self.decode_one()?;
        }
        Ok(DecodedRecordKind::Repeat)
    }

    pub(in super::super) fn record(&self, kind: DecodedRecordKind) -> ReplayRecordRef<'_> {
        let first = &self.decoded[0];
        let frames = &self.states[self.current_stream].stack;
        match kind {
            DecodedRecordKind::Single => ReplayRecordRef::Sample(SampleRef {
                thread_id: first.thread_id,
                process_id: first.process_id,
                timestamp_us: first.timestamp_us,
                status: first.status,
                frames,
            }),
            DecodedRecordKind::Repeat => ReplayRecordRef::Repeat(RepeatRunRef {
                thread_id: first.thread_id,
                process_id: first.process_id,
                frames,
                entries: &self.decoded,
            }),
        }
    }

    #[inline]
    pub(in super::super) fn next_sample(&mut self) -> Option<Result<SampleRef<'_>>> {
        if self.decoded_pos == self.decoded.len() {
            if let Err(error) = self.decode_next_record()? {
                return Some(Err(error));
            }
        }
        let sample = self.decoded[self.decoded_pos];
        self.decoded_pos += 1;
        Some(Ok(SampleRef {
            thread_id: sample.thread_id,
            process_id: sample.process_id,
            timestamp_us: sample.timestamp_us,
            status: sample.status,
            frames: &self.states[self.current_stream].stack,
        }))
    }
}

fn account_stack_growth(total: &mut usize, peak: &mut usize, next: usize) -> Result<()> {
    let additional = next.saturating_sub(*peak);
    if additional > MAX_STACK_FRAMES - *total {
        return Err(Error::ResourceLimit("decoded stack frames"));
    }
    // Account for growth before decoding so errors cannot leave allocation outside the budget.
    *total += additional;
    *peak = (*peak).max(next);
    Ok(())
}
