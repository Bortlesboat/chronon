//! Frame-cache lookup, continuation, and publication.

use super::chain::{FrameChainTermination, FrameWalker, WalkStart};
use super::chunks::copy_stack_chunks;
use super::parsing::parse_frame_object_or_snapshot;
use crate::cache::FrameCacheExtension;
use crate::types::frame::{EntryFrameState, FrameCacheAnchor, FrameList, FrameWalkContext};
use crate::{Error, ProcessMemory, Result};
use chronon_process::capture::ThreadCapture;
use chronon_process::{debug_log, RemoteRead};
use chronon_python_engine::constants::FRAME_CACHE_MAX_FRAMES;
use chronon_python_engine::{FrameAddr, ThreadStateAddr};
use std::rc::Rc;

pub(super) fn refresh_cached_top(
    cached: Rc<Vec<chronon_python_engine::FrameInfo>>,
    current: Option<chronon_python_engine::FrameInfo>,
) -> FrameList {
    if let Some(mut current) = current {
        current.entry_frame = cached[0].entry_frame;
        return if cached.len() > 1 {
            FrameList::chain(vec![current], cached, 1)
        } else {
            FrameList::owned(vec![current])
        };
    }

    if cached.len() <= 1 {
        return FrameList::default();
    }

    let dropped_entry = cached[0].entry_frame;
    let next_real = cached[1..]
        .iter()
        .position(|frame| !frame.is_synthetic())
        .map(|index| index + 1);
    match next_real {
        Some(index)
            if dropped_entry != EntryFrameState::NONE
                && cached[index].entry_frame == EntryFrameState::NONE =>
        {
            let mut fresh = cached[1..index].to_vec();
            let mut promoted = cached[index].clone();
            promoted.entry_frame = dropped_entry;
            fresh.push(promoted);
            FrameList::chain(fresh, cached, index + 1)
        }
        _ => FrameList::chain(Vec::new(), cached, 1),
    }
}

pub(super) fn read_frame_cache_anchor<P: ProcessMemory>(
    process: &P,
    tstate: ThreadStateAddr,
    frame_offset: chronon_process::StructOffset,
    sequence_offset: chronon_process::StructOffset,
) -> Result<(FrameCacheAnchor, u64)> {
    let frame_address = tstate
        .as_remote()
        .checked_offset(frame_offset)
        .ok_or(Error::IntegerOverflow("frame-cache marker address"))?;
    let word_size = std::mem::size_of::<usize>();
    if sequence_offset.as_usize() == frame_offset.as_usize() + word_size {
        return Ok(process
            .read_value::<[usize; 2]>(frame_address)
            .map(|[frame, sequence]| {
                (
                    FrameCacheAnchor {
                        frame: FrameAddr::new(frame),
                        sequence,
                    },
                    1,
                )
            })?);
    }

    let sequence_address = tstate
        .as_remote()
        .checked_offset(sequence_offset)
        .ok_or(Error::IntegerOverflow("frame-cache sequence address"))?;
    let mut frame_bytes = [0; std::mem::size_of::<usize>()];
    let mut sequence_bytes = [0; std::mem::size_of::<usize>()];
    let mut reads = [
        RemoteRead::new(frame_address, &mut frame_bytes),
        RemoteRead::new(sequence_address, &mut sequence_bytes),
    ];
    process.read_vectored(&mut reads)?;
    Ok((
        FrameCacheAnchor {
            frame: FrameAddr::new(usize::from_ne_bytes(frame_bytes)),
            sequence: usize::from_ne_bytes(sequence_bytes),
        },
        2,
    ))
}

impl<'a, P: ProcessMemory, C: ThreadCapture, S> FrameWalker<'a, P, C, S> {
    fn frame_cache_anchor_matches(&mut self) -> bool {
        let offsets = self.unwinder.core.debug_offsets.thread_state;
        let (Some(frame_offset), Some(sequence_offset), Some(expected)) = (
            offsets.last_profiled_frame,
            offsets.last_profiled_frame_seq,
            self.ctx.frame_cache_anchor,
        ) else {
            return false;
        };

        let word_size = std::mem::size_of::<usize>();
        match read_frame_cache_anchor(
            &self.unwinder.core.handle,
            self.owner_tstate,
            frame_offset,
            sequence_offset,
        ) {
            Ok((anchor, reads)) => {
                self.unwinder
                    .core
                    .record_memory_reads(reads, (2 * word_size) as u64);
                anchor == expected
            }
            Err(error) => {
                tracing::debug!(
                    error = %error,
                    tstate = format_args!("0x{:x}", self.owner_tstate.as_usize()),
                    "failed to re-read frame-cache anchor"
                );
                false
            }
        }
    }

    fn try_full_cache_hit(&mut self) -> Result<Option<FrameList>> {
        let frame_addr = self.ctx.initial_frame;
        let Some(anchor) = self.ctx.frame_cache_anchor else {
            return Ok(None);
        };
        let cached = self.unwinder.frame_cache().and_then(|cache| {
            cache.full_candidate(self.ctx.thread_id, self.owner_tstate, frame_addr, anchor)
        });
        let Some(cached_rc) = cached else {
            return Ok(None);
        };

        // Re-read current frame for updated line numbers (parent frames are stable).
        let parsed = parse_frame_object_or_snapshot(
            self.unwinder,
            frame_addr,
            self.top_frame_snapshot.as_ref(),
        )?;
        if !self.frame_cache_anchor_matches() {
            return Ok(None);
        }

        if let Some(cache) = self.unwinder.frame_cache_mut() {
            cache.record_full_hit(cached_rc.len());
        }

        Ok(Some(refresh_cached_top(
            cached_rc,
            parsed.frame_result.ok(),
        )))
    }

