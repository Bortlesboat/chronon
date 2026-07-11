//! Frame Walking - Collecting Python Stack Traces from Remote Memory.
//!
//! Frames live in "stack chunks" (large contiguous memory regions) and are linked
//! via the `previous` pointer. For efficiency, we bulk-copy entire stack chunks
//! to local memory to avoid per-frame syscalls.

use crate::cache::FrameCacheLookup;
use crate::python::objects::code::parse_code_object;
use crate::python::stack::prefetch::FrameSnapshot;
use crate::stats::SampleErrorKind;
use crate::types::frame::FrameList;
use crate::unwinder::{ControllerState, NativeState, RemoteUnwinder};
use crate::ProcessMemory;
use chronon_process::capture::ThreadCapture;
use chronon_process::debug_log;
use chronon_process::{Error, ErrorContext, RemoteAddress, Result};
use chronon_python_engine::buffer::get_member_usize;
use chronon_python_engine::constants::FRAME_CACHE_MAX_FRAMES;
use chronon_python_engine::objects::reading::{read_ptr, read_py_str_raw};
use chronon_python_engine::objects::remote::RemoteInterpreterFrame;
use chronon_python_engine::offsets::{
    FRAME_OWNED_BY_FRAME_OBJECT, FRAME_OWNED_BY_GENERATOR, FRAME_OWNED_BY_INTERPRETER,
    FRAME_OWNED_BY_THREAD, PY_DATA_STACK_CHUNK_SIZE, STACK_CHUNK_DATA_OFFSET,
    STACK_CHUNK_PREVIOUS_OFFSET, STACK_CHUNK_SIZE_OFFSET,
};
use chronon_python_engine::{
    CodeObjectAddr, FrameAddr, FrameInfo, FrameWalkContext, InterpreterStateAddr, StackChunkInfo,
    StackChunkList, ThreadStateAddr,
};

/// Walks a Python frame chain, parsing each frame either from a locally copied
/// stack chunk or via a remote read. Holds borrows on the unwinder (for memory
/// access and caches) and the stack chunks for the duration of the walk.
pub(crate) struct FrameWalker<
    'a,
    P: ProcessMemory,
    C: ThreadCapture,
    S: ControllerState,
    N: NativeState,
> {
    unwinder: &'a mut RemoteUnwinder<P, C, S, N>,
    chunks: &'a StackChunkList,
    ctx: FrameWalkContext,
    owner_tstate: ThreadStateAddr,
    top_frame_snapshot: Option<FrameSnapshot>,
}

impl<'a, P: ProcessMemory, C: ThreadCapture, S: ControllerState, N: NativeState>
    FrameWalker<'a, P, C, S, N>
{
    pub(crate) fn new(
        unwinder: &'a mut RemoteUnwinder<P, C, S, N>,
        ctx: FrameWalkContext,
        chunks: &'a StackChunkList,
        owner_tstate: ThreadStateAddr,
        top_frame_snapshot: Option<FrameSnapshot>,
    ) -> Self {
        Self {
            unwinder,
            chunks,
            ctx,
            owner_tstate,
            top_frame_snapshot,
        }
    }

    /// Collect all frames, using cache if available. Returns zero-copy `FrameList` when possible.
    ///
    /// # Errors
    /// Returns an error if reading frame data from remote memory fails.
    pub(crate) fn collect(self) -> Result<FrameList> {
        if self.unwinder.is_frame_cache_enabled() {
            return collect_frames_with_cache_impl(
                self.unwinder,
                self.chunks,
                &self.ctx,
                self.owner_tstate,
                self.top_frame_snapshot.as_ref(),
            );
        }
        let (frames, _) = self.collect_uncached_with_status()?;
        Ok(frames)
    }

    /// Collect frames without cache, returning both frames and incomplete reason (if any).
    ///
    /// # Errors
    /// Returns an error if reading frame data from remote memory fails.
    pub(crate) fn collect_uncached_with_status(self) -> Result<(FrameList, Option<String>)> {
        let mut frames = Vec::new();
        let mut frame_addrs = Vec::new();
        let result = process_frame_chain_impl(
            self.unwinder,
            self.chunks,
            &self.ctx,
            self.top_frame_snapshot.as_ref(),
            &mut frames,
            &mut frame_addrs,
        )?;
        let incomplete_reason = if let FrameChainTermination::IncompleteWalk {
            expected_base,
            got,
            ..
        } = result
        {
            Some(format!(
                "did not reach base frame (expected 0x{:x}, got 0x{:x}) - possibly missing memory in core file",
                expected_base.as_usize(),
                got.as_usize()
            ))
        } else {
            None
        };
        Ok((FrameList::owned(frames), incomplete_reason))
    }
}

/// Maximum reasonable size for a stack chunk (64 MB).
/// This prevents OOM if we read a corrupted/garbage size value.
const MAX_STACK_CHUNK_SIZE: usize = 64 * 1024 * 1024;

fn process_single_stack_chunk<
    P: ProcessMemory,
    C: ThreadCapture,
    S: ControllerState,
    N: NativeState,
