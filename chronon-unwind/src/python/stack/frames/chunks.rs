//! Acquisition and lookup of copied Python stack chunks.

use super::{invalid_frame_structure, FrameStructureError};
use crate::stats::SampleErrorKind;
use crate::types::frame::{StackChunkInfo, StackChunkList};
use crate::unwinder::RemoteUnwinder;
use crate::{Error, ErrorContext, ProcessMemory, Result};
use chronon_process::capture::ThreadCapture;
use chronon_process::{debug_log, RemoteAddress};
use chronon_python_engine::get_member_usize;
use chronon_python_engine::objects::read_ptr;
use chronon_python_engine::offsets::{
    PY_DATA_STACK_CHUNK_SIZE, STACK_CHUNK_DATA_OFFSET, STACK_CHUNK_PREVIOUS_OFFSET,
    STACK_CHUNK_SIZE_OFFSET,
};
use chronon_python_engine::{FrameAddr, ThreadStateAddr};

/// Maximum reasonable size for a stack chunk (64 MiB).
/// This prevents OOM if we read a corrupted/garbage size value.
/// The size comes from target memory.
const MAX_STACK_CHUNK_SIZE: usize = 64 * 1024 * 1024;

/// Validate and copy one chunk, then return the address of the previous chunk.
fn process_single_stack_chunk<P: ProcessMemory, C: ThreadCapture, S>(
    unwinder: &mut RemoteUnwinder<P, C, S>,
    chunk_addr: RemoteAddress,
) -> Result<StackChunkInfo> {
    let mut current_size = PY_DATA_STACK_CHUNK_SIZE;

    let mut this_chunk = unwinder
        .core
        .handle
        .read_memory(chunk_addr, current_size)
        .inspect_err(|_| {
            unwinder
                .core
                .record_sample_error(SampleErrorKind::StackChunkReadFailure);
        })
        .with_context(|| {
            format!(
                "failed to read {} bytes of stack chunk at address 0x{:x}",
                current_size,
                chunk_addr.as_usize()
            )
        })?;

    let actual_size = get_member_usize(&this_chunk, STACK_CHUNK_SIZE_OFFSET)?;

    debug_log!(
        "Stack chunk metadata",
        "process_single_stack_chunk: chunk at 0x{:x}, actual_size={} (0x{:x})",
        chunk_addr.as_usize(),
        actual_size,
        actual_size
    );

    // Sanity check: reject obviously invalid sizes to prevent OOM
    if actual_size == 0 || actual_size > MAX_STACK_CHUNK_SIZE {
        unwinder
            .core
            .record_sample_error(SampleErrorKind::StackChunkInvalidSize);
        return Err(invalid_frame_structure(
            FrameStructureError::InvalidChunkSize {
                address: chunk_addr.as_usize(),
                size: actual_size,
                maximum: MAX_STACK_CHUNK_SIZE,
            },
        ));
    }

    // Chunks can vary in size; re-read with correct size if our initial guess was wrong
    if actual_size != current_size {
        this_chunk = unwinder
            .core
            .handle
            .read_memory(chunk_addr, actual_size)
            .inspect_err(|_| {
                unwinder
                    .core
                    .record_sample_error(SampleErrorKind::StackChunkReadFailure);
            })
            .with_context(|| {
                format!(
                    "failed to reread {} bytes of stack chunk at address 0x{:x}",
                    actual_size,
                    chunk_addr.as_usize()
                )
            })?;
        current_size = actual_size;
    }

    Ok(StackChunkInfo {
        remote_addr: chunk_addr,
        size: current_size,
        local_copy: this_chunk,
    })
}

