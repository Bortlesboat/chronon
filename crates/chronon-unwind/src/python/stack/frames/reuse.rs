//! Python frame collection with caller reuse.
//!
//! Frame reuse joins freshly read frames to callers from an earlier sample.
//! The cache only suggests a saved tail. We use it only if the freshly read
//! bookmark frame still points to that tail and the bookmark and top did not
//! move while we were reading.
//!
//! Stored chains are leaf first:
//!
//! ```text
//! cached: [handle@A, serve@B, main@C]
//! live:   [decode@X, handle@A, serve@B, main@C]
//! ```
//!
//! Chronon writes `X` as the new bookmark, then reads `X` and `A`. If fresh
//! `A` still points to `B` and the bookmark/top pair has not moved, the result
//! is `[decode@X fresh, handle@A fresh, serve@B cached, main@C cached]`.
//!
//! For changed tops and misses, the new bookmark must be written before bytes
//! are read from that frame. Otherwise CPython can return through it before
//! the bookmark protects it.

use super::chain::{FrameWalker, WalkOutcome};
use super::CollectedFrames;
use crate::cache::{CacheLookup, CachedTailCandidate, FrameBookmark, FrameCache, MissCause};
use crate::python::stack::bookmark::{
    read_bookmark_and_top, write_bookmark, BookmarkLocation, BookmarkOffsets,
};
use crate::{Error, IncompleteFrameWalkReason, ProcessMemory, Result};
use chronon_process::debug_log;
use chronon_process::FrameList;
use chronon_python_engine::EntryFrameState;
use chronon_python_engine::FrameAddr;

// Bookmark data captured with the thread-state snapshot before frame walking.
#[derive(Clone, Copy)]
/// Bookmark fields captured before a cache-assisted frame walk.
pub(in crate::python::stack) struct FrameReuseInput {
    pub(in crate::python::stack) offsets: BookmarkOffsets,
    pub(in crate::python::stack) bookmark: FrameBookmark,
}

impl<'a, P: ProcessMemory> FrameWalker<'a, P> {
    // Collect one stack. Saved callers are used only when they still match the
    // live stack. If they do not, finish reading the stack and count a miss.
    pub(in crate::python::stack) fn collect_with_frame_cache(
        mut self,
        input: FrameReuseInput,
    ) -> Result<CollectedFrames> {
        self.buffer.set_record_links(true);
        let site = BookmarkLocation {
            tstate: self.owner_tstate,
            offsets: input.offsets,
            tid: self.ctx.thread_id,
        };
        let top = self.ctx.initial_frame;
        let tstate = self.owner_tstate;
        let lookup = self
            .frame_cache()?
            .lookup_cached_tail(tstate, input.bookmark);
        debug_log!(
            "Frame-cache lookup",
            "FrameWalker::collect_with_frame_cache: top=0x{:x}, bookmark=0x{:x}, lookup={:?}",
            top.as_usize(),
            input.bookmark.frame.as_usize(),
            lookup
        );

        let result = match lookup {
            CacheLookup::Candidate(candidate) if top == input.bookmark.frame => {
                // Cached and live: [A, B, C], bookmark A. Re-read A because
                // its line can change. Use saved [B, C] only if fresh A still
                // points to B and the bookmark and top still say A.
                self.collect_unchanged_top(site, input.bookmark, candidate)
            }
            CacheLookup::Candidate(candidate) => {
                // Cached: [A, B, C]; live: [X, A, B, C]; bookmark A. Move
                // the bookmark to X, read fresh [X, A], then try [B, C].
                self.collect_changed_top(site, input.bookmark, candidate)
            }
            CacheLookup::Miss { cause } => {
                // Nothing saved matches. Make sure live top A is bookmarked,
                // read [A, B, C, ...], then save it only if the bookmark and
                // top still say A.
                self.collect_cache_miss(site, input.bookmark, cause)
            }
        };
        if result.is_err() {
            // A failed walk may leave a new bookmark with no matching cache
            // entry. Forget the saved stack so the next sample misses.
            self.forget_cached_stack();
        }
        result
    }