>(
    unwinder: &mut RemoteUnwinder<P, C, S, N>,
    chunk_addr: RemoteAddress,
) -> Result<StackChunkInfo> {
    let mut current_size = PY_DATA_STACK_CHUNK_SIZE;

    let mut this_chunk = unwinder
        .handle
        .read_memory(chunk_addr, current_size)
        .inspect_err(|e| {
            unwinder.stats.error_stats.record_with_log(
                SampleErrorKind::StackChunkReadFailure,
                || {
                    format!(
                        "read_memory failed for stack chunk at 0x{:x} ({} bytes): {e}",
                        chunk_addr.as_usize(),
                        current_size,
                    )
                },
            );
        })
        .with_context(|| {
            format!(
                "failed to read {} bytes of stack chunk at address 0x{:x}",
                current_size,
                chunk_addr.as_usize()
            )
        })?;

    let actual_size = get_member_usize(&this_chunk, STACK_CHUNK_SIZE_OFFSET);

    debug_log!(
        "Stack chunk metadata",
        "process_single_stack_chunk: chunk at 0x{:x}, actual_size={} (0x{:x})",
        chunk_addr.as_usize(),
        actual_size,
        actual_size
    );

    // Sanity check: reject obviously invalid sizes to prevent OOM
    if actual_size == 0 || actual_size > MAX_STACK_CHUNK_SIZE {
        unwinder.stats.error_stats.record_with_log(
            SampleErrorKind::StackChunkInvalidSize,
            || {
                format!(
                    "stack chunk at 0x{:x} reports size {actual_size} (0x{actual_size:x}); allowed [1, {MAX_STACK_CHUNK_SIZE}]",
                    chunk_addr.as_usize(),
                )
            },
        );
        return Err(Error::RuntimeError(format!(
            "invalid stack chunk size {} (0x{:x}) at address 0x{:x} (expected <= {})",
            actual_size,
            actual_size,
            chunk_addr.as_usize(),
            MAX_STACK_CHUNK_SIZE
        )));
    }

    // Chunks can vary in size; re-read with correct size if our initial guess was wrong
    if actual_size != current_size {
        this_chunk = unwinder
            .handle
            .read_memory(chunk_addr, actual_size)
            .inspect_err(|e| {
                unwinder.stats.error_stats.record_with_log(
                    SampleErrorKind::StackChunkReadFailure,
                    || {
                        format!(
                            "re-read of stack chunk at 0x{:x} ({actual_size} bytes after size discovery) failed: {e}",
                            chunk_addr.as_usize(),
                        )
                    },
                );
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
pub fn copy_stack_chunks<P: ProcessMemory, C: ThreadCapture, S: ControllerState, N: NativeState>(
    unwinder: &mut RemoteUnwinder<P, C, S, N>,
    tstate_addr: ThreadStateAddr,
) -> Result<StackChunkList> {
    // Maximum stack chunks to prevent infinite loops from corrupted chunk list
    const MAX_STACK_CHUNKS: usize = 1024;

    debug_log!(
        "Stack chunk copy start",
        "copy_stack_chunks: tstate_addr=0x{:x}, datastack_chunk offset={}",
        tstate_addr.as_usize(),
        unwinder.debug_offsets.thread_state.datastack_chunk
    );

    let mut chunks: Vec<StackChunkInfo> = Vec::with_capacity(16);

    // CPython offset values fit in usize on 64-bit platforms
    let mut chunk_addr = read_ptr(
        &unwinder.handle,
        tstate_addr.as_remote() + unwinder.debug_offsets.thread_state.datastack_chunk as usize,
    )
    .with_context(|| {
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
        ));
        chunks.push(chunk_info);

        if chunk_addr == prev_addr {
            unwinder
                .stats
                .error_stats
                .record_with_log(SampleErrorKind::StackChunkCycle, || {
                    format!(
                        "stack chunk at 0x{:x} self-references (chunks already walked: {})",
                        prev_addr.as_usize(),
                        chunks.len(),
                    )
                });
            return Err(Error::RuntimeError(
                "Stack chunk cycle detected (corrupted remote memory)".to_string(),
            ));
        }

        if chunks.len() > MAX_STACK_CHUNKS {
            let count = chunks.len();
            unwinder.stats.error_stats.record_with_log(
                SampleErrorKind::StackChunkTooMany,
                || {
                    format!(
                        "stack chunk list exceeded MAX_STACK_CHUNKS={MAX_STACK_CHUNKS} (observed {count}) starting from tstate 0x{:x}",
                        tstate_addr.as_usize(),
                    )
                },
            );
            return Err(Error::RuntimeError(format!(
                "Too many stack chunks ({count}) - possible corrupted chunk list",
            )));
        }
    }

    debug_log!(
        "Stack chunks copied",
        "copy_stack_chunks: copied {} chunks",
        chunks.len()
    );
    Ok(chunks)
}

pub fn find_frame_in_chunks(chunks: &StackChunkList, remote_ptr: FrameAddr) -> Option<&[u8]> {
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
        let base = chunk_addr + STACK_CHUNK_DATA_OFFSET;

        if remote_ptr >= base && remote_ptr < base + payload {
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

/// Reason why a frame was skipped (no FrameInfo produced).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameSkipReason {
    /// Code object address was null
    NullCodeObject,
    /// Frame is owned by the interpreter (internal, not user code)
    InterpreterOwned,
    /// Frame is owned by a frame object (e.g. `sys._getframe()` reference keeping it alive)
    FrameObjectOwned,
    /// Frame owner field contains an invalid value (likely memory corruption)
    GarbageOwner,
}

impl From<FrameSkipReason> for SampleErrorKind {
    fn from(reason: FrameSkipReason) -> Self {
        match reason {
            FrameSkipReason::NullCodeObject => SampleErrorKind::FrameInitialNullCode,
            FrameSkipReason::FrameObjectOwned => SampleErrorKind::FrameInitialFrameObjectOwned,
            FrameSkipReason::GarbageOwner => SampleErrorKind::FrameInitialGarbageOwner,
            // InterpreterOwned initial frames are not errors (filtered before reaching
            // this conversion), but From must be total so we fall back to generic failure.
            FrameSkipReason::InterpreterOwned => SampleErrorKind::FrameParseFailure,
        }
    }
}

/// Result of parsing a single frame from memory.
/// Provides named fields instead of an error-prone 3-tuple.
#[derive(Debug, PartialEq, Eq)]
pub struct ParsedFrame {
    /// The parsed frame info, or the reason it was skipped
    pub frame_result: std::result::Result<FrameInfo, FrameSkipReason>,
    /// Address of the next (caller) frame in the chain
    pub next_frame_addr: FrameAddr,
    /// `localsplus[0]` (first local slot, e.g. argument 0) read from the frame
    /// buffer. Used by import tracking to grab the `name` arg of
    /// `_find_and_load_unlocked` without an extra remote read.
    pub localsplus0: RemoteAddress,
}

/// Result of frame validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameValidation {
    /// Frame is valid for unwinding.
    Valid,
    /// Code object address is null — frame not yet initialized.
    NullCodeObject,
    /// Frame is owned by the interpreter (internal, not user code).
    InterpreterOwned,
    /// Frame is owned by a frame object (`sys._getframe()` or similar).
    FrameObjectOwned,
    /// Owner field has an invalid value (likely memory corruption).
    GarbageOwner(u8),
}

/// Validate whether a frame object is valid for unwinding.
pub fn validate_frame(
    frame: &RemoteInterpreterFrame,
    code_object_addr: CodeObjectAddr,
) -> FrameValidation {
    let owner = frame.owner();

    debug_log!(
        "Frame validation check",
        "validate_frame: code_object_addr=0x{:x}, owner={}",
        code_object_addr.as_usize(),
        owner
    );

    if code_object_addr.is_null() {
        debug_log!(
            "Frame invalid null code",
            "validate_frame: invalid - code_object_addr is null"
        );
        return FrameValidation::NullCodeObject;
    }

    if owner == FRAME_OWNED_BY_INTERPRETER {
        debug_log!(
            "Frame owned by interpreter",
            "validate_frame: skipping - FRAME_OWNED_BY_INTERPRETER"
        );
        return FrameValidation::InterpreterOwned;
    }

    if owner == FRAME_OWNED_BY_FRAME_OBJECT {
        debug_log!(
            "Frame owned by frame object",
            "validate_frame: skipping - FRAME_OWNED_BY_FRAME_OBJECT"
        );
        return FrameValidation::FrameObjectOwned;
    }

    if owner != FRAME_OWNED_BY_GENERATOR && owner != FRAME_OWNED_BY_THREAD {
        debug_log!(
            "Frame garbage owner",
            "validate_frame: error - invalid owner value {}",
            owner
        );
        return FrameValidation::GarbageOwner(owner);
    }

    debug_log!("Frame valid", "validate_frame: valid");
    FrameValidation::Valid
}

/// Parse a frame by reading from remote process memory.
///
/// # Errors
/// Returns an error if reading the frame from remote memory fails.
pub fn parse_frame_object<
    P: ProcessMemory,
    C: ThreadCapture,
    S: ControllerState,
    N: NativeState,
>(
    unwinder: &mut RemoteUnwinder<P, C, S, N>,
    address: FrameAddr,
    is_entry: bool,
) -> Result<ParsedFrame> {
    debug_log!(
        "Frame object parse",
        "parse_frame_object: parsing address=0x{:x}",
        address.as_usize()
    );

    let frame = RemoteInterpreterFrame::read(&unwinder.handle, address, &unwinder.debug_offsets)?;

    unwinder.stats.memory_reads += 1;
    unwinder.stats.memory_bytes_read += RemoteInterpreterFrame::buffer_size() as u64;

    process_interpreter_frame(unwinder, &frame, is_entry)
}

fn parse_frame_object_or_snapshot<
    P: ProcessMemory,
    C: ThreadCapture,
    S: ControllerState,
    N: NativeState,
>(
    unwinder: &mut RemoteUnwinder<P, C, S, N>,
    address: FrameAddr,
    is_entry: bool,
    frame_snapshot: Option<&FrameSnapshot>,
) -> Result<ParsedFrame> {
    if let Some(snapshot) = frame_snapshot {
        if snapshot.addr == address {
            return process_interpreter_frame(unwinder, &snapshot.frame, is_entry);
        }
    }

    parse_frame_object(unwinder, address, is_entry)
}

/// Parse a frame from cached stack chunks (faster than remote memory read).
///
/// # Errors
/// Returns an error if the frame is not found in chunks or if parsing fails.
pub fn parse_frame_from_chunks<
    P: ProcessMemory,
    C: ThreadCapture,
    S: ControllerState,
    N: NativeState,
>(
    unwinder: &mut RemoteUnwinder<P, C, S, N>,
    address: FrameAddr,
    chunks: &StackChunkList,
    is_entry: bool,
) -> Result<ParsedFrame> {
    let frame_data = find_frame_in_chunks(chunks, address).ok_or_else(|| {
        Error::RuntimeError(format!(
            "Frame at 0x{:x} not found in {} stack chunks",
            address.as_usize(),
            chunks.len()
        ))
    })?;

    let frame = RemoteInterpreterFrame::from_slice(frame_data, &unwinder.debug_offsets)?;

    process_interpreter_frame(unwinder, &frame, is_entry)
}

/// Process an interpreter frame and extract frame info.
///
/// Common logic shared by `parse_frame_object` and `parse_frame_from_chunks`.
fn process_interpreter_frame<
    P: ProcessMemory,
    C: ThreadCapture,
    S: ControllerState,
    N: NativeState,
>(
    unwinder: &mut RemoteUnwinder<P, C, S, N>,
    frame: &RemoteInterpreterFrame,
    is_entry: bool,
) -> Result<ParsedFrame> {
    let previous_frame = frame.previous();
    let code_object = frame.executable();
    let localsplus0 = frame.localsplus0();

    match validate_frame(frame, code_object) {
        FrameValidation::Valid => {}
        FrameValidation::NullCodeObject => {
            return Ok(ParsedFrame {
                frame_result: Err(FrameSkipReason::NullCodeObject),
                next_frame_addr: previous_frame,
                localsplus0,
            });
        }
        FrameValidation::InterpreterOwned => {
            return Ok(ParsedFrame {
                frame_result: Err(FrameSkipReason::InterpreterOwned),
                next_frame_addr: previous_frame,
                localsplus0,
            });
        }
        FrameValidation::FrameObjectOwned => {
            return Ok(ParsedFrame {
                frame_result: Err(FrameSkipReason::FrameObjectOwned),
                next_frame_addr: previous_frame,
                localsplus0,
            });
        }
        FrameValidation::GarbageOwner(owner) => {
            unwinder
                .stats
                .error_stats
                .record_with_log(SampleErrorKind::FrameUnknownOwner, || {
                    format!(
                        "interpreter frame with code_object=0x{:x} has invalid owner value {owner}",
                        code_object.as_usize(),
                    )
                });
            return Err(Error::RuntimeError(format!(
                "Invalid frame owner value {owner}"
            )));
        }
    }

    let instruction_pointer = frame.instr_ptr();

    debug_log!(
        "Interpreter frame decode",
        "process_interpreter_frame: code_object=0x{:x}, instruction_pointer=0x{:x}, previous_frame=0x{:x}",
        code_object.as_usize(),
        instruction_pointer.as_usize(),
        previous_frame.as_usize()
    );

    // Free-threaded builds have per-thread code caches (TLBC = Thread-Local Bytecode Cache)
    let tlbc_index = unwinder.runtime.get_tlbc_index(frame);

    let frame_info = parse_code_object(
        unwinder,
        code_object,
        instruction_pointer,
        tlbc_index,
        is_entry,
    )?;
    Ok(ParsedFrame {
        frame_result: Ok(frame_info),
        next_frame_addr: previous_frame,
        localsplus0,
    })
}

/// Explicit termination reason for frame chain walking.
///
/// Makes the termination reason explicit at the type level, preventing bugs where
/// a boolean flag might be forgotten or misinterpreted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameChainTermination {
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

impl FrameChainTermination {
    #[inline]
    #[must_use]
    pub fn stopped_at_cache(&self) -> bool {
        matches!(self, Self::StoppedAtCachedFrame { .. })
    }

    #[inline]
    #[must_use]
    pub fn is_incomplete(&self) -> bool {
        matches!(self, Self::IncompleteWalk { .. })
    }
}

/// Result of validating and recording a single frame in the chain.
enum FrameAction {
    /// Frame was recorded; continue walking.
    Continue,
    /// Frame matched the last profiled frame; stop walking (cache hit).
    StoppedAtCache,
}

/// Output buffers for collecting frame data during a chain walk.
struct FrameOutputBuffers<'a> {
    info: &'a mut Vec<FrameInfo>,
    addrs: &'a mut Vec<FrameAddr>,
}

/// Module name length cap when reading an import name from a remote process.
///
/// 256 bytes covers any sane dotted module name; anything beyond that is
/// almost certainly garbage memory or a hostile target trying to make us
/// allocate a lot. `read_py_str_raw` caps the read to this many codepoints.
const MAX_IMPORT_NAME_LEN: usize = 256;

const FROZEN_IMPORTLIB_BOOTSTRAP: &str = "<frozen importlib._bootstrap>";
const FIND_AND_LOAD_UNLOCKED: &str = "_find_and_load_unlocked";

#[inline]
fn is_find_and_load_unlocked(frame: &FrameInfo) -> bool {
    frame.is_func(FIND_AND_LOAD_UNLOCKED) && frame.is_file(FROZEN_IMPORTLIB_BOOTSTRAP)
}

#[inline]
fn is_in_frozen_importlib_bootstrap(frame: &FrameInfo) -> bool {
    frame.is_file(FROZEN_IMPORTLIB_BOOTSTRAP)
}

/// Tracks the in-flight import name across a frame chain walk and emits
/// `<import foo.bar>` synthetic frames at region boundaries.
///
/// The walk runs leaf -> base. The tracker watches for `_find_and_load_unlocked`
/// frames in `<frozen importlib._bootstrap>` (start of an import region) and
/// for the first non-importlib frame after one (end of the region). Synthetic
/// frames are pushed BEFORE the current frame so they end up on the base side
/// of the importlib block, which renders as the parent in flamegraphs.
struct ImportTracker {
    enabled: bool,
    pending_name: Option<String>,
}

impl ImportTracker {
    fn new(enabled: bool) -> Self {
        Self {
            enabled,
            pending_name: None,
        }
    }

    /// Inspect a successfully-parsed frame and emit a synthetic import frame
    /// when crossing a region boundary. Must be called BEFORE the frame itself
    /// is appended to the output.
    fn observe<P: ProcessMemory, C: ThreadCapture, S: ControllerState, N: NativeState>(
        &mut self,
        unwinder: &RemoteUnwinder<P, C, S, N>,
        frame: &FrameInfo,
        localsplus0: RemoteAddress,
        max_addrs: usize,
        output: &mut FrameOutputBuffers<'_>,
    ) {
        if !self.enabled {
            return;
        }

        if is_find_and_load_unlocked(frame) {
            // New importlib region begins — flush any prior region first.
            self.flush(max_addrs, output);
            if !localsplus0.is_null() {
                if let Ok(name) = read_py_str_raw(
                    &unwinder.handle,
                    &unwinder.debug_offsets,
                    localsplus0,
                    MAX_IMPORT_NAME_LEN,
                ) {
                    self.pending_name = Some(name);
                }
            }
        } else if !is_in_frozen_importlib_bootstrap(frame) {
            // Walked past the importlib region into normal code; emit the
            // synthetic so it sits on the base side of the importlib stack.
            self.flush(max_addrs, output);
        }
    }

    /// Push the pending `<import ...>` synthetic into the output, if any.
    fn flush(&mut self, max_addrs: usize, output: &mut FrameOutputBuffers<'_>) {
        if !self.enabled {
            return;
        }
        if let Some(name) = self.pending_name.take() {
            output
                .info
                .push(FrameInfo::synthetic(&format!("<import {name}>")));
            if output.addrs.len() < max_addrs {
                output.addrs.push(FrameAddr::NULL);
            }
        }
    }
}

/// Mutable state accumulated while recording frames during a chain walk.
struct FrameRecorder<'a> {
    frame_info: &'a mut Vec<FrameInfo>,
    frame_addrs: &'a mut Vec<FrameAddr>,
    max_addrs: usize,
    stats: &'a mut crate::stats::SampleErrorStats,
}

/// Validate a frame against the expected chain pointer and record it.
///
/// Returns `FrameAction::StoppedAtCache` when the frame matches `last_profiled_frame`,
/// indicating the rest of the stack can be retrieved from cache.
fn validate_and_record_frame(
    frame: FrameInfo,
    frame_addr: FrameAddr,
    prev_frame_addr: FrameAddr,
    last_profiled_frame: FrameAddr,
    recorder: &mut FrameRecorder<'_>,
) -> Result<FrameAction> {
    if !prev_frame_addr.is_null() && frame_addr != prev_frame_addr {
        recorder
            .stats
            .record_with_log(SampleErrorKind::FrameChainBroken, || {
                format!(
                    "frame chain broken: expected frame at 0x{:x}, got 0x{:x}",
                    prev_frame_addr.as_usize(),
                    frame_addr.as_usize(),
                )
            });
        return Err(Error::RuntimeError(format!(
            "Broken frame chain: expected frame at 0x{:x}, got 0x{:x}",
            prev_frame_addr.as_usize(),
            frame_addr.as_usize()
        )));
    }

    debug_log!(
        "Frame added",
        "process_frame_chain: adding frame to frame_info (frame_addr=0x{:x})",
        frame_addr.as_usize()
    );
    recorder.frame_info.push(frame);

    if recorder.frame_addrs.len() < recorder.max_addrs {
        recorder.frame_addrs.push(frame_addr);
    }

    if !last_profiled_frame.is_null() && frame_addr == last_profiled_frame {
        Ok(FrameAction::StoppedAtCache)
    } else {
        Ok(FrameAction::Continue)
    }
}

/// Outcome of processing a single frame in the chain walk.
enum SingleFrameOutcome {
    /// Frame processed; continue walking.
    Continue {
        next_frame_addr: FrameAddr,
        was_native: bool,
    },
    /// Frame matched the last profiled frame; stop walking. `next_frame_addr`
    /// is the matched frame's `previous` pointer (passed up so the fallback
    /// walk can resume there instead of re-pushing the matched frame).
    StoppedAtCache { next_frame_addr: FrameAddr },
}

struct SingleFrameInput<'a> {
    frame_addr: FrameAddr,
    prev_frame_addr: FrameAddr,
    prev_was_native: bool,
    frame_snapshot: Option<&'a FrameSnapshot>,
}