/// Copy stack chunks from remote process memory.
///
/// # Errors
/// Returns an error if reading stack chunk data from the remote process fails.
pub(in crate::python::stack) fn copy_stack_chunks<P: ProcessMemory, C: ThreadCapture, S>(
    unwinder: &mut RemoteUnwinder<P, C, S>,
    tstate_addr: ThreadStateAddr,
) -> Result<StackChunkList> {
    // Maximum stack chunks to prevent infinite loops from corrupted chunk list
    // Chunks are copied from current to previous. A direct self-link is reported
    // as a cycle; longer cycles terminate at this corruption bound.
    const MAX_STACK_CHUNKS: usize = 1024;

    debug_log!(
        "Stack chunk copy start",
        "copy_stack_chunks: tstate_addr=0x{:x}, datastack_chunk offset={}",
        tstate_addr.as_usize(),
        unwinder
            .core
            .debug_offsets
            .thread_state
            .datastack_chunk
            .as_usize()
    );

    let mut chunks: Vec<StackChunkInfo> = Vec::with_capacity(16);

    let chunk_pointer_address = tstate_addr
        .as_remote()
        .checked_add(
            unwinder
                .core
                .debug_offsets
                .thread_state
                .datastack_chunk
                .as_usize(),
        )
        .ok_or_else(|| Error::InvalidData("stack chunk pointer address overflow".to_string()))?;
    let mut chunk_addr =
        read_ptr(&unwinder.core.handle, chunk_pointer_address).with_context(|| {
            format!(
                "failed to read initial stack chunk address for thread at 0x{:x}",
                tstate_addr.as_usize()
            )
        })?;

    debug_log!(
        "Initial chunk address",
        "copy_stack_chunks: initial chunk_addr=0x{:x}",
        chunk_addr.as_usize()
    );

    while !chunk_addr.is_null() {
        let prev_addr = chunk_addr;

        let chunk_info = process_single_stack_chunk(unwinder, chunk_addr).with_context(|| {
            format!(
                "failed to process stack chunk at 0x{:x}",
                chunk_addr.as_usize()
            )
        })?;

        chunk_addr = RemoteAddress::new(get_member_usize(
            &chunk_info.local_copy,
            STACK_CHUNK_PREVIOUS_OFFSET,
        )?);
        chunks.push(chunk_info);

        if chunk_addr == prev_addr {
            unwinder
                .core
                .record_sample_error(SampleErrorKind::StackChunkCycle);
            return Err(invalid_frame_structure(FrameStructureError::ChunkCycle {
                address: prev_addr.as_usize(),
            }));
        }

        if chunks.len() > MAX_STACK_CHUNKS {
            unwinder
                .core
                .record_sample_error(SampleErrorKind::StackChunkTooMany);
            return Err(invalid_frame_structure(
                FrameStructureError::TooManyChunks {
                    maximum: MAX_STACK_CHUNKS,
                },
            ));
        }
    }

    debug_log!(
        "Stack chunks copied",
        "copy_stack_chunks: copied {} chunks",
        chunks.len()
    );
    Ok(chunks)
}

pub(super) fn find_frame_in_chunks(
    chunks: &StackChunkList,
    remote_ptr: FrameAddr,
) -> Option<&[u8]> {
    let remote_ptr = remote_ptr.as_usize();
    debug_log!(
        "Frame chunk search",
        "find_frame_in_chunks: searching for remote_ptr=0x{:x}",
        remote_ptr
    );

    for chunk in chunks {
        let chunk_addr = chunk.remote_addr.as_usize();
        // Chunks have metadata header followed by frame data. Calculate data region bounds.
        // Skip malformed chunks where size is smaller than header.
        let Some(payload) = chunk.size.checked_sub(STACK_CHUNK_DATA_OFFSET) else {
            continue;
        };
        let Some(base) = chunk_addr.checked_add(STACK_CHUNK_DATA_OFFSET) else {
            continue;
        };
        let Some(end) = base.checked_add(payload) else {
            continue;
        };

        if remote_ptr >= base && remote_ptr < end {
            let offset = remote_ptr - chunk_addr;
            if offset < chunk.local_copy.len() {
                debug_log!(
                    "Frame chunk match",
                    "find_frame_in_chunks: found match at chunk remote_addr={}, offset={}",
                    chunk.remote_addr,
                    offset
                );
                return Some(&chunk.local_copy[offset..]);
            }
        }
    }
    debug_log!("Frame chunk miss", "find_frame_in_chunks: no match found");
    None
}
