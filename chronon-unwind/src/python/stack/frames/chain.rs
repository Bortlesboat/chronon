//! Python frame-chain walking and termination handling.

use super::import_tracker::ImportTracker;
use super::parsing::{
    parse_frame_from_chunks, parse_frame_object_or_snapshot, FrameSkipReason, ParsedFrame,
};
use super::{invalid_frame_structure, FrameStructureError};
use crate::python::stack::prefetch::FrameSnapshot;
use crate::stats::SampleErrorKind;
use crate::types::frame::{EntryFrameAddrs, FrameList, FrameWalkContext, StackChunkList};
use crate::unwinder::RemoteUnwinder;
use crate::{ErrorContext, IncompleteFrameWalkReason, ProcessMemory, Result};
use chronon_process::capture::ThreadCapture;
use chronon_process::debug_log;
use chronon_python_engine::{FrameAddr, FrameInfo, ThreadStateAddr};

/// Walks a Python frame chain, parsing each frame either from owned stack-chunk
/// snapshots or via a remote read. Owns the output buffers and all per-walk
/// transition state while borrowing the unwinder for memory access and caches.
pub(in crate::python::stack) struct FrameWalker<'a, P: ProcessMemory, C: ThreadCapture, S> {
    pub(super) unwinder: &'a mut RemoteUnwinder<P, C, S>,
    pub(super) chunks: StackChunkList,
    pub(super) ctx: FrameWalkContext,
    pub(super) owner_tstate: ThreadStateAddr,
    pub(super) top_frame_snapshot: Option<FrameSnapshot>,
    pub(super) frame_info: Vec<FrameInfo>,
    pub(super) frame_addrs: Vec<FrameAddr>,
    pub(super) entry_frame_addrs: Vec<FrameAddr>,
    frame_addr: FrameAddr,
    prev_frame_addr: FrameAddr,
    next_frame_addr: FrameAddr,
    last_frame_addr: FrameAddr,
    frame_count: usize,
    prev_was_native: bool,
    current_group_has_frame: bool,
    pub(super) collect_entry_frames: bool,
    imports: ImportTracker,
}

impl<'a, P: ProcessMemory, C: ThreadCapture, S> FrameWalker<'a, P, C, S> {
    pub(in crate::python::stack) fn new(
        unwinder: &'a mut RemoteUnwinder<P, C, S>,
        ctx: FrameWalkContext,
        chunks: StackChunkList,
        owner_tstate: ThreadStateAddr,
        top_frame_snapshot: Option<FrameSnapshot>,
    ) -> Self {
        let imports = ImportTracker::new(unwinder.core.python_config.track_imports);
        let collect_entry_frames = unwinder.native_enabled();
        Self {
            unwinder,
            chunks,
            ctx,
            owner_tstate,
            top_frame_snapshot,
            frame_info: Vec::new(),
            frame_addrs: Vec::new(),
            entry_frame_addrs: Vec::new(),
            frame_addr: ctx.initial_frame,
            prev_frame_addr: FrameAddr::NULL,
            next_frame_addr: FrameAddr::NULL,
            last_frame_addr: FrameAddr::NULL,
            frame_count: 0,
            prev_was_native: false,
            current_group_has_frame: false,
            collect_entry_frames,
            imports,
        }
    }

    /// Collect all frames, using cache if available. Returns zero-copy `FrameList` when possible.
    ///
    /// # Errors
    /// Returns an error if reading frame data from remote memory fails.
    pub(in crate::python::stack) fn collect(self) -> Result<(FrameList, EntryFrameAddrs)> {
        if self.unwinder.is_frame_cache_enabled() {
            return self.collect_with_cache();
        }
        let (frames, _, entry_frame_addrs) = self.collect_uncached_with_status()?;
        Ok((frames, entry_frame_addrs))
    }

