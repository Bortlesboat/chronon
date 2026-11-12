//! Acquisition and lookup of copied Python stack chunks.

use super::{invalid_frame_structure, FrameStructureError};
use crate::stats::SampleErrorKind;
use crate::unwinder::RemoteUnwinderState;
use crate::{Error, ErrorContext, ProcessMemory, Result};
use chronon_process::{debug_log, RemoteAddress};
use chronon_python_engine::get_member_usize;
use chronon_python_engine::offsets::{
    PY_DATA_STACK_CHUNK_SIZE, STACK_CHUNK_DATA_OFFSET, STACK_CHUNK_PREVIOUS_OFFSET,
    STACK_CHUNK_SIZE_OFFSET,
};
use chronon_python_engine::{FrameAddr, StackChunkInfo, StackChunkList, ThreadStateAddr};

/// Maximum reasonable size for a stack chunk (64 MiB).
/// This prevents OOM if we read a corrupted/garbage size value.
/// The size comes from target memory.
const MAX_STACK_CHUNK_SIZE: usize = 64 * 1024 * 1024;

/// Validate and copy one chunk, then return the address of the previous chunk.
fn process_single_stack_chunk<P: ProcessMemory>(
    state: &mut RemoteUnwinderState<P>,
    chunk_addr: RemoteAddress,
    chunk: &mut StackChunkInfo,
) -> Result<()> {
    let mut current_size = PY_DATA_STACK_CHUNK_SIZE;
    let this_chunk = &mut chunk.local_copy;
    this_chunk.resize(current_size, 0);
    state
        .handle
        .read(chunk_addr, this_chunk)
        .inspect_err(|_| {
            state.record_sample_error(SampleErrorKind::StackChunkReadFailure);
        })
        .with_context(|| {
            format!(
                "failed to read {} bytes of stack chunk at address 0x{:x}",
                current_size,
                chunk_addr.as_usize()
            )
        })?;

    let actual_size = get_member_usize(this_chunk, STACK_CHUNK_SIZE_OFFSET)?;

    debug_log!(
        "Stack chunk metadata",
        "process_single_stack_chunk: chunk at 0x{:x}, actual_size={} (0x{:x})",
        chunk_addr.as_usize(),
        actual_size,
        actual_size
    );

    // Sanity check: reject obviously invalid sizes to prevent OOM
    if actual_size == 0 || actual_size > MAX_STACK_CHUNK_SIZE {
        state.record_sample_error(SampleErrorKind::StackChunkInvalidSize);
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
        this_chunk.resize(actual_size, 0);
        state
            .handle
            .read(chunk_addr, this_chunk)
            .inspect_err(|_| {
                state.record_sample_error(SampleErrorKind::StackChunkReadFailure);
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

    chunk.remote_addr = chunk_addr;
    chunk.size = current_size;
    Ok(())
}

/// Copy stack chunks from remote process memory and return the top frame.
///
/// # Errors
/// Returns an error if reading stack chunk data from the remote process fails.
pub(in crate::python::stack) fn copy_stack_chunks<P: ProcessMemory>(
    state: &mut RemoteUnwinderState<P>,
    tstate_addr: ThreadStateAddr,
    output: &mut StackChunkList,
) -> Result<FrameAddr> {
    // Maximum stack chunks to prevent infinite loops from corrupted chunk list
    // Chunks are copied from current to previous. A direct self-link is reported
    // as a cycle; longer cycles terminate at this corruption bound.
    const MAX_STACK_CHUNKS: usize = 1024;

    debug_log!(
        "Stack chunk copy start",
        "copy_stack_chunks: tstate_addr=0x{:x}, datastack_chunk offset={}",
        tstate_addr.as_usize(),
        state.debug_offsets.thread_state.datastack_chunk.as_usize()
    );

    debug_assert!(output.is_empty());
    let mut chunks = std::mem::take(&mut state.stack_chunk_scratch);
    let mut chunk_count = 0;
    let mut top = FrameAddr::NULL;
    let result = (|| {
        // One read covers the top frame and the current chunk pointer, so the
        // top is read only one syscall before the copy.
        let offsets = &state.debug_offsets.thread_state;
        let top_offset = offsets.current_frame.as_usize();
        let chunk_offset = offsets.datastack_chunk.as_usize();
        let start = top_offset.min(chunk_offset);
        let mut buffer = [0u8; 512];
        let window = buffer
            .get_mut(..top_offset.max(chunk_offset) + 8 - start)
            .ok_or_else(|| Error::InvalidData("thread state fields too far apart".into()))?;
        let window_address = tstate_addr.as_remote().checked_add(start).ok_or_else(|| {
            Error::InvalidData("stack chunk pointer address overflow".to_string())
        })?;
        state.handle.read(window_address, window).with_context(|| {
            format!(
                "failed to read initial stack chunk address for thread at 0x{:x}",
                tstate_addr.as_usize()
            )
        })?;
        top = FrameAddr::new(get_member_usize(window, top_offset - start)?);
        let mut chunk_addr = RemoteAddress::new(get_member_usize(window, chunk_offset - start)?);

        debug_log!(
            "Initial chunk address",
            "copy_stack_chunks: initial chunk_addr=0x{:x}",
            chunk_addr.as_usize()
        );

        while !chunk_addr.is_null() {
            let prev_addr = chunk_addr;

            if chunk_count == chunks.len() {
                chunks.push(StackChunkInfo {
                    remote_addr: RemoteAddress::NULL,
                    size: 0,
                    local_copy: Vec::new(),
                });
            }
            let chunk_info = &mut chunks[chunk_count];
            process_single_stack_chunk(state, chunk_addr, chunk_info).with_context(|| {
                format!(
                    "failed to process stack chunk at 0x{:x}",
                    chunk_addr.as_usize()
                )
            })?;

            chunk_addr = RemoteAddress::new(get_member_usize(
                &chunk_info.local_copy,
                STACK_CHUNK_PREVIOUS_OFFSET,
            )?);
            chunk_count += 1;

            if chunk_addr == prev_addr {
                state.record_sample_error(SampleErrorKind::StackChunkCycle);
                return Err(invalid_frame_structure(FrameStructureError::ChunkCycle {
                    address: prev_addr.as_usize(),
                }));
            }

            if chunk_count > MAX_STACK_CHUNKS {
                state.record_sample_error(SampleErrorKind::StackChunkTooMany);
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
            chunk_count
        );
        Ok(())
    })();
    if result.is_ok() {
        chunks.truncate(chunk_count);
        *output = chunks;
    } else {
        // Failed reads must not expose partially refreshed chunks to the walker.
        state.stack_chunk_scratch = chunks;
    }
    result.map(|()| top)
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