/// Process a single frame during the chain walk: parse, validate, and record it.
///
/// This handles parsing from stack chunks or remote memory, GC frame injection,
/// and cache-hit detection for a single frame address.
#[allow(clippy::too_many_arguments)]
fn process_single_frame<P: ProcessMemory, C: ThreadCapture, S: ControllerState, N: NativeState>(
    unwinder: &mut RemoteUnwinder<P, C, S, N>,
    chunks: &StackChunkList,
    ctx: &FrameWalkContext,
    input: SingleFrameInput<'_>,
    import_tracker: &mut ImportTracker,
    output: &mut FrameOutputBuffers,
) -> Result<SingleFrameOutcome> {
    let frame_addr = input.frame_addr;
    let is_entry = input.prev_was_native;
    let max_addrs = if ctx.max_addrs == 0 {
        FRAME_CACHE_MAX_FRAMES
    } else {
        ctx.max_addrs
    };

    let parsed = if chunks.is_empty() {
        parse_frame_object_or_snapshot(unwinder, frame_addr, is_entry, input.frame_snapshot)
            .with_context(|| format!("failed to parse frame at 0x{:x}", frame_addr.as_usize()))?
    } else {
        match parse_frame_from_chunks(unwinder, frame_addr, chunks, is_entry) {
            Ok(result) => result,
            Err(_) => {
                parse_frame_object_or_snapshot(unwinder, frame_addr, is_entry, input.frame_snapshot)
                    .with_context(|| {
                        format!("failed to parse frame at 0x{:x}", frame_addr.as_usize())
                    })?
            }
        }
    };

    if let Err(ref skip_reason) = parsed.frame_result {
        if output.info.is_empty() {
            // CPython's RETURN_VALUE clears f_executable on a dying frame AFTER
            // updating tstate->current_frame.  The chunk snapshot can therefore
            // capture a frame whose f_executable has been zeroed (NullCodeObject)
            // while our stale current_frame pointer still references it.
            // InterpreterOwned frames similarly carry no user code.
            // In both cases, skip the frame and continue — the `previous` pointer
            // leads to older, stable frames deeper in the chain.
            if *skip_reason != FrameSkipReason::InterpreterOwned
                && *skip_reason != FrameSkipReason::NullCodeObject
            {
                let error_kind = SampleErrorKind::from(*skip_reason);
                let captured_skip_reason = *skip_reason;
                unwinder.stats.error_stats.record_with_log(error_kind, || {
                    format!(
                        "initial frame at 0x{:x} unparseable ({captured_skip_reason:?})",
                        frame_addr.as_usize(),
                    )
                });
                return Err(Error::RuntimeError(
                    "Failed to parse initial frame in chain".to_string(),
                ));
            }
        }
    }

    let was_native = parsed.frame_result.is_err();

    if unwinder.python_config.gc && frame_addr == ctx.gc_frame {
        debug_log!(
            "GC synthetic frame",
            "process_frame_chain: adding GC synthetic frame to frame_info"
        );
        output.info.push(FrameInfo::synthetic("<GC>"));
        if output.addrs.len() < max_addrs {
            output.addrs.push(FrameAddr::NULL);
        }
    }

    if let Ok(f) = parsed.frame_result {
        // Inject `<import foo.bar>` frames at importlib region boundaries
        // before the real frame is recorded. The synthetic ends up on the
        // base side of the importlib stack — i.e. the parent in flamegraphs.
        import_tracker.observe(unwinder, &f, parsed.localsplus0, max_addrs, output);

        let mut recorder = FrameRecorder {
            frame_info: output.info,
            frame_addrs: output.addrs,
            max_addrs,
            stats: &mut unwinder.stats.error_stats,
        };
        match validate_and_record_frame(
            f,
            frame_addr,
            input.prev_frame_addr,
            ctx.last_profiled_frame,
            &mut recorder,
        )? {
            FrameAction::StoppedAtCache => {
                return Ok(SingleFrameOutcome::StoppedAtCache {
                    next_frame_addr: parsed.next_frame_addr,
                })
            }
            FrameAction::Continue => {}
        }
    }

    Ok(SingleFrameOutcome::Continue {
        next_frame_addr: parsed.next_frame_addr,
        was_native,
    })
}