    /// Collect frames without cache, returning both frames and incomplete reason (if any).
    ///
    /// # Errors
    /// Returns an error if reading frame data from remote memory fails.
    pub(in crate::python::stack) fn collect_uncached_with_status(
        mut self,
    ) -> Result<(
        FrameList,
        Option<IncompleteFrameWalkReason>,
        EntryFrameAddrs,
    )> {
        let result = self.walk_chain(WalkStart::Fresh)?;
        let incomplete_reason =
            if let FrameChainTermination::IncompleteWalk {
                expected_base, got, ..
            } = result
            {
                Some(IncompleteFrameWalkReason {
                    expected_base: expected_base.as_usize(),
                    actual: got.as_usize(),
                })
            } else {
                None
            };
        Ok((
            FrameList::owned(self.frame_info),
            incomplete_reason,
            self.entry_frame_addrs.into(),
        ))
    }
}

/// Explicit termination reason for frame chain walking.
///
/// Makes the termination reason explicit at the type level, preventing bugs where
/// a boolean flag might be forgotten or misinterpreted.
#[derive(Clone, Copy)]
pub(super) enum FrameChainTermination {
    FullyWalked,
    /// Walker stopped at the matched frame. `walk_resume_addr` is where a
    /// fallback walk must resume to avoid re-pushing the matched frame; NULL
    /// means nothing left to walk.
    StoppedAtCachedFrame {
        walk_resume_addr: FrameAddr,
    },
    /// Incomplete walk - did not reach expected base frame (e.g., missing memory in core file)
    IncompleteWalk {
        expected_base: FrameAddr,
        got: FrameAddr,
    },
}

/// Frame data whose walk completed before it was offered to the frame cache.
pub(crate) struct CompleteChain {
    frames: Vec<FrameInfo>,
    addrs: Vec<FrameAddr>,
    entry_frame_addrs: EntryFrameAddrs,
}

impl CompleteChain {
    pub(crate) fn into_parts(self) -> (Vec<FrameInfo>, Vec<FrameAddr>, EntryFrameAddrs) {
        (self.frames, self.addrs, self.entry_frame_addrs)
    }

    #[cfg(test)]
    pub(crate) fn from_parts_with_entries_for_test(
        frames: Vec<FrameInfo>,
        addrs: Vec<FrameAddr>,
        entry_frame_addrs: Vec<FrameAddr>,
    ) -> Self {
        Self {
            frames,
            addrs,
            entry_frame_addrs: entry_frame_addrs.into(),
        }
    }
}

impl FrameChainTermination {
    #[inline]
    #[must_use]
    pub(super) fn is_incomplete(&self) -> bool {
        matches!(self, Self::IncompleteWalk { .. })
    }

    /// Bind collected frames to a termination that permits caching.
    #[must_use]
    pub(super) fn seal(
        self,
        frames: Vec<FrameInfo>,
        addrs: Vec<FrameAddr>,
        entry_frame_addrs: EntryFrameAddrs,
    ) -> Option<CompleteChain> {
        if self.is_incomplete() {
            None
        } else {
            Some(CompleteChain {
                frames,
                addrs,
                entry_frame_addrs,
            })
        }
    }
}

/// Outcome of one `FrameWalker` transition.
enum FrameStep {
    Recorded,
    Skipped(FrameSkipReason),
    /// The matched frame has already been recorded. `resume` is its caller.
    StoppedAtCache {
        resume: FrameAddr,
    },
}

#[derive(Clone, Copy)]
pub(super) enum WalkStart {
    Fresh,
    ContinueCurrentGroup,
}

// Typical stacks are under 100 frames. This catches circular chains or corrupt
// memory before the walker consumes excessive resources.
const MAX_WALK_FRAMES: usize = 1024 + 512;

impl<'a, P: ProcessMemory, C: ThreadCapture, S> FrameWalker<'a, P, C, S> {
    fn reset_walk_state(&mut self, start: WalkStart) {
        self.frame_addr = self.ctx.initial_frame;
        self.prev_frame_addr = FrameAddr::NULL;
        self.next_frame_addr = FrameAddr::NULL;
        self.last_frame_addr = FrameAddr::NULL;
        self.frame_count = 0;
        self.prev_was_native = false;
        self.current_group_has_frame = matches!(start, WalkStart::ContinueCurrentGroup);
        self.imports.reset();
    }

