//! Frame-cache lookup, continuation, and publication.

use super::chain::{FrameChainTermination, FrameWalker, WalkStart};
use super::chunks::copy_stack_chunks;
use super::parsing::parse_frame_object_or_snapshot;
use crate::cache::FrameCacheExtension;
use crate::types::frame::{EntryFrameAddrs, FrameCacheAnchor, FrameList, FrameWalkContext};
use crate::{Error, ProcessMemory, Result};
use chronon_process::capture::ThreadCapture;
use chronon_process::{debug_log, RemoteRead};
use chronon_python_engine::constants::FRAME_CACHE_MAX_FRAMES;
use chronon_python_engine::{FrameAddr, ThreadStateAddr};

pub(super) fn entry_frame_addrs_after_top_refresh(
    cached_frames: &[chronon_python_engine::FrameInfo],
    entry_frame_addrs: EntryFrameAddrs,
    top_frame_retained: bool,
) -> Option<EntryFrameAddrs> {
    if top_frame_retained {
        return Some(entry_frame_addrs);
    }
    if cached_frames.is_empty() {
        return None;
    }

    let dropped_group =
        cached_frames.len() == 1 || cached_frames.get(1).is_some_and(|frame| frame.is_entry);
    if dropped_group {
        return entry_frame_addrs.drop_first();
    }
    Some(entry_frame_addrs)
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

    fn try_full_cache_hit(&mut self) -> Result<Option<(FrameList, EntryFrameAddrs)>> {
        let frame_addr = self.ctx.initial_frame;
        let Some(anchor) = self.ctx.frame_cache_anchor else {
            return Ok(None);
        };
        let cached = self.unwinder.frame_cache().and_then(|cache| {
            cache.full_candidate_with_entries(
                self.ctx.thread_id,
                self.owner_tstate,
                frame_addr,
                anchor,
            )
        });
        let Some((cached_rc, entry_frame_addrs)) = cached else {
            return Ok(None);
        };

        // Re-read current frame for updated line numbers (parent frames are stable).
        let parsed = parse_frame_object_or_snapshot(
            self.unwinder,
            frame_addr,
            false,
            self.top_frame_snapshot.as_ref(),
        )?;
        if !self.frame_cache_anchor_matches() {
            return Ok(None);
        }

        let current_frame = parsed.frame_result.ok();
        let entry_frame_addrs = if self.collect_entry_frames {
            let Some(entry_frame_addrs) = entry_frame_addrs_after_top_refresh(
                &cached_rc,
                entry_frame_addrs,
                current_frame.is_some(),
            ) else {
                return Ok(None);
            };
            entry_frame_addrs
        } else {
            EntryFrameAddrs::default()
        };

        if let Some(cache) = self.unwinder.frame_cache_mut() {
            cache.record_full_hit(cached_rc.len());
        }

        let result = if let Some(current_frame) = current_frame {
            if cached_rc.len() > 1 {
                FrameList::chain(vec![current_frame], cached_rc, 1)
            } else {
                FrameList::owned(vec![current_frame])
            }
        } else if cached_rc.len() > 1 {
            FrameList::chain(vec![], cached_rc, 1)
        } else {
            FrameList::default()
        };

        Ok(Some((result, entry_frame_addrs)))
    }

    /// Extend from the cache or walk from the matched frame's caller.
    ///
    /// Returns `Ok(false)` when the continuation is incomplete and the sample
    /// must be rejected.
    fn extend_from_cache_or_walk(&mut self, walk_resume_addr: FrameAddr) -> Result<bool> {
        let original_ctx = self.ctx;
        let cache_hit = if let Some(anchor) = original_ctx.frame_cache_anchor {
            let local_candidate = self.unwinder.frame_cache().is_some_and(|cache| {
                cache.has_partial_candidate(original_ctx.thread_id, self.owner_tstate, anchor)
            });
            if local_candidate && self.frame_cache_anchor_matches() {
                self.unwinder.frame_cache_mut().and_then(|cache| {
                    cache.extend_above_with_entries(
                        original_ctx.thread_id,
                        self.owner_tstate,
                        anchor,
                        FrameCacheExtension {
                            frames: &mut self.frame_info,
                            frame_addrs: &mut self.frame_addrs,
                            entry_frame_addrs: &mut self.entry_frame_addrs,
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

    pub(super) fn collect_with_cache(mut self) -> Result<(FrameList, EntryFrameAddrs)> {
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
            Some((frame_list, entry_frame_addrs)) => {
                debug_log!(
                    "Full cache hit",
                    "FrameWalker::collect_with_cache: full cache hit"
                );
                return Ok((frame_list, entry_frame_addrs));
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
            return Ok((FrameList::default(), EntryFrameAddrs::default()));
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
                return Ok((FrameList::default(), EntryFrameAddrs::default()));
            }
        } else {
            self.record_cache_miss();
        }

        // The completed walk is safe to publish through the frame cache.
        if let Some(cache) = self.unwinder.frame_cache_mut() {
            let anchor = self.ctx.frame_cache_anchor.ok_or_else(|| {
                Error::InvalidData("frame cache is enabled without an anchor".to_string())
            })?;
            let entry_frame_addrs = EntryFrameAddrs::from(self.entry_frame_addrs);
            let chain_result = chain_result
                .seal(self.frame_info, self.frame_addrs, entry_frame_addrs.clone())
                .ok_or_else(|| {
                    Error::InvalidData("cannot cache an incomplete frame chain".to_string())
                })?;
            let rc = cache.store_chain_with_anchor(
                thread_id,
                self.owner_tstate,
                anchor.sequence,
                chain_result,
            );
            Ok((FrameList::from_cache(rc), entry_frame_addrs))
        } else {
            Ok((
                FrameList::owned(self.frame_info),
                self.entry_frame_addrs.into(),
            ))
        }
    }
}
