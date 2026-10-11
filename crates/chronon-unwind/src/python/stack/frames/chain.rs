//! Python frame-chain walking.
//!
//! [`FrameWalker`] parses frames from the current top and can stop after a
//! requested address. Cache lookup and validation happen in `frames::reuse`.

use super::chunks::copy_stack_chunks;
use super::import_tracker::ImportTracker;
use super::parsing::{
    parse_frame_from_chunks, parse_frame_object_or_snapshot, FrameSkipReason, ParsedFrame,
};
use super::{invalid_frame_structure, CollectedFrames, FrameStructureError, FrameWalkContext};
use crate::cache::FrameWalkBuffer;
use crate::python::stack::prefetch::FrameSnapshot;
use crate::stats::SampleErrorKind;
use crate::unwinder::RemoteUnwinderState;
use crate::{ErrorContext, IncompleteFrameWalkReason, ProcessMemory, Result};
use chronon_process::debug_log;
use chronon_process::FrameList;
use chronon_python_engine::{EntryFrameState, FrameAddr, StackChunkList, ThreadStateAddr};

/// State for one Python frame walk. Frames come from copied stack chunks when
/// available and otherwise from target reads.
pub(in crate::python::stack) struct FrameWalker<'a, P: ProcessMemory> {
    pub(super) state: &'a mut RemoteUnwinderState<P>,
    pub(super) chunks: StackChunkList,
    pub(super) ctx: FrameWalkContext,
    pub(super) owner_tstate: ThreadStateAddr,
    pub(super) top_frame_snapshot: Option<FrameSnapshot>,
    pub(super) buffer: FrameWalkBuffer,
    track_entry_frames: bool,
    /// First emitted Python frame still waiting for its native entry address.
    pub(super) current_group_start: Option<usize>,
    imports: ImportTracker,
}

impl<'a, P: ProcessMemory> FrameWalker<'a, P> {
    pub(in crate::python::stack) fn new(
        state: &'a mut RemoteUnwinderState<P>,
        ctx: FrameWalkContext,
        owner_tstate: ThreadStateAddr,
        top_frame_snapshot: Option<FrameSnapshot>,
    ) -> Self {
        let imports = ImportTracker::new(state.python_config.track_imports);
        let track_entry_frames = ctx.track_entry_frames;
        // Move the reusable Vec headers into the walker. Borrowing this buffer
        // through `state` would conflict with the walker's mutable state
        // access; moving it allocates nothing.
        let buffer = std::mem::take(&mut state.frame_walk_buffer);
        Self {
            state,
            chunks: Vec::new(),
            ctx,
            owner_tstate,
            top_frame_snapshot,
            buffer,
            track_entry_frames,
            current_group_start: None,
            imports,
        }
    }

    /// Copy stack chunks, walk to the base, and return any incomplete-base
    /// reason with the frames collected so far.
    pub(super) fn collect_uncached(mut self) -> Result<CollectedFrames> {
        self.buffer.set_record_links(false);
        copy_stack_chunks(self.state, self.owner_tstate, &mut self.chunks).with_context(|| {
            format!(
                "failed to copy stack chunks for thread {} at 0x{:x}",
                self.ctx.thread_id,
                self.owner_tstate.as_usize()
            )
        })?;
        let result = self.walk_from_top(None)?;
        let frames = FrameList::owned(std::mem::take(&mut self.buffer.frames));
        Ok(match result {
            WalkOutcome::MissingExpectedBase {
                expected_base, got, ..
            } => CollectedFrames::Incomplete {
                frames,
                reason: IncompleteFrameWalkReason {
                    expected_base: expected_base.as_usize(),
                    actual: got.as_usize(),
                },
            },
            WalkOutcome::ReachedStackBase | WalkOutcome::ReachedStop { .. } => {
                CollectedFrames::Complete(frames)
            }
        })
    }
}

impl<P: ProcessMemory> Drop for FrameWalker<'_, P> {
    fn drop(&mut self) {
        // Successful frames have moved into FrameList. Clear what remains and
        // always return the cache-link capacities, including on `?` errors.
        self.buffer.clear();
        self.state.frame_walk_buffer = std::mem::take(&mut self.buffer);
        if self.chunks.capacity() != 0 {
            self.state.stack_chunk_scratch = std::mem::take(&mut self.chunks);
        }
    }
}