    /// Extend from the cache or walk from the matched frame's caller.
    ///
    /// Returns `Ok(false)` when the continuation is incomplete and the sample
    /// must be rejected.
    fn extend_from_cache_or_walk(&mut self, walk_resume_addr: FrameAddr) -> Result<bool> {
        let original_ctx = self.ctx;
        let cache_hit = if let Some(anchor) = original_ctx.frame_cache_anchor {
            let candidate = self.unwinder.frame_cache().and_then(|cache| {
                cache.partial_candidate(original_ctx.thread_id, self.owner_tstate, anchor)
            });
            if let Some(candidate) = candidate.filter(|_| self.frame_cache_anchor_matches()) {
                self.unwinder.frame_cache_mut().and_then(|cache| {
                    cache.extend_candidate(
                        candidate,
                        FrameCacheExtension {
                            frames: &mut self.frame_info,
                            frame_addrs: &mut self.frame_addrs,
                            current_group_start: self.current_group_start,
                        },
                        FRAME_CACHE_MAX_FRAMES,
                    )
                })
            } else {
                None
            }
        } else {
            None
        };
        if cache_hit.is_some() {
            return Ok(true);
        }
        self.record_cache_miss();

        // The primary walk already recorded the matched frame, so a cache miss
        // resumes from its caller. NULL means the matched frame was the base.
        if walk_resume_addr.is_null() {
            return Ok(true);
        }

        self.ctx = FrameWalkContext {
            initial_frame: walk_resume_addr,
            frame_cache_anchor: None,
            max_addrs: FRAME_CACHE_MAX_FRAMES,
            ..original_ctx
        };
        let top_frame_snapshot = self.top_frame_snapshot.take();
        let chain_result = self.walk_chain(WalkStart::ContinueCurrentGroup);
        self.top_frame_snapshot = top_frame_snapshot;
        self.ctx = original_ctx;
        let chain_result = chain_result?;

        if chain_result.is_incomplete() {
            debug_log!(
                "Continuation walk rejected",
                "FrameWalker::extend_from_cache_or_walk: continuation walk incomplete - sample rejected"
            );
            return Ok(false);
        }

        Ok(true)
    }

    fn record_cache_miss(&mut self) {
        if let Some(cache) = self.unwinder.frame_cache_mut() {
            cache.record_miss();
        }
    }

    pub(super) fn collect_with_cache(mut self) -> Result<FrameList> {
        let frame_addr = self.ctx.initial_frame;
        let thread_id = self.ctx.thread_id;
        debug_log!(
            "Cached collect start",
            "FrameWalker::collect_with_cache: frame_addr=0x{:x}, base_frame=0x{:x}, gc_frame=0x{:x}, last_profiled_frame=0x{:x}, thread_id={}",
            frame_addr.as_usize(),
            self.ctx.base_frame.as_usize(),
            self.ctx.gc_frame.as_usize(),
            self.ctx
                .frame_cache_anchor
                .map_or(0, |anchor| anchor.frame.as_usize()),
            thread_id
        );

        match self.try_full_cache_hit()? {
            Some(frame_list) => {
                debug_log!(
                    "Full cache hit",
                    "FrameWalker::collect_with_cache: full cache hit"
                );
                return Ok(frame_list);
            }
            None => {
                debug_log!(
                    "Cache miss",
                    "FrameWalker::collect_with_cache: cache miss, processing frame chain"
                );
            }
        }

        if self.chunks.is_empty() {
            match copy_stack_chunks(self.unwinder, self.owner_tstate) {
                Ok(chunks) => self.chunks = chunks,
                Err(error) => {
                    tracing::debug!(
                        error = %error,
                        "failed to snapshot stack chunks after frame-cache miss; falling back to live frame reads"
                    );
                }
            }
        }
        self.frame_addrs.reserve_exact(FRAME_CACHE_MAX_FRAMES);
        self.ctx.max_addrs = FRAME_CACHE_MAX_FRAMES;

        let chain_result = self.walk_chain(WalkStart::Fresh)?;
        // A specified base frame that was not reached indicates missing or
        // inconsistent memory, so do not cache or return the partial sample.
        if chain_result.is_incomplete() {
            self.record_cache_miss();
            debug_log!(
                "Incomplete walk rejected",
                "FrameWalker::collect_with_cache: incomplete walk - sample rejected"
            );
            return Ok(FrameList::default());
        }

        let walk_resume_addr = if let FrameChainTermination::StoppedAtCachedFrame {
            walk_resume_addr,
        } = chain_result
        {
            Some(walk_resume_addr)
        } else {
            None
        };
        if let Some(walk_resume_addr) = walk_resume_addr {
            if !self.extend_from_cache_or_walk(walk_resume_addr)? {
                return Ok(FrameList::default());
            }
        } else {
            self.record_cache_miss();
        }

        // The completed walk is safe to publish through the frame cache.
        if let Some(cache) = self.unwinder.frame_cache_mut() {
            let anchor = self.ctx.frame_cache_anchor.ok_or_else(|| {
                Error::InvalidData("frame cache is enabled without an anchor".to_string())
            })?;
            let chain_result = chain_result
                .seal(self.frame_info, self.frame_addrs)
                .ok_or_else(|| {
                    Error::InvalidData("cannot cache an incomplete frame chain".to_string())
                })?;
            let rc = cache.store_chain_with_anchor(
                thread_id,
                self.owner_tstate,
                anchor.sequence,
                chain_result,
            );
            Ok(FrameList::from_cache(rc))
        } else {
            Ok(FrameList::owned(self.frame_info))
        }
    }
}