    /// Parse, validate, and record one frame, updating the next transition address.
    fn step(&mut self, frame_addr: FrameAddr) -> Result<FrameStep> {
        self.last_frame_addr = frame_addr;
        self.frame_count += 1;
        if self.frame_count > MAX_WALK_FRAMES {
            self.unwinder
                .core
                .record_sample_error(SampleErrorKind::FrameChainTooMany);
            return Err(invalid_frame_structure(
                FrameStructureError::TooManyFrames {
                    maximum: MAX_WALK_FRAMES,
                },
            ));
        }

        let parsed = if self.chunks.is_empty() {
            parse_frame_object_or_snapshot(
                self.unwinder,
                frame_addr,
                self.prev_was_native,
                self.top_frame_snapshot.as_ref(),
            )
            .with_context(|| format!("failed to parse frame at 0x{:x}", frame_addr.as_usize()))?
        } else {
            match parse_frame_from_chunks(
                self.unwinder,
                frame_addr,
                &self.chunks,
                self.prev_was_native,
            ) {
                Ok(result) => result,
                Err(_) => parse_frame_object_or_snapshot(
                    self.unwinder,
                    frame_addr,
                    self.prev_was_native,
                    self.top_frame_snapshot.as_ref(),
                )
                .with_context(|| {
                    format!("failed to parse frame at 0x{:x}", frame_addr.as_usize())
                })?,
            }
        };

        let ParsedFrame {
            frame_result,
            next_frame_addr,
            localsplus0,
        } = parsed;
        self.next_frame_addr = next_frame_addr;

        if self.frame_info.is_empty() {
            if let Err(skip_reason) = &frame_result {
                // CPython's RETURN_VALUE clears f_executable on a dying frame AFTER
                // updating tstate->current_frame. The chunk snapshot can therefore
                // capture a frame whose f_executable has been zeroed (NullCodeObject)
                // while our stale current_frame pointer still references it.
                // InterpreterOwned frames similarly carry no user code. In both
                // cases, the `previous` pointer leads to older, stable frames.
                if *skip_reason == FrameSkipReason::FrameObjectOwned {
                    self.unwinder
                        .core
                        .record_sample_error(SampleErrorKind::FrameInitialFrameObjectOwned);
                    return Err(invalid_frame_structure(
                        FrameStructureError::InvalidInitialFrame {
                            address: frame_addr.as_usize(),
                        },
                    ));
                }
            }
        }

        if self.unwinder.core.python_config.gc && frame_addr == self.ctx.gc_frame {
            debug_log!(
                "GC synthetic frame",
                "process_frame_chain: adding GC synthetic frame to frame_info"
            );
            self.frame_info.push(FrameInfo::synthetic("<GC>"));
            if self.frame_addrs.len() < self.ctx.max_addrs {
                self.frame_addrs.push(FrameAddr::NULL);
            }
        }

        let frame = match frame_result {
            Ok(frame) => frame,
            Err(reason) => return Ok(FrameStep::Skipped(reason)),
        };

        // Inject `<import foo.bar>` frames at importlib region boundaries
        // before the real frame is recorded. The synthetic ends up on the
        // base side of the importlib stack, i.e. the parent in flamegraphs.
        self.imports.observe(
            self.unwinder,
            &frame,
            localsplus0,
            self.ctx.max_addrs,
            &mut self.frame_info,
            &mut self.frame_addrs,
        );
        self.record_frame(frame, frame_addr)?;
        self.current_group_has_frame = true;

        if self
            .ctx
            .frame_cache_anchor
            .is_some_and(|anchor| frame_addr == anchor.frame)
        {
            Ok(FrameStep::StoppedAtCache {
                resume: next_frame_addr,
            })
        } else {
            Ok(FrameStep::Recorded)
        }
    }