/// How the frame-chain walk ended.
#[derive(Clone, Copy)]
pub(super) enum WalkOutcome {
    ReachedStackBase,
    /// The requested stop frame was emitted. `caller` is the next frame to
    /// visit if the caller needs to continue the same walk.
    ReachedStop {
        caller: FrameAddr,
    },
    /// The chain ended before the expected base frame.
    MissingExpectedBase {
        expected_base: FrameAddr,
        got: FrameAddr,
    },
}

/// Outcome of one `FrameWalker` transition.
enum FrameStep {
    Emitted {
        caller: FrameAddr,
    },
    Skipped {
        caller: FrameAddr,
        reason: FrameSkipReason,
    },
}

// Typical stacks are under 100 frames. This catches circular chains or corrupt
// memory before the walker consumes excessive resources.
const MAX_WALK_FRAMES: usize = 1024 + 512;

impl<'a, P: ProcessMemory> FrameWalker<'a, P> {
    /// Continue from `caller` without resetting emitted frames, accounting,
    /// import tracking, or pending hybrid metadata.
    pub(super) fn continue_from(
        &mut self,
        caller: FrameAddr,
        last_frame: FrameAddr,
    ) -> Result<WalkOutcome> {
        if caller.is_null() {
            self.imports.flush(&mut self.buffer);
            return Ok(self.determine_outcome(None, last_frame));
        }
        self.walk_until(caller, None)
    }

    #[inline(always)]
    pub(super) fn ensure_frame_limit(&mut self, additional: usize) -> Result<()> {
        let exceeds_limit = self
            .buffer
            .walked_frames
            .checked_add(additional)
            .is_none_or(|total| total > MAX_WALK_FRAMES);
        if !exceeds_limit {
            return Ok(());
        }
        self.state
            .record_sample_error(SampleErrorKind::FrameChainTooMany);
        Err(invalid_frame_structure(
            FrameStructureError::TooManyFrames {
                maximum: MAX_WALK_FRAMES,
            },
        ))
    }