/// Determine the final termination status after the frame chain walk completes.
fn determine_chain_termination<
    P: ProcessMemory,
    C: ThreadCapture,
    S: ControllerState,
    N: NativeState,
>(
    unwinder: &mut RemoteUnwinder<P, C, S, N>,
    cached_walk_resume: Option<FrameAddr>,
    base_frame_addr: FrameAddr,
    last_frame_addr: FrameAddr,
) -> FrameChainTermination {
    if cached_walk_resume.is_none()
        && !base_frame_addr.is_null()
        && last_frame_addr != base_frame_addr
    {
        unwinder
            .stats
            .error_stats
            .record_with_log(SampleErrorKind::FrameChainIncomplete, || {
                format!(
                    "frame walk did not reach base: expected 0x{:x}, got 0x{:x}",
                    base_frame_addr.as_usize(),
                    last_frame_addr.as_usize(),
                )
            });
        return FrameChainTermination::IncompleteWalk {
            expected_base: base_frame_addr,
            got: last_frame_addr,
        };
    }

    match cached_walk_resume {
        Some(walk_resume_addr) => FrameChainTermination::StoppedAtCachedFrame { walk_resume_addr },
        None => FrameChainTermination::FullyWalked,
    }
}

fn process_frame_chain_impl<
    P: ProcessMemory,
    C: ThreadCapture,
    S: ControllerState,
    N: NativeState,