    fn record_frame(&mut self, frame: FrameInfo, frame_addr: FrameAddr) -> Result<()> {
        if !self.prev_frame_addr.is_null() && frame_addr != self.prev_frame_addr {
            self.unwinder
                .core
                .record_sample_error(SampleErrorKind::FrameChainBroken);
            return Err(invalid_frame_structure(
                FrameStructureError::BrokenFrameChain {
                    expected: self.prev_frame_addr.as_usize(),
                    actual: frame_addr.as_usize(),
                },
            ));
        }

        debug_log!(
            "Frame added",
            "process_frame_chain: adding frame to frame_info (frame_addr=0x{:x})",
            frame_addr.as_usize()
        );
        self.frame_info.push(frame);
        if self.frame_addrs.len() < self.ctx.max_addrs {
            self.frame_addrs.push(frame_addr);
        }
        Ok(())
    }

    pub(super) fn walk_chain(&mut self, start: WalkStart) -> Result<FrameChainTermination> {
        self.reset_walk_state(start);
        debug_log!(
            "Frame chain start",
            "FrameWalker: initial_frame_addr=0x{:x}, base_frame_addr=0x{:x}, gc_frame=0x{:x}, last_profiled_frame=0x{:x}",
            self.ctx.initial_frame.as_usize(),
            self.ctx.base_frame.as_usize(),
            self.ctx.gc_frame.as_usize(),
            self.ctx
                .frame_cache_anchor
                .map_or(0, |anchor| anchor.frame.as_usize())
        );

        let mut cached_walk_resume = None;
        // Each frame's `previous` pointer leads to its caller.
        while !self.frame_addr.is_null() {
            let frame_addr = self.frame_addr;
            debug_log!(
                "Frame chain step",
                "process_frame_chain: processing frame_addr=0x{:x}",
                frame_addr.as_usize()
            );

            match self.step(frame_addr)? {
                FrameStep::Recorded => self.prev_was_native = false,
                FrameStep::Skipped(reason) => {
                    self.prev_was_native = reason == FrameSkipReason::InterpreterOwned;
                    if self.collect_entry_frames
                        && self.prev_was_native
                        && self.current_group_has_frame
                    {
                        self.entry_frame_addrs.push(frame_addr);
                        self.current_group_has_frame = false;
                    }
                    debug_log!(
                        "Frame skipped",
                        "process_frame_chain: skipped frame_addr=0x{:x} ({:?})",
                        frame_addr.as_usize(),
                        reason
                    );
                }
                FrameStep::StoppedAtCache { resume } => {
                    cached_walk_resume = Some(resume);
                    break;
                }
            }

            self.prev_frame_addr = self.next_frame_addr;
            self.frame_addr = self.next_frame_addr;
        }

        // The walk reached the base inside an importlib region. Flush so the
        // synthetic still appears even when there is no user code above it.
        self.imports.flush(
            self.ctx.max_addrs,
            &mut self.frame_info,
            &mut self.frame_addrs,
        );

        debug_log!(
            "Frame chain complete",
            "FrameWalker: completed with frame_count={}, cached_walk_resume={:?}",
            self.frame_count,
            cached_walk_resume.map(|a| format!("0x{:x}", a.as_usize()))
        );

        Ok(self.determine_termination(cached_walk_resume))
    }

    fn determine_termination(
        &mut self,
        cached_walk_resume: Option<FrameAddr>,
    ) -> FrameChainTermination {
        if cached_walk_resume.is_none()
            && !self.ctx.base_frame.is_null()
            && self.last_frame_addr != self.ctx.base_frame
        {
            self.unwinder
                .core
                .record_sample_error(SampleErrorKind::FrameChainIncomplete);
            return FrameChainTermination::IncompleteWalk {
                expected_base: self.ctx.base_frame,
                got: self.last_frame_addr,
            };
        }

        match cached_walk_resume {
            Some(walk_resume_addr) => {
                FrameChainTermination::StoppedAtCachedFrame { walk_resume_addr }
            }
            None => FrameChainTermination::FullyWalked,
        }
    }
}