    /// Parse one frame and return its caller. User frames are appended to the
    /// walk buffer.
    fn step(&mut self, frame_addr: FrameAddr) -> Result<FrameStep> {
        self.ensure_frame_limit(1)?;
        self.buffer.walked_frames += 1;

        // The base sentinel is interpreter-owned with no caller for its entire
        // lifetime. Only read it when GC started there so we emit the <GC> marker.
        if frame_addr == self.ctx.base_frame
            && !(self.state.python_config.gc && frame_addr == self.ctx.gc_frame)
        {
            return Ok(FrameStep::Skipped {
                caller: FrameAddr::NULL,
                reason: FrameSkipReason::InterpreterOwned,
            });
        }

        let parsed = if self.chunks.is_empty() {
            parse_frame_object_or_snapshot(self.state, frame_addr, self.top_frame_snapshot.as_ref())
                .with_context(|| {
                    format!("failed to parse frame at 0x{:x}", frame_addr.as_usize())
                })?
        } else {
            match parse_frame_from_chunks(self.state, frame_addr, &self.chunks) {
                Ok(Some(result)) => result,
                Ok(None) | Err(_) => parse_frame_object_or_snapshot(
                    self.state,
                    frame_addr,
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
        if self.buffer.frames.is_empty()
            && matches!(&frame_result, Err(FrameSkipReason::FrameObjectOwned))
        {
            // Null-code and interpreter-owned frames can be skipped through
            // `previous`; a frame-object-owned initial frame cannot be parsed.
            self.state
                .record_sample_error(SampleErrorKind::FrameInitialFrameObjectOwned);
            return Err(invalid_frame_structure(
                FrameStructureError::InvalidInitialFrame {
                    address: frame_addr.as_usize(),
                },
            ));
        }

        if self.state.python_config.gc && frame_addr == self.ctx.gc_frame {
            debug_log!(
                "GC synthetic frame",
                "process_frame_chain: adding GC synthetic frame to frame_info"
            );
            let frame = self.state.gc_synthetic_frame.clone();
            self.buffer.push_synthetic(frame);
        }

        let mut frame = match frame_result {
            Ok(frame) => frame,
            Err(reason) => {
                return Ok(FrameStep::Skipped {
                    caller: next_frame_addr,
                    reason,
                })
            }
        };

        // Inject `<import foo.bar>` frames at importlib region boundaries
        // before the real frame is recorded. The synthetic ends up on the
        // base side of the importlib stack, i.e. the parent in flamegraphs.
        self.imports
            .observe(self.state, &frame, localsplus0, &mut self.buffer);
        if self.track_entry_frames && self.current_group_start.is_none() {
            frame.entry_frame = EntryFrameState::PENDING;
            self.current_group_start = Some(self.buffer.frames.len());
        }
        debug_log!(
            "Frame added",
            "process_frame_chain: adding frame to frame_info (frame_addr=0x{:x})",
            frame_addr.as_usize()
        );
        self.buffer.push(frame, frame_addr, next_frame_addr);
        Ok(FrameStep::Emitted {
            caller: next_frame_addr,
        })
    }

    /// Start at the current top and stop after emitting `stop_after`, if
    /// present. Skipped frames do not trigger the stop.
    pub(super) fn walk_from_top(&mut self, stop_after: Option<FrameAddr>) -> Result<WalkOutcome> {
        self.buffer.walked_frames = 0;
        self.current_group_start = None;
        self.imports.reset();
        self.walk_until(self.ctx.initial_frame, stop_after)
    }

    /// Walk from `start` until the base or requested stop frame is emitted.
    fn walk_until(
        &mut self,
        start: FrameAddr,
        stop_after: Option<FrameAddr>,
    ) -> Result<WalkOutcome> {
        debug_log!(
            "Frame chain start",
                "FrameWalker: initial_frame_addr=0x{:x}, base_frame_addr=0x{:x}, gc_frame=0x{:x}, stop_after=0x{:x}",
            start.as_usize(),
            self.ctx.base_frame.as_usize(),
            self.ctx.gc_frame.as_usize(),
                stop_after.map_or(0, |address| address.as_usize())
        );

        let mut stop_caller = None;
        let mut frame_addr = start;
        let mut last_frame_addr = FrameAddr::NULL;
        // Each frame's `previous` pointer leads to its caller.
        while !frame_addr.is_null() {
            last_frame_addr = frame_addr;
            debug_log!(
                "Frame chain step",
                "process_frame_chain: processing frame_addr=0x{:x}",
                frame_addr.as_usize()
            );

            let caller = match self.step(frame_addr)? {
                FrameStep::Emitted { caller } => {
                    if stop_after == Some(frame_addr) {
                        stop_caller = Some(caller);
                        break;
                    }
                    caller
                }
                FrameStep::Skipped { caller, reason } => {
                    if reason == FrameSkipReason::InterpreterOwned {
                        if let Some(group_start) = self.current_group_start.take() {
                            self.buffer.frames[group_start].entry_frame =
                                EntryFrameState::complete(frame_addr);
                        }
                    }
                    debug_log!(
                        "Frame skipped",
                        "process_frame_chain: skipped frame_addr=0x{:x} ({:?})",
                        frame_addr.as_usize(),
                        reason
                    );
                    caller
                }
            };
            frame_addr = caller;
        }

        if stop_caller.is_none() {
            // The walk reached the base inside an importlib region. Flush so the
            // synthetic still appears even when there is no user code above it.
            self.imports.flush(&mut self.buffer);
        }

        debug_log!(
            "Frame chain complete",
            "FrameWalker: completed with frame_count={}, stop_caller={:?}",
            self.buffer.walked_frames,
            stop_caller.map(|a| format!("0x{:x}", a.as_usize()))
        );

        Ok(self.determine_outcome(stop_caller, last_frame_addr))
    }

    fn determine_outcome(
        &mut self,
        stop_caller: Option<FrameAddr>,
        last_frame_addr: FrameAddr,
    ) -> WalkOutcome {
        if stop_caller.is_none()
            && !self.ctx.base_frame.is_null()
            && last_frame_addr != self.ctx.base_frame
        {
            self.state
                .record_sample_error(SampleErrorKind::FrameChainIncomplete);
            return WalkOutcome::MissingExpectedBase {
                expected_base: self.ctx.base_frame,
                got: last_frame_addr,
            };
        }

        match stop_caller {
            Some(caller) => WalkOutcome::ReachedStop { caller },
            None => WalkOutcome::ReachedStackBase,
        }
    }
}