>(
    unwinder: &mut RemoteUnwinder<P, C, S, N>,
    chunks: &StackChunkList,
    ctx: &FrameWalkContext,
    frame_snapshot: Option<&FrameSnapshot>,
    frame_info: &mut Vec<FrameInfo>,
    frame_addrs: &mut Vec<FrameAddr>,
) -> Result<FrameChainTermination> {
    let initial_frame_addr = ctx.initial_frame;
    let base_frame_addr = ctx.base_frame;
    let last_profiled_frame = ctx.last_profiled_frame;

    debug_log!(
        "Frame chain start",
        "process_frame_chain_impl: initial_frame_addr=0x{:x}, base_frame_addr=0x{:x}, gc_frame=0x{:x}, last_profiled_frame=0x{:x}",
        initial_frame_addr.as_usize(),
        base_frame_addr.as_usize(),
        ctx.gc_frame.as_usize(),
        last_profiled_frame.as_usize()
    );

    let mut frame_addr = initial_frame_addr;
    let mut prev_frame_addr = FrameAddr::NULL;
    let mut last_frame_addr = FrameAddr::NULL;
    // Limit at 1536 frames: typical stacks are < 100 frames. This catches bugs like
    // circular frame chains or corrupted memory before consuming excessive resources.
    const MAX_FRAMES: usize = 1024 + 512;
    let mut frame_count: usize = 0;
    let mut cached_walk_resume: Option<FrameAddr> = None;
    let mut prev_was_native = false;
    let mut import_tracker = ImportTracker::new(unwinder.python_config.track_imports);

    // Walk the frame chain: each frame's `previous` pointer leads to its caller
    while !frame_addr.is_null() {
        debug_log!(
            "Frame chain step",
            "process_frame_chain: processing frame_addr=0x{:x}",
            frame_addr.as_usize()
        );

        last_frame_addr = frame_addr;

        frame_count += 1;
        if frame_count > MAX_FRAMES {
            unwinder.stats.error_stats.record_with_log(
                SampleErrorKind::FrameChainTooMany,
                || {
                    format!(
                        "frame chain exceeded MAX_FRAMES={MAX_FRAMES} starting from 0x{:x}, last frame 0x{:x}",
                        initial_frame_addr.as_usize(),
                        frame_addr.as_usize(),
                    )
                },
            );
            return Err(Error::RuntimeError(
                "Too many stack frames (possible infinite loop)".to_string(),
            ));
        }

        let mut output = FrameOutputBuffers {
            info: frame_info,
            addrs: frame_addrs,
        };
        match process_single_frame(
            unwinder,
            chunks,
            ctx,
            SingleFrameInput {
                frame_addr,
                prev_frame_addr,
                prev_was_native,
                frame_snapshot,
            },
            &mut import_tracker,
            &mut output,
        )? {
            SingleFrameOutcome::StoppedAtCache { next_frame_addr } => {
                cached_walk_resume = Some(next_frame_addr);
                break;
            }
            SingleFrameOutcome::Continue {
                next_frame_addr,
                was_native,
            } => {
                prev_was_native = was_native;
                prev_frame_addr = next_frame_addr;
                frame_addr = next_frame_addr;
            }
        }
    }

    // The walk reached the base of the chain inside an importlib region — flush
    // so the synthetic still appears (even if there is no user code above it).
    let max_addrs = if ctx.max_addrs == 0 {
        FRAME_CACHE_MAX_FRAMES
    } else {
        ctx.max_addrs
    };
    let mut output = FrameOutputBuffers {
        info: frame_info,
        addrs: frame_addrs,
    };
    import_tracker.flush(max_addrs, &mut output);

    debug_log!(
        "Frame chain complete",
        "process_frame_chain_impl: completed with frame_count={}, cached_walk_resume={:?}",
        frame_count,
        cached_walk_resume.map(|a| format!("0x{:x}", a.as_usize()))
    );

    Ok(determine_chain_termination(
        unwinder,
        cached_walk_resume,
        base_frame_addr,
        last_frame_addr,
    ))
}

/// Clear last-profiled-frame pointers for all threads.
///
/// # Errors
/// Returns an error if writing to remote memory fails or the interpreter/thread list is corrupted.
// CPython offset values fit in usize on 64-bit platforms
pub fn clear_last_profiled_frames<
    P: ProcessMemory,
    C: ThreadCapture,
    S: ControllerState,
    N: NativeState,
>(
    unwinder: &mut RemoteUnwinder<P, C, S, N>,
) -> Result<()> {
    // Limits to prevent infinite loops from corrupted interpreter/thread lists
    const MAX_INTERPRETERS: usize = 64;
    const MAX_THREADS_PER_INTERP: usize = 4096;

    let mut current_interp = unwinder.interpreter_addr;
    let zero: usize = 0;
    let mut interp_count = 0;

    while !current_interp.is_null() {
        interp_count += 1;
        if interp_count > MAX_INTERPRETERS {
            return Err(Error::RuntimeError(
                "Too many interpreters - possible corrupted interpreter list".to_string(),
            ));
        }

        let tstate_addr_raw = unwinder
            .handle
            .read_ptr(
                current_interp.as_remote()
                    + unwinder.debug_offsets.interpreter_state.threads_head as usize,
            )
            .unwrap_or(RemoteAddress::NULL);

        let mut tstate_addr = ThreadStateAddr::new(tstate_addr_raw.as_usize());
        let mut thread_count = 0;

        while !tstate_addr.is_null() {
            thread_count += 1;
            if thread_count > MAX_THREADS_PER_INTERP {
                return Err(Error::RuntimeError(
                    "Too many threads - possible corrupted thread list".to_string(),
                ));
            }

            let next_raw = unwinder
                .handle
                .read_ptr(
                    tstate_addr.as_remote() + unwinder.debug_offsets.thread_state.next as usize,
                )
                .unwrap_or(RemoteAddress::NULL);

            let interp_back = unwinder
                .handle
                .read_ptr(
                    tstate_addr.as_remote() + unwinder.debug_offsets.thread_state.interp as usize,
                )
                .unwrap_or(RemoteAddress::NULL);
            let interp_matches = interp_back == current_interp.as_remote();

            if interp_matches {
                let lpf_addr = tstate_addr.as_remote()
                    + unwinder.debug_offsets.thread_state.last_profiled_frame as usize;
                let _ = unwinder.handle.write_memory(lpf_addr, &zero.to_ne_bytes());
            }

            tstate_addr = ThreadStateAddr::new(next_raw.as_usize());
        }

        let next_interp_raw = unwinder
            .handle
            .read_ptr(
                current_interp.as_remote() + unwinder.debug_offsets.interpreter_state.next as usize,
            )
            .unwrap_or(RemoteAddress::NULL);
        current_interp = InterpreterStateAddr::new(next_interp_raw.as_usize());
    }

    Ok(())
}