    // Cached and live are [A, B, C]. Re-read A and use saved [B, C] only if
    // fresh A still points to B. The prefetch reads A before the thread state.
    // If that later read still shows bookmark A and top A, no extra check is
    // needed.
    fn collect_unchanged_top(
        &mut self,
        site: BookmarkLocation,
        bookmark: FrameBookmark,
        candidate: CachedTailCandidate,
    ) -> Result<CollectedFrames> {
        let initial_snapshot_proves_top = self
            .top_frame_snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.addr == bookmark.frame);
        let outcome = self.walk_from_top(Some(bookmark.frame))?;
        let WalkOutcome::ReachedStop { caller } = outcome else {
            // The walker stops only after adding A. If it skipped A, it has
            // already read the rest of the stack, so there is no tail to attach.
            return self.finish_full_walk(
                outcome,
                site,
                bookmark,
                MissCause::StopNotReached,
                false,
            );
        };

        if let Err(cause) = self.validate_cached_tail(
            candidate,
            caller,
            bookmark,
            site,
            initial_snapshot_proves_top,
        ) {
            // Fresh A did not point to saved B, the bookmark or top changed, or
            // the reread failed.
            // Keep fresh [A] and continue from A's caller so A is not read twice.
            let outcome = self.continue_after_rejected_tail(caller, bookmark.frame)?;
            let output = self.finish_cache_miss(outcome, cause);
            self.forget_cached_stack();
            return output;
        }
        self.ensure_frame_limit(candidate.remaining_walked_frames)?;
        let frame_cache = self.state.caches.frame_cache_mut().ok_or_else(|| {
            Error::InvalidData("frame cache is unavailable during cached collection".into())
        })?;
        let (frames, _) =
            frame_cache.commit_validated_tail(candidate, bookmark.sequence, &mut self.buffer);
        Ok(CollectedFrames::Complete(frames))
    }

    // Changed top: cached is [A, B, C], while live is [X, A, B, C].
    // Bookmark X, walk through A, then attach saved [B, C].
    #[inline(never)]
    fn collect_changed_top(
        &mut self,
        site: BookmarkLocation,
        old_bookmark: FrameBookmark,
        candidate: CachedTailCandidate,
    ) -> Result<CollectedFrames> {
        let top = self.ctx.initial_frame;
        let expected = FrameBookmark {
            frame: top,
            sequence: old_bookmark.sequence,
        };
        // Write bookmark X before reading X. If X returns during the walk,
        // CPython moves the bookmark toward its caller and bumps the sequence.
        if !write_bookmark(&self.state.handle, site, top) {
            // We can still return a full live walk. Without bookmark X, though,
            // we cannot tell whether X returned while we were reading, so do
            // not save it.
            self.top_frame_snapshot = None;
            let outcome = self.walk_from_top(None)?;
            return self.finish_cache_miss(outcome, MissCause::Unproven);
        }

        self.top_frame_snapshot = None;
        if let Some(cause) = self.prepare_reads_and_confirm_top(site, expected)? {
            // The bookmark or top changed, or the reread failed. Return a full
            // walk without saving it, then forget the saved stack.
            let outcome = self.walk_from_top(None)?;
            let output = self.finish_cache_miss(outcome, cause);
            self.forget_cached_stack();
            return output;
        }

        let outcome = self.walk_from_top(Some(old_bookmark.frame))?;
        let WalkOutcome::ReachedStop { caller } = outcome else {
            // A was skipped or the live chain ended without reaching it. We
            // cannot attach saved [B, C], so finish this as a full-walk miss.
            return self.finish_full_walk(outcome, site, expected, MissCause::StopNotReached, true);
        };
        if let Err(cause) = self.validate_cached_tail(candidate, caller, expected, site, false) {
            // Fresh A did not point to saved B, the bookmark or top changed, or
            // the reread failed.
            // Keep fresh [X, A] and continue from A's live caller.
            let outcome = self.continue_after_rejected_tail(caller, old_bookmark.frame)?;
            let output = self.finish_cache_miss(outcome, cause);
            self.forget_cached_stack();
            return output;
        }
        self.ensure_frame_limit(candidate.remaining_walked_frames)?;
        let frame_cache = self.state.caches.frame_cache_mut().ok_or_else(|| {
            Error::InvalidData("frame cache is unavailable during cached collection".into())
        })?;
        let (frames, stored) =
            frame_cache.commit_validated_tail(candidate, expected.sequence, &mut self.buffer);
        let output = CollectedFrames::Complete(frames);
        if !stored {
            // The full sample is fine, but the bigger stack did not fit. The old
            // slot was not updated for bookmark X, so forget it.
            self.forget_cached_stack();
        }
        Ok(output)
    }

    // No saved tail matches live [A, B, C]. Bookmark A if needed, read the full
    // chain, then save it only if the bookmark and top still say A.
    #[inline(never)]
    fn collect_cache_miss(
        &mut self,
        site: BookmarkLocation,
        old_bookmark: FrameBookmark,
        cause: MissCause,
    ) -> Result<CollectedFrames> {
        let top = self.ctx.initial_frame;
        let expected = FrameBookmark {
            frame: top,
            sequence: old_bookmark.sequence,
        };
        let top_changed = top != old_bookmark.frame;
        // Keep A if it is already the bookmark. Otherwise write A before
        // reading the full [A, B, C, ...] stack.
        let bookmark_was_written = if top_changed {
            write_bookmark(&self.state.handle, site, top)
        } else {
            false
        };
        self.top_frame_snapshot = None;

        if top_changed && !bookmark_was_written {
            // The walk can still be returned. Without bookmark A, we cannot tell
            // whether A returned while it was being read, so do not save it.
            let outcome = self.walk_from_top(None)?;
            return self.finish_cache_miss(outcome, MissCause::Unproven);
        }
        if let Some(cause) = self.prepare_reads_and_confirm_top(site, expected)? {
            // The bookmark or top changed, or the reread failed. Finish without
            // saving, and forget the saved stack only if this sample wrote A.
            let outcome = self.walk_from_top(None)?;
            let output = self.finish_cache_miss(outcome, cause);
            if bookmark_was_written {
                self.forget_cached_stack();
            }
            return output;
        }

        let outcome = self.walk_from_top(None)?;
        self.finish_full_walk(outcome, site, expected, cause, bookmark_was_written)
    }

    fn frame_cache(&mut self) -> Result<&mut FrameCache> {
        self.state.caches.frame_cache_mut().ok_or_else(|| {
            Error::InvalidData("frame cache is unavailable during cached collection".into())
        })
    }

    // Forget the saved stack instead of clearing the bookmark in the target: a
    // write that late can land in a thread state that was already freed. With
    // no saved stack, a leftover bookmark can only cause a miss.
    fn forget_cached_stack(&mut self) {
        let tstate = self.owner_tstate;
        if let Some(frame_cache) = self.state.caches.frame_cache_mut() {
            frame_cache.forget(tstate);
        }
    }

    fn reread_bookmark_and_top(
        &mut self,
        site: BookmarkLocation,
    ) -> Option<(FrameBookmark, FrameAddr)> {
        match read_bookmark_and_top(
            &self.state.handle,
            site,
            self.state.debug_offsets.thread_state.current_frame,
        ) {
            Ok(read) => {
                self.state
                    .record_memory_reads(read.read_count, read.bytes_read);
                Some((read.bookmark, read.top))
            }
            Err(error) => {
                tracing::debug!(
                    error = %error,
                    tstate = format_args!("0x{:x}", self.owner_tstate.as_usize()),
                    "failed to re-read frame-cache bookmark and top"
                );
                None
            }
        }
    }

    // Return the top frame read with the copy, if this call made one.
    fn snapshot_chunks_if_needed(&mut self) -> Option<FrameAddr> {
        if !self.chunks.is_empty() {
            return None;
        }
        match super::chunks::copy_stack_chunks(self.state, self.owner_tstate, &mut self.chunks) {
            Ok(top) => Some(top),
            Err(error) => {
                tracing::debug!(
                    error = %error,
                    "failed to snapshot stack chunks; falling back to live frame reads"
                );
                None
            }
        }
    }

    fn prepare_reads_and_confirm_top(
        &mut self,
        site: BookmarkLocation,
        expected: FrameBookmark,
    ) -> Result<Option<MissCause>> {
        debug_assert!(self.chunks.is_empty());
        let copy_top = self.snapshot_chunks_if_needed();
        if copy_top.is_some_and(|top| top != expected.frame) {
            // A may have returned before the bookmark write, which no reread
            // can see. Walking from NULL makes the sample incomplete.
            self.ctx.initial_frame = FrameAddr::NULL;
            return Ok(Some(MissCause::TopMoved));
        }
        let cause = match self.reread_bookmark_and_top(site) {
            Some((now, _)) if now != expected => {
                // Frames returned during the copy and CPython moved the
                // bookmark to F, so F and its callers did not change. Keep the
                // sample instead of retrying it: a retry keeps only stacks whose
                // top lived through the read. Frames above F are consistent only
                // if one chunk copy holds both A and F; otherwise keep
                // [F, ..., base].
                let chunk_end = |frame| {
                    super::chunks::find_frame_in_chunks(&self.chunks, frame)
                        .map(|copy| copy.as_ptr_range().end)
                };
                let same_chunk = chunk_end(now.frame).is_some()
                    && chunk_end(now.frame) == chunk_end(expected.frame);
                if !same_chunk {
                    self.ctx.initial_frame = now.frame;
                }
                MissCause::AnchorRaced
            }
            Some((_, top)) if top != expected.frame => MissCause::TopMoved,
            Some(_) => return Ok(None),
            None => MissCause::Unproven,
        };
        Ok(Some(cause))
    }

    #[inline(always)]
    fn validate_bookmark_and_top(
        &mut self,
        expected: FrameBookmark,
        site: BookmarkLocation,
        initial_snapshot_proves_top: bool,
    ) -> std::result::Result<(), MissCause> {
        if initial_snapshot_proves_top {
            // The prefetched A was read first. The later thread-state snapshot
            // still said bookmark A and top A, so A did not return between reads.
            return Ok(());
        }
        let observed_top = match self.reread_bookmark_and_top(site) {
            Some((now, top_now)) if now == expected => top_now,
            Some(_) => return Err(MissCause::AnchorRaced),
            None => return Err(MissCause::Unproven),
        };
        if observed_top == expected.frame {
            Ok(())
        } else {
            Err(MissCause::TopMoved)
        }
    }

    // Check whether fresh [X, A] can use saved [B, C]. Saved A pointed to B,
    // so fresh A must point to B too. That gives us [X, A | B, C]. We also
    // check the bookmark and top to make sure X and A stayed on the live stack
    // while we were reading them.
    #[inline(always)]
    fn validate_cached_tail(
        &mut self,
        candidate: CachedTailCandidate,
        live_caller: FrameAddr,
        expected: FrameBookmark,
        site: BookmarkLocation,
        initial_snapshot_proves_top: bool,
    ) -> std::result::Result<(), MissCause> {
        if candidate.expected_caller != live_caller {
            return Err(MissCause::StopParentMismatch);
        }
        // With native unwinding, the first Python frame in a group needs the
        // address of the interpreter frame that entered Python. We may stop at A
        // before reaching that frame. The old chain has the address, but copy it
        // only after the join checks pass.
        let native_group_completion = if let Some(group_start) = self.current_group_start {
            let address = self
                .frame_cache()
                .map_err(|_| MissCause::Unproven)?
                .cached_entry_for_group(candidate)
                .ok_or(MissCause::StopNotReached)?;
            Some((group_start, address))
        } else {
            None
        };
        self.validate_bookmark_and_top(expected, site, initial_snapshot_proves_top)?;
        if let Some((group_start, address)) = native_group_completion {
            self.buffer.frames[group_start].entry_frame = EntryFrameState::complete(address);
            self.current_group_start = None;
        }
        Ok(())
    }

    // The saved tail was rejected. Keep fresh [X, A] and continue from A's live
    // caller so A is not read twice.
    fn continue_after_rejected_tail(
        &mut self,
        caller: FrameAddr,
        last_frame: FrameAddr,
    ) -> Result<WalkOutcome> {
        if caller.is_null() {
            // A detached generator can end before the expected base even though
            // the requested stop frame was reached. Validate that last frame.
            return self.continue_from(caller, last_frame);
        }
        self.snapshot_chunks_if_needed();
        self.continue_from(caller, last_frame)
    }

    // Return a full fallback walk and count the miss. If the thread state said
    // the base was C but the walk stopped at B, [A, B] is incomplete, so return
    // no frames instead of pretending it is a shorter stack.
    fn finish_cache_miss(
        &mut self,
        outcome: WalkOutcome,
        cause: MissCause,
    ) -> Result<CollectedFrames> {
        let (cause, output) = match outcome {
            WalkOutcome::MissingExpectedBase { expected_base, got } => {
                debug_log!(
                    "Incomplete walk rejected",
                    "FrameWalker::collect_with_frame_cache: incomplete walk rejected"
                );
                (
                    MissCause::WalkIncomplete,
                    CollectedFrames::Incomplete {
                        frames: FrameList::default(),
                        reason: IncompleteFrameWalkReason {
                            expected_base: expected_base.as_usize(),
                            actual: got.as_usize(),
                        },
                    },
                )
            }
            WalkOutcome::ReachedStackBase => (
                cause,
                CollectedFrames::Complete(FrameList::owned(std::mem::take(
                    &mut self.buffer.frames,
                ))),
            ),
            WalkOutcome::ReachedStop { .. } => {
                return Err(Error::InvalidData(
                    "cannot finalize a stopped frame prefix as a complete walk".into(),
                ))
            }
        };
        self.frame_cache()?.record_miss(cause);
        Ok(output)
    }

    // Save [A, B, C] only if the final reread still says bookmark A and top A.
    // If either changed or the reread fails, return the fresh frames without
    // saving them. Forget the saved stack only if this sample wrote the bookmark.
    fn finish_full_walk(
        &mut self,
        outcome: WalkOutcome,
        site: BookmarkLocation,
        expected: FrameBookmark,
        initial_cause: MissCause,
        bookmark_was_written: bool,
    ) -> Result<CollectedFrames> {
        match outcome {
            WalkOutcome::ReachedStop { .. } => {
                return Err(Error::InvalidData(
                    "cannot cache a stopped frame prefix as a full walk".into(),
                ));
            }
            WalkOutcome::MissingExpectedBase { .. } => {
                let output = self.finish_cache_miss(outcome, MissCause::WalkIncomplete);
                if bookmark_was_written {
                    self.forget_cached_stack();
                }
                return output;
            }
            WalkOutcome::ReachedStackBase => {}
        }
        // Each frame was read separately. Re-read the bookmark and top before
        // saving those frames as one chain.
        let validation = match self.reread_bookmark_and_top(site) {
            Some(pair) if pair == (expected, expected.frame) => Ok(()),
            Some(_) => Err(MissCause::TopMoved),
            None => Err(MissCause::Unproven),
        };
        if let Err(cause) = validation {
            let output = self.finish_cache_miss(outcome, cause);
            if bookmark_was_written {
                self.forget_cached_stack();
            }
            return output;
        }
        self.frame_cache()?.record_miss(initial_cause);
        let tstate = self.owner_tstate;
        let frame_cache = self.state.caches.frame_cache_mut().ok_or_else(|| {
            Error::InvalidData("frame cache is unavailable during cached collection".into())
        })?;
        let (frames, stored) =
            frame_cache.store_full_walk(tstate, expected.sequence, &mut self.buffer);
        let output = CollectedFrames::Complete(frames);
        if !stored && bookmark_was_written {
            // We still return fresh [A, B, C], but no saved stack now matches
            // bookmark A, so forget the old one.
            self.forget_cached_stack();
        }
        Ok(output)
    }
}
