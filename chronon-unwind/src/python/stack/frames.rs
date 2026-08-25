//! Frame Walking - Collecting Python Stack Traces from Remote Memory.
//!
//! Frames live in "stack chunks" (large contiguous memory regions) and are linked
//! via the `previous` pointer. For efficiency, we bulk-copy entire stack chunks
//! to local memory to avoid per-frame syscalls.

mod cache;
mod chain;
mod chunks;
mod import_tracker;
mod parsing;

pub(crate) use chain::CompleteChain;
pub(super) use chain::FrameWalker;
pub(super) use chunks::copy_stack_chunks;
pub(crate) use parsing::{validate_frame, FrameSkipReason};

#[cfg(test)]
use crate::types::frame::FrameCacheAnchor;
use crate::Error;
#[cfg(test)]
use cache::{entry_frame_addrs_after_top_refresh, read_frame_cache_anchor};
#[cfg(test)]
use chain::FrameChainTermination;
#[cfg(test)]
use chronon_python_engine::offsets::{
    FRAME_OWNED_BY_FRAME_OBJECT, FRAME_OWNED_BY_GENERATOR, FRAME_OWNED_BY_INTERPRETER,
    FRAME_OWNED_BY_THREAD,
};
#[cfg(test)]
use chronon_python_engine::{CodeObjectAddr, FrameAddr, FrameInfo, ThreadStateAddr};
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
    #[error("broken frame chain: expected 0x{expected:x}, found 0x{actual:x}")]
    BrokenFrameChain { expected: usize, actual: usize },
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