/// Try a full cache hit. Returns Some(Ok(frames)) on hit, Some(Err(())) on error, None on miss.
fn try_full_cache_hit<P: ProcessMemory, C: ThreadCapture, S: ControllerState, N: NativeState>(
    unwinder: &mut RemoteUnwinder<P, C, S, N>,
    frame_addr: FrameAddr,
    last_profiled_frame: FrameAddr,
    thread_id: u64,
    frame_snapshot: Option<&FrameSnapshot>,
) -> Option<std::result::Result<FrameList, ()>> {
    let cache_result =
        unwinder
            .frame_cache_mut()?
            .lookup(thread_id, frame_addr, last_profiled_frame);

    match cache_result {
        FrameCacheLookup::FullHit(cached_frames) => {
            let cached_rc = cached_frames.as_cached_rc()?.clone();

            // Re-read current frame for updated line numbers (parent frames are stable)
            let parsed =
                match parse_frame_object_or_snapshot(unwinder, frame_addr, false, frame_snapshot) {
                    Ok(result) => result,
                    Err(e) => {
                        debug_log!(
                            "Cache hit parse failed",
                            "try_full_cache_hit: parse_frame_object failed: {:?}",
                            e
                        );
                        return Some(Err(()));
                    }
                };

            unwinder.stats.frames_read_from_memory += 1;

            let result = if let Ok(current_frame) = parsed.frame_result {
                if cached_rc.len() > 1 {
                    FrameList::chain(vec![current_frame], cached_rc, 1)
                } else {
                    FrameList::owned(vec![current_frame])
                }
            } else if cached_rc.len() > 1 {
                FrameList::chain(vec![], cached_rc, 1)
            } else {
                FrameList::new()
            };

            Some(Ok(result))
        }
        FrameCacheLookup::PartialHit { .. } | FrameCacheLookup::Miss => None,
    }
}

/// Extend frame list from cache or walk the remaining chain from memory.
///
/// `walk_resume_addr` comes from `FrameChainTermination::StoppedAtCachedFrame`.
/// Returns `Ok(true)` on success, `Ok(false)` if the continuation walk was
/// incomplete (caller should return an empty `FrameList`).
fn extend_from_cache_or_walk<
    P: ProcessMemory,
    C: ThreadCapture,
    S: ControllerState,
    N: NativeState,
>(
    unwinder: &mut RemoteUnwinder<P, C, S, N>,
    chunks: &StackChunkList,
    ctx: &FrameWalkContext,
    walk_resume_addr: FrameAddr,
    frame_info: &mut Vec<FrameInfo>,
    frame_addrs: &mut Vec<FrameAddr>,
) -> Result<bool> {
    let thread_id = ctx.thread_id.as_u64();
    let last_profiled_frame = ctx.last_profiled_frame;

    let cache_hit = unwinder.frame_cache().and_then(|cache| {
        cache.lookup_and_extend(
            thread_id,
            last_profiled_frame,
            frame_info,
            frame_addrs,
            FRAME_CACHE_MAX_FRAMES,
        )
    });

    if cache_hit.is_some() {
        return Ok(true);
    }

    // Cache miss during partial hit: the cached frame was evicted or invalidated.
    // Resume walking at `walk_resume_addr` (the matched frame's `previous`), not
    // at the matched frame itself — the primary walk already pushed it. NULL
    // means the matched frame was the base, so nothing more to walk.
    if walk_resume_addr.is_null() {
        return Ok(true);
    }

    let frames_before_walk = frame_info.len();

    let continuation_ctx = FrameWalkContext {
        initial_frame: walk_resume_addr,
        base_frame: ctx.base_frame,
        gc_frame: ctx.gc_frame,
        last_profiled_frame: FrameAddr::NULL,
        thread_id: ctx.thread_id,
        max_addrs: FRAME_CACHE_MAX_FRAMES,
    };

    let chain_result = process_frame_chain_impl(
        unwinder,
        chunks,
        &continuation_ctx,
        None,
        frame_info,
        frame_addrs,
    )?;

    if chain_result.is_incomplete() {
        debug_log!(
            "Continuation walk rejected",
            "extend_from_cache_or_walk: continuation walk incomplete - sample rejected"
        );
        return Ok(false);
    }

    unwinder.stats.frames_read_from_memory += (frame_info.len() - frames_before_walk) as u64;

    Ok(true)
}

fn collect_frames_with_cache_impl<
    P: ProcessMemory,
    C: ThreadCapture,
    S: ControllerState,
    N: NativeState,
