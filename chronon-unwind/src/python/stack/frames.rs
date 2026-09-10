//! Python frame collection.
//!
//! Frames live in "stack chunks" (large contiguous memory regions) and are linked
//! via the `previous` pointer. For efficiency, we bulk-copy entire stack chunks
//! to local memory to avoid per-frame syscalls.

mod chain;
mod chunks;
mod import_tracker;
mod parsing;
mod reuse;

pub(crate) use parsing::{validate_frame, FrameSkipReason};
pub(super) use reuse::FrameReuseInput;

use crate::python::stack::prefetch::FrameSnapshot;
use crate::types::FrameList;
use crate::unwinder::RemoteUnwinder;
use crate::{Error, IncompleteFrameWalkReason, ProcessMemory, Result};
use chronon_process::capture::ThreadCapture;
use chronon_process::NativeThreadId;
use chronon_python_engine::FrameAddr;
use chronon_python_engine::ThreadStateAddr;

#[derive(Clone, Copy)]
/// Addresses and thread identity that bound one Python frame walk.
pub(super) struct FrameWalkContext {
    pub(super) initial_frame: FrameAddr,
    pub(super) base_frame: FrameAddr,
    pub(super) gc_frame: FrameAddr,
    pub(super) thread_id: NativeThreadId,
}

/// A successful frame walk, which may have stopped before the expected base.
pub(super) enum CollectedFrames {
    Complete(FrameList),
    Incomplete {
        frames: FrameList,
        reason: IncompleteFrameWalkReason,
    },
}

/// Choose ordinary collection or caller reuse for one thread.
pub(super) fn collect_frames<P: ProcessMemory, C: ThreadCapture, S>(
    unwinder: &mut RemoteUnwinder<P, C, S>,
    ctx: FrameWalkContext,
    owner_tstate: ThreadStateAddr,
    top_frame_snapshot: Option<FrameSnapshot>,
    frame_reuse_input: Option<FrameReuseInput>,
) -> Result<CollectedFrames> {
    let walker = chain::FrameWalker::new(unwinder, ctx, owner_tstate, top_frame_snapshot);
    match frame_reuse_input {
        // CPython exposes the bookmark fields for this thread state. Reuse
        // still has to be proven against the live frame chain.
        Some(input) => walker.collect_with_frame_cache(input),
        // The cache is disabled, unsupported, or unsafe for this thread state.
        None => walker.collect_uncached(),
    }
}
#[cfg(test)]
use chronon_python_engine::offsets::{
    FRAME_OWNED_BY_FRAME_OBJECT, FRAME_OWNED_BY_GENERATOR, FRAME_OWNED_BY_INTERPRETER,
    FRAME_OWNED_BY_THREAD,
};
#[cfg(test)]
use chronon_python_engine::{CodeObjectAddr, FrameInfo};
#[cfg(test)]
use chunks::find_frame_in_chunks;
#[cfg(test)]
use import_tracker::{is_find_and_load_unlocked, is_in_frozen_importlib_bootstrap, ImportTracker};
#[cfg(test)]
use parsing::validate_frame_result;

#[derive(Debug, thiserror::Error)]
enum FrameStructureError {
    #[error("stack chunk at 0x{address:x} has invalid size {size} (maximum {maximum})")]
    InvalidChunkSize {
        address: usize,
        size: usize,
        maximum: usize,
    },
    #[error("stack chunk at 0x{address:x} references itself")]
    ChunkCycle { address: usize },
    #[error("stack chunk list contains more than {maximum} entries")]
    TooManyChunks { maximum: usize },
    #[error("frame at 0x{address:x} is outside all {chunk_count} stack chunks")]
    FrameOutsideChunks { address: usize, chunk_count: usize },
    #[error("frame has invalid owner value {owner}")]
    InvalidFrameOwner { owner: u8 },
    #[error("frame chain contains more than {maximum} frames")]
    TooManyFrames { maximum: usize },
    #[error("initial frame at 0x{address:x} cannot be parsed")]
    InvalidInitialFrame { address: usize },
}

fn invalid_frame_structure(source: FrameStructureError) -> Error {
    Error::InvalidPythonStructure {
        structure: "frame stack",
        source: Box::new(source),
    }
}

#[cfg(test)]
#[path = "frames_tests.rs"]
mod tests;