>(
    unwinder: &mut RemoteUnwinder<P, C, S, N>,
    chunks: &StackChunkList,
    ctx: &FrameWalkContext,
    thread_state: ThreadStateAddr,
    frame_snapshot: Option<&FrameSnapshot>,
) -> Result<FrameList> {
    let frame_addr = ctx.initial_frame;
    let base_frame_addr = ctx.base_frame;
    let gc_frame = ctx.gc_frame;
    let last_profiled_frame = ctx.last_profiled_frame;
    let thread_id = ctx.thread_id.as_u64();

    debug_log!(
        "Cached collect start",
        "collect_frames_with_cache_impl: frame_addr=0x{:x}, base_frame=0x{:x}, gc_frame=0x{:x}, last_profiled_frame=0x{:x}, thread_id={}",
        frame_addr.as_usize(),
        base_frame_addr.as_usize(),
        gc_frame.as_usize(),
        last_profiled_frame.as_usize(),
        thread_id
    );

    match try_full_cache_hit(
        unwinder,
        frame_addr,
        last_profiled_frame,
        thread_id,
        frame_snapshot,
    ) {
        Some(Ok(frame_list)) => {
            debug_log!(
                "Full cache hit",
                "collect_frames_with_cache_impl: full cache hit"
            );
            return Ok(frame_list);
        }
        Some(Err(())) => {
            debug_log!(
                "Cache hit validation failed",
                "collect_frames_with_cache_impl: full cache hit failed"
            );
            unwinder.stats.error_stats.record_with_log(
                SampleErrorKind::CodeObjectReadFailure,
                || {
                    format!(
                        "cache validation failed for frame walk starting at 0x{:x}",
                        frame_addr.as_usize(),
                    )
                },
            );
            return Err(Error::RuntimeError("Full cache hit failed".to_string()));
        }
        None => {
            debug_log!(
                "Cache miss",
                "collect_frames_with_cache_impl: cache miss, processing frame chain"
            );
        }
    }

    let copied_chunks = if chunks.is_empty() {
        match copy_stack_chunks(unwinder, thread_state) {
            Ok(copied_chunks) => Some(copied_chunks),
            Err(err) => {
                tracing::debug!(
                    error = %err,
                    "failed to snapshot stack chunks after frame-cache miss; falling back to live frame reads"
                );
                None
            }
        }
    } else {
        None
    };
    let chunks = copied_chunks.as_ref().unwrap_or(chunks);

    let mut frame_info: Vec<FrameInfo> = Vec::new();
    let mut frame_addrs: Vec<FrameAddr> = Vec::with_capacity(FRAME_CACHE_MAX_FRAMES);

    let initial_ctx = FrameWalkContext {
        initial_frame: frame_addr,
        base_frame: base_frame_addr,
        gc_frame,
        last_profiled_frame,
        thread_id: ctx.thread_id,
        max_addrs: FRAME_CACHE_MAX_FRAMES,
    };

    let chain_result = process_frame_chain_impl(
        unwinder,
        chunks,
        &initial_ctx,
        frame_snapshot,
        &mut frame_info,
        &mut frame_addrs,
    )?;

    // Check if frame walk reached base_frame. If not (incomplete walk), reject the sample.
    // This happens when base_frame is specified but the walk didn't reach it (e.g., missing memory).
    if chain_result.is_incomplete() {
        debug_log!(
            "Incomplete walk rejected",
            "collect_frames_with_cache_impl: incomplete walk - sample rejected"
        );
        return Ok(FrameList::new());
    }

    let walk_resume_addr =
        if let FrameChainTermination::StoppedAtCachedFrame { walk_resume_addr } = chain_result {
            Some(walk_resume_addr)
        } else {
            None
        };

    unwinder.stats.frames_read_from_memory += frame_info.len() as u64;

    if let Some(walk_resume_addr) = walk_resume_addr {
        let extended = extend_from_cache_or_walk(
            unwinder,
            chunks,
            ctx,
            walk_resume_addr,
            &mut frame_info,
            &mut frame_addrs,
        )?;
        if !extended {
            return Ok(FrameList::new());
        }
    }

    // Store in cache - validation already done above via is_incomplete() check
    if let Some(cache) = unwinder.frame_cache_mut() {
        let rc = cache.store(thread_id, thread_state, frame_info, frame_addrs);
        Ok(FrameList::from_cache(rc))
    } else {
        Ok(FrameList::owned(frame_info))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{StackChunkInfo, StackChunkList};
    use chronon_process::RemoteAddress;
    use chronon_python_engine::offsets::STACK_CHUNK_DATA_OFFSET;

    fn addr(val: usize) -> FrameAddr {
        FrameAddr::new(val)
    }

    /// Create a test stack chunk with specified parameters
    fn create_test_chunk(remote_addr: usize, size: usize) -> StackChunkInfo {
        let local_copy = vec![0u8; size];
        StackChunkInfo {
            remote_addr: RemoteAddress::new(remote_addr),
            size,
            local_copy,
        }
    }

    /// Create a chunk list with the specified chunks
    fn create_chunk_list(chunks: Vec<StackChunkInfo>) -> StackChunkList {
        chunks
    }

    fn make_frame(file: &str, func: &str) -> FrameInfo {
        FrameInfo::new(
            file,
            chronon_python_engine::LocationInfo::default(),
            func,
            None,
            false,
        )
    }

    #[test]
    fn import_predicates_match_frozen_importlib() {
        let f = make_frame("<frozen importlib._bootstrap>", "_find_and_load_unlocked");
        assert!(is_find_and_load_unlocked(&f));
        assert!(is_in_frozen_importlib_bootstrap(&f));

        let other = make_frame("<frozen importlib._bootstrap>", "_handle_fromlist");
        assert!(!is_find_and_load_unlocked(&other));
        assert!(is_in_frozen_importlib_bootstrap(&other));

        let user = make_frame("/app/main.py", "main");
        assert!(!is_find_and_load_unlocked(&user));
        assert!(!is_in_frozen_importlib_bootstrap(&user));
    }

    #[test]
    fn import_tracker_disabled_is_a_noop() {
        let mut tracker = ImportTracker::new(false);
        // Even with a queued name, a disabled tracker should never emit anything.
        tracker.pending_name = Some("foo".into());
        let mut info = Vec::new();
        let mut addrs = Vec::new();
        let mut output = FrameOutputBuffers {
            info: &mut info,
            addrs: &mut addrs,
        };
        tracker.flush(64, &mut output);
        assert!(info.is_empty());
        assert!(addrs.is_empty());
    }

    #[test]
    fn import_tracker_flush_emits_synthetic_with_module_name() {
        let mut tracker = ImportTracker::new(true);
        tracker.pending_name = Some("foo.bar".into());

        let mut info = Vec::new();
        let mut addrs = Vec::new();
        {
            let mut output = FrameOutputBuffers {
                info: &mut info,
                addrs: &mut addrs,
            };
            tracker.flush(64, &mut output);
        }

        assert_eq!(info.len(), 1);
        assert_eq!(info[0].func_name.as_ref(), "<import foo.bar>");
        assert!(info[0].is_synthetic());
        assert_eq!(addrs, vec![FrameAddr::NULL]);

        // Pending should be cleared after a flush so a second call is a no-op.
        let info_len = info.len();
        {
            let mut output = FrameOutputBuffers {
                info: &mut info,
                addrs: &mut addrs,
            };
            tracker.flush(64, &mut output);
        }
        assert_eq!(info.len(), info_len);
    }

    #[test]
    fn import_tracker_flush_respects_max_addrs() {
        let mut tracker = ImportTracker::new(true);
        tracker.pending_name = Some("os".into());

        let mut info = Vec::new();
        let mut addrs = vec![FrameAddr::new(0x1); 4];
        let mut output = FrameOutputBuffers {
            info: &mut info,
            addrs: &mut addrs,
        };
        // addrs is already at the cap — info still grows but addrs must not.
        tracker.flush(4, &mut output);
        assert_eq!(info.len(), 1);
        assert_eq!(addrs.len(), 4);
    }

    #[test]
    fn test_find_frame_in_chunks_empty_list() {
        let chunks = create_chunk_list(vec![]);
        let result = find_frame_in_chunks(&chunks, addr(0x1000));
        assert!(result.is_none());
    }

    #[test]
    fn test_find_frame_in_chunks_null_address() {
        let chunks = create_chunk_list(vec![create_test_chunk(0x1000, 4096)]);
        let result = find_frame_in_chunks(&chunks, FrameAddr::NULL);
        assert!(result.is_none());
    }

    #[test]
    fn test_find_frame_in_chunks_found_in_single_chunk() {
        let chunk_addr = 0x1000;
        let chunk_size = 4096;
        let mut chunk = create_test_chunk(chunk_addr, chunk_size);

        // Put recognizable data in the data region
        chunk.local_copy[STACK_CHUNK_DATA_OFFSET + 100] = 0xAB;
        chunk.local_copy[STACK_CHUNK_DATA_OFFSET + 101] = 0xCD;

        let chunks = create_chunk_list(vec![chunk]);

        let frame_addr = addr(chunk_addr + STACK_CHUNK_DATA_OFFSET + 100);
        let result = find_frame_in_chunks(&chunks, frame_addr);

        assert!(result.is_some());
        let data = result.unwrap();
        assert_eq!(data[0], 0xAB);
        assert_eq!(data[1], 0xCD);
    }

    #[test]
    fn test_find_frame_in_chunks_found_at_data_boundary() {
        let chunk_addr = 0x1000;
        let chunk_size = 4096;
        let mut chunk = create_test_chunk(chunk_addr, chunk_size);
        chunk.local_copy[STACK_CHUNK_DATA_OFFSET] = 0x42;

        let chunks = create_chunk_list(vec![chunk]);

        let frame_addr = addr(chunk_addr + STACK_CHUNK_DATA_OFFSET);
        let result = find_frame_in_chunks(&chunks, frame_addr);

        assert!(result.is_some());
        assert_eq!(result.unwrap()[0], 0x42);
    }

    #[test]
    fn test_find_frame_in_chunks_found_in_second_chunk() {
        let chunk1 = create_test_chunk(0x1000, 4096);
        let mut chunk2 = create_test_chunk(0x5000, 4096);
        chunk2.local_copy[STACK_CHUNK_DATA_OFFSET + 50] = 0xEF;

        let stack_chunks = create_chunk_list(vec![chunk1, chunk2]);

        let frame_addr = addr(0x5000 + STACK_CHUNK_DATA_OFFSET + 50);
        let result = find_frame_in_chunks(&stack_chunks, frame_addr);

        assert!(result.is_some());
        assert_eq!(result.unwrap()[0], 0xEF);
    }

    #[test]
    fn test_find_frame_in_chunks_before_chunk() {
        let chunks = create_chunk_list(vec![create_test_chunk(0x5000, 1024)]);
        let result = find_frame_in_chunks(&chunks, addr(0x4000));
        assert!(result.is_none());
    }

    #[test]
    fn test_find_frame_in_chunks_after_chunk() {
        let chunks = create_chunk_list(vec![create_test_chunk(0x6000, 1024)]);
        let result = find_frame_in_chunks(&chunks, addr(0x6000 + 2000));
        assert!(result.is_none());
    }

    #[test]
    fn test_find_frame_in_chunks_in_metadata_region() {
        let chunks = create_chunk_list(vec![create_test_chunk(0x7000, 1024)]);
        // Address in the metadata region (before STACK_CHUNK_DATA_OFFSET)
        let frame_addr = addr(0x7000 + 8);
        let result = find_frame_in_chunks(&chunks, frame_addr);
        assert!(result.is_none());
    }

    #[test]
    fn test_find_frame_in_chunks_at_exact_chunk_end() {
        let chunk_addr = 0xc000;
        let chunk_size = 1024;
        let chunks = create_chunk_list(vec![create_test_chunk(chunk_addr, chunk_size)]);

        // Frame exactly at chunk end boundary (exclusive)
        let frame_addr = addr(chunk_addr + chunk_size);
        let result = find_frame_in_chunks(&chunks, frame_addr);
        assert!(result.is_none());
    }

    #[test]
    fn test_find_frame_in_chunks_in_gap_between_chunks() {
        let chunk1 = create_test_chunk(0x1000, 1024);
        let chunk2 = create_test_chunk(0x3000, 1024);
        let stack_chunks = create_chunk_list(vec![chunk1, chunk2]);

        // Address in the gap between chunks
        let result = find_frame_in_chunks(&stack_chunks, addr(0x2000));
        assert!(result.is_none());
    }

    #[test]
    fn test_find_frame_in_chunks_last_byte() {
        let chunk_addr = 0x4000;
        let chunk_size = 1024;
        let mut chunk = create_test_chunk(chunk_addr, chunk_size);
        chunk.local_copy[chunk_size - 1] = 0xFF;

        let chunks = create_chunk_list(vec![chunk]);

        // Frame at the very last valid byte
        let frame_addr = addr(chunk_addr + chunk_size - 1);
        let result = find_frame_in_chunks(&chunks, frame_addr);

        assert!(result.is_some());
        let slice = result.unwrap();
        assert_eq!(slice.len(), 1);
        assert_eq!(slice[0], 0xFF);
    }

    #[test]
    fn test_frame_chain_termination_incomplete() {
        let term = FrameChainTermination::IncompleteWalk {
            expected_base: addr(0x9000),
            got: addr(0x1000),
        };

        assert!(!term.stopped_at_cache());
        assert!(term.is_incomplete());
    }

    #[test]
    fn test_find_frame_malformed_chunk_size() {
        // Chunk with size smaller than STACK_CHUNK_DATA_OFFSET
        // This is malformed - should be skipped
        let chunk = StackChunkInfo {
            remote_addr: RemoteAddress::new(0x8000),
            size: STACK_CHUNK_DATA_OFFSET - 1, // Smaller than header
            local_copy: vec![0u8; STACK_CHUNK_DATA_OFFSET - 1],
        };

        let chunks = create_chunk_list(vec![chunk]);

        // Any address in this malformed chunk should not be found
        let result = find_frame_in_chunks(&chunks, addr(0x8000 + STACK_CHUNK_DATA_OFFSET));
        assert!(result.is_none());
    }

    #[test]
    fn test_find_frame_multiple_chunks_last() {
        // Create multiple chunks and find frame in the last one
        let chunk1 = create_test_chunk(0x1000, 1024);
        let chunk2 = create_test_chunk(0x3000, 1024);
        let mut chunk3 = create_test_chunk(0x5000, 1024);
        chunk3.local_copy[STACK_CHUNK_DATA_OFFSET + 10] = 0x99;

        let stack_chunks = create_chunk_list(vec![chunk1, chunk2, chunk3]);

        let frame_addr = addr(0x5000 + STACK_CHUNK_DATA_OFFSET + 10);
        let result = find_frame_in_chunks(&stack_chunks, frame_addr);

        assert!(result.is_some());
        assert_eq!(result.unwrap()[0], 0x99);
    }

    #[test]
    fn test_find_frame_first_byte_of_data() {
        // Test finding the very first valid byte of data region
        let chunk_addr = 0xa000;
        let chunk_size = 2048;
        let mut chunk = create_test_chunk(chunk_addr, chunk_size);
        chunk.local_copy[STACK_CHUNK_DATA_OFFSET] = 0x11;

        let chunks = create_chunk_list(vec![chunk]);

        let frame_addr = addr(chunk_addr + STACK_CHUNK_DATA_OFFSET);
        let result = find_frame_in_chunks(&chunks, frame_addr);

        assert!(result.is_some());
        assert_eq!(result.unwrap()[0], 0x11);
    }

    #[test]
    fn test_find_frame_chunk_size_equals_header() {
        // Chunk size exactly equals STACK_CHUNK_DATA_OFFSET (zero payload)
        let chunk = StackChunkInfo {
            remote_addr: RemoteAddress::new(0xb000),
            size: STACK_CHUNK_DATA_OFFSET,
            local_copy: vec![0u8; STACK_CHUNK_DATA_OFFSET],
        };

        let chunks = create_chunk_list(vec![chunk]);

        // No valid data region, so any lookup should fail
        let result = find_frame_in_chunks(&chunks, addr(0xb000 + STACK_CHUNK_DATA_OFFSET));
        assert!(result.is_none());
    }

    #[test]
    fn test_find_frame_large_offset_within_chunk() {
        // Test with large offset near end of chunk
        let chunk_addr = 0xd000;
        let chunk_size = 8192;
        let mut chunk = create_test_chunk(chunk_addr, chunk_size);

        // Put data near the end
        let offset = chunk_size - 10;
        chunk.local_copy[offset] = 0x77;

        let chunks = create_chunk_list(vec![chunk]);

        let frame_addr = addr(chunk_addr + offset);
        let result = find_frame_in_chunks(&chunks, frame_addr);

        assert!(result.is_some());
        let slice = result.unwrap();
        assert_eq!(slice[0], 0x77);
        assert_eq!(slice.len(), 10); // Should have 10 bytes remaining
    }
}
