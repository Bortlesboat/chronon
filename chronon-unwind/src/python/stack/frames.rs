//! Frame Walking - Collecting Python Stack Traces from Remote Memory.
//!
//! Frames live in "stack chunks" (large contiguous memory regions) and are linked
//! via the `previous` pointer. For efficiency, we bulk-copy entire stack chunks
//! to local memory to avoid per-frame syscalls.

use crate::python::objects::code::parse_code_object;
use crate::python::stack::prefetch::FrameSnapshot;
use crate::stats::SampleErrorKind;
use crate::types::frame::{
    FrameCacheAnchor, FrameList, FrameWalkContext, StackChunkInfo, StackChunkList,
};
use crate::unwinder::{ControllerState, NativeState, RemoteUnwinder};
use crate::{IncompleteFrameWalkReason, ProcessMemory};
use chronon_process::capture::ThreadCapture;
use chronon_process::debug_log;
use chronon_process::{Error, ErrorContext, RemoteAddress, RemoteRead, Result};
use chronon_python_engine::buffer::get_member_usize;
use chronon_python_engine::constants::FRAME_CACHE_MAX_FRAMES;
use chronon_python_engine::objects::reading::{read_ptr, read_py_str_raw};
use chronon_python_engine::objects::remote::RemoteInterpreterFrame;
use chronon_python_engine::offsets::{
    FRAME_OWNED_BY_FRAME_OBJECT, FRAME_OWNED_BY_GENERATOR, FRAME_OWNED_BY_INTERPRETER,
    FRAME_OWNED_BY_THREAD, PY_DATA_STACK_CHUNK_SIZE, STACK_CHUNK_DATA_OFFSET,
    STACK_CHUNK_PREVIOUS_OFFSET, STACK_CHUNK_SIZE_OFFSET,
};
use chronon_python_engine::{CodeObjectAddr, FrameAddr, FrameInfo, ThreadStateAddr};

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

/// Walks a Python frame chain, parsing each frame either from owned stack-chunk
/// snapshots or via a remote read. Owns the output buffers and all per-walk
/// transition state while borrowing the unwinder for memory access and caches.
pub(crate) struct FrameWalker<
    'a,
    P: ProcessMemory,
    C: ThreadCapture,
    S: ControllerState,
    N: NativeState,
> {
    unwinder: &'a mut RemoteUnwinder<P, C, S, N>,
    chunks: StackChunkList,
    ctx: FrameWalkContext,
    owner_tstate: ThreadStateAddr,
    top_frame_snapshot: Option<FrameSnapshot>,
    frame_info: Vec<FrameInfo>,
    frame_addrs: Vec<FrameAddr>,
    frame_addr: FrameAddr,
    prev_frame_addr: FrameAddr,
    next_frame_addr: FrameAddr,
    last_frame_addr: FrameAddr,
    frame_count: usize,
    prev_was_native: bool,
    imports: ImportTracker,
}

impl<'a, P: ProcessMemory, C: ThreadCapture, S: ControllerState, N: NativeState>
    FrameWalker<'a, P, C, S, N>
{
    pub(crate) fn new(
        unwinder: &'a mut RemoteUnwinder<P, C, S, N>,
        ctx: FrameWalkContext,
        chunks: StackChunkList,
        owner_tstate: ThreadStateAddr,
        top_frame_snapshot: Option<FrameSnapshot>,
    ) -> Self {
        let imports = ImportTracker::new(unwinder.core.python_config.track_imports);
        Self {
            unwinder,
            chunks,
            ctx,
            owner_tstate,
            top_frame_snapshot,
            frame_info: Vec::new(),
            frame_addrs: Vec::new(),
            frame_addr: ctx.initial_frame,
            prev_frame_addr: FrameAddr::NULL,
            next_frame_addr: FrameAddr::NULL,
            last_frame_addr: FrameAddr::NULL,
            frame_count: 0,
            prev_was_native: false,
            imports,
        }
    }

    /// Collect all frames, using cache if available. Returns zero-copy `FrameList` when possible.
    ///
    /// # Errors
    /// Returns an error if reading frame data from remote memory fails.
    pub(crate) fn collect(self) -> Result<FrameList> {
        if self.unwinder.is_frame_cache_enabled() {
            return self.collect_with_cache();
        }
        let (frames, _) = self.collect_uncached_with_status()?;
        Ok(frames)
    }

    /// Collect frames without cache, returning both frames and incomplete reason (if any).
    ///
    /// # Errors
    /// Returns an error if reading frame data from remote memory fails.
    pub(crate) fn collect_uncached_with_status(
        mut self,
    ) -> Result<(FrameList, Option<IncompleteFrameWalkReason>)> {
        let result = self.walk_chain()?;
        let incomplete_reason =
            if let FrameChainTermination::IncompleteWalk {
                expected_base, got, ..
            } = result
            {
                Some(IncompleteFrameWalkReason::BaseFrameNotReached {
                    expected_base: expected_base.as_usize(),
                    actual: got.as_usize(),
                })
            } else {
                None
            };
        Ok((FrameList::owned(self.frame_info), incomplete_reason))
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
        .core
        .handle
        .read_memory(chunk_addr, current_size)
        .inspect_err(|e| {
            unwinder.core.stats.error_stats.record_with_log(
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
        unwinder.core.stats.error_stats.record_with_log(
            SampleErrorKind::StackChunkInvalidSize,
            || {
                format!(
                    "stack chunk at 0x{:x} reports size {actual_size} (0x{actual_size:x}); allowed [1, {MAX_STACK_CHUNK_SIZE}]",
                    chunk_addr.as_usize(),
                )
            },
        );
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
            .core.handle
            .read_memory(chunk_addr, actual_size)
            .inspect_err(|e| {
                unwinder.core.stats.error_stats.record_with_log(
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
        unwinder.core.debug_offsets.thread_state.datastack_chunk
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
            unwinder.core.stats.error_stats.record_with_log(
                SampleErrorKind::StackChunkCycle,
                || {
                    format!(
                        "stack chunk at 0x{:x} self-references (chunks already walked: {})",
                        prev_addr.as_usize(),
                        chunks.len(),
                    )
                },
            );
            return Err(invalid_frame_structure(FrameStructureError::ChunkCycle {
                address: prev_addr.as_usize(),
            }));
        }

        if chunks.len() > MAX_STACK_CHUNKS {
            let count = chunks.len();
            unwinder.core.stats.error_stats.record_with_log(
                SampleErrorKind::StackChunkTooMany,
                || {
                    format!(
                        "stack chunk list exceeded MAX_STACK_CHUNKS={MAX_STACK_CHUNKS} (observed {count}) starting from tstate 0x{:x}",
                        tstate_addr.as_usize(),
                    )
                },
            );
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

/// Reason a frame could not produce user-code frame information.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameSkipReason {
    /// Code object address was null
    NullCodeObject,
    /// Frame is owned by the interpreter (internal, not user code)
    InterpreterOwned,
    /// Frame is owned by a frame object (e.g. `sys._getframe()` reference keeping it alive)
    FrameObjectOwned,
    /// Frame owner field contains an invalid value (likely memory corruption)
    GarbageOwner(u8),
}

impl FrameSkipReason {
    fn initial_error_kind(self) -> Option<SampleErrorKind> {
        match self {
            Self::NullCodeObject | Self::InterpreterOwned => None,
            Self::FrameObjectOwned => Some(SampleErrorKind::FrameInitialFrameObjectOwned),
            Self::GarbageOwner(_) => Some(SampleErrorKind::FrameInitialGarbageOwner),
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

/// Validate whether a frame object is valid for unwinding. The outer error
/// means the owner field could not be read; the inner one means it was read and
/// the frame is not user code.
pub fn validate_frame(
    frame: &RemoteInterpreterFrame,
    code_object_addr: CodeObjectAddr,
) -> crate::Result<std::result::Result<(), FrameSkipReason>> {
    Ok(validate_frame_result(code_object_addr, frame.owner()?))
}

fn validate_frame_result(
    code_object_addr: CodeObjectAddr,
    owner: u8,
) -> std::result::Result<(), FrameSkipReason> {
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
        return Err(FrameSkipReason::NullCodeObject);
    }

    if owner == FRAME_OWNED_BY_INTERPRETER {
        debug_log!(
            "Frame owned by interpreter",
            "validate_frame: skipping - FRAME_OWNED_BY_INTERPRETER"
        );
        return Err(FrameSkipReason::InterpreterOwned);
    }

    if owner == FRAME_OWNED_BY_FRAME_OBJECT {
        debug_log!(
            "Frame owned by frame object",
            "validate_frame: skipping - FRAME_OWNED_BY_FRAME_OBJECT"
        );
        return Err(FrameSkipReason::FrameObjectOwned);
    }

    if owner != FRAME_OWNED_BY_GENERATOR && owner != FRAME_OWNED_BY_THREAD {
        debug_log!(
            "Frame garbage owner",
            "validate_frame: error - invalid owner value {}",
            owner
        );
        return Err(FrameSkipReason::GarbageOwner(owner));
    }

    debug_log!("Frame valid", "validate_frame: valid");
    Ok(())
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

    let frame =
        RemoteInterpreterFrame::read(&unwinder.core.handle, address, &unwinder.core.debug_offsets)?;

    unwinder.core.stats.memory_reads += 1;
    unwinder.core.stats.memory_bytes_read += RemoteInterpreterFrame::buffer_size() as u64;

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
        invalid_frame_structure(FrameStructureError::FrameOutsideChunks {
            address: address.as_usize(),
            chunk_count: chunks.len(),
        })
    })?;

    let frame = RemoteInterpreterFrame::from_slice(frame_data, &unwinder.core.debug_offsets)?;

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
    let previous_frame = frame.previous()?;
    let code_object = frame.executable()?;
    let localsplus0 = frame.localsplus0()?;
    let owner = frame.owner()?;

    if let Err(reason) = validate_frame_result(code_object, owner) {
        if matches!(reason, FrameSkipReason::GarbageOwner(_)) {
            unwinder.core.stats.error_stats.record_with_log(
                SampleErrorKind::FrameUnknownOwner,
                || {
                    format!(
                        "interpreter frame with code_object=0x{:x} has invalid owner value {owner}",
                        code_object.as_usize(),
                    )
                },
            );
            return Err(invalid_frame_structure(
                FrameStructureError::InvalidFrameOwner { owner },
            ));
        }

        return Ok(ParsedFrame {
            frame_result: Err(reason),
            next_frame_addr: previous_frame,
            localsplus0,
        });
    }

    let instruction_pointer = frame.instr_ptr()?;

    debug_log!(
        "Interpreter frame decode",
        "process_interpreter_frame: code_object=0x{:x}, instruction_pointer=0x{:x}, previous_frame=0x{:x}",
        code_object.as_usize(),
        instruction_pointer.as_usize(),
        previous_frame.as_usize()
    );

    // Free-threaded builds have per-thread code caches (TLBC = Thread-Local Bytecode Cache)
    let tlbc_index = unwinder.core.runtime.get_tlbc_index(frame)?;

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

/// Frame data whose walk completed before it was offered to the frame cache.
pub struct CompleteChain {
    frames: Vec<FrameInfo>,
    addrs: Vec<FrameAddr>,
}

impl CompleteChain {
    pub(crate) fn into_parts(self) -> (Vec<FrameInfo>, Vec<FrameAddr>) {
        (self.frames, self.addrs)
    }

    #[cfg(test)]
    pub(crate) fn for_test(frames: Vec<FrameInfo>, addrs: Vec<FrameAddr>) -> Self {
        Self { frames, addrs }
    }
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

    /// Bind collected frames to a termination that permits caching.
    #[must_use]
    pub fn seal(self, frames: Vec<FrameInfo>, addrs: Vec<FrameAddr>) -> Option<CompleteChain> {
        if self.is_incomplete() {
            None
        } else {
            Some(CompleteChain { frames, addrs })
        }
    }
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
        frame_info: &mut Vec<FrameInfo>,
        frame_addrs: &mut Vec<FrameAddr>,
    ) {
        if !self.enabled {
            return;
        }

        if is_find_and_load_unlocked(frame) {
            // New importlib region begins — flush any prior region first.
            self.flush(max_addrs, frame_info, frame_addrs);
            if !localsplus0.is_null() {
                if let Ok(name) = read_py_str_raw(
                    &unwinder.core.handle,
                    &unwinder.core.debug_offsets,
                    localsplus0,
                    MAX_IMPORT_NAME_LEN,
                ) {
                    self.pending_name = Some(name);
                }
            }
        } else if !is_in_frozen_importlib_bootstrap(frame) {
            // Walked past the importlib region into normal code; emit the
            // synthetic so it sits on the base side of the importlib stack.
            self.flush(max_addrs, frame_info, frame_addrs);
        }
    }

    /// Push the pending `<import ...>` synthetic into the output, if any.
    fn flush(
        &mut self,
        max_addrs: usize,
        frame_info: &mut Vec<FrameInfo>,
        frame_addrs: &mut Vec<FrameAddr>,
    ) {
        if !self.enabled {
            return;
        }
        if let Some(name) = self.pending_name.take() {
            frame_info.push(FrameInfo::synthetic(&format!("<import {name}>")));
            if frame_addrs.len() < max_addrs {
                frame_addrs.push(FrameAddr::NULL);
            }
        }
    }

    fn reset(&mut self) {
        self.pending_name = None;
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

// Typical stacks are under 100 frames. This catches circular chains or corrupt
// memory before the walker consumes excessive resources.
const MAX_WALK_FRAMES: usize = 1024 + 512;

impl<'a, P: ProcessMemory, C: ThreadCapture, S: ControllerState, N: NativeState>
    FrameWalker<'a, P, C, S, N>
{
    fn reset_walk_state(&mut self) {
        self.frame_addr = self.ctx.initial_frame;
        self.prev_frame_addr = FrameAddr::NULL;
        self.next_frame_addr = FrameAddr::NULL;
        self.last_frame_addr = FrameAddr::NULL;
        self.frame_count = 0;
        self.prev_was_native = false;
        self.imports.reset();
    }

    /// Parse, validate, and record one frame, updating the next transition address.
    fn step(&mut self, frame_addr: FrameAddr) -> Result<FrameStep> {
        self.last_frame_addr = frame_addr;
        self.frame_count += 1;
        if self.frame_count > MAX_WALK_FRAMES {
            self.unwinder.core.stats.error_stats.record_with_log(
                SampleErrorKind::FrameChainTooMany,
                || {
                    format!(
                        "frame chain exceeded MAX_FRAMES={MAX_WALK_FRAMES} starting from 0x{:x}, last frame 0x{:x}",
                        self.ctx.initial_frame.as_usize(),
                        frame_addr.as_usize(),
                    )
                },
            );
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
                if let Some(error_kind) = (*skip_reason).initial_error_kind() {
                    self.unwinder
                        .core
                        .stats
                        .error_stats
                        .record_with_log(error_kind, || {
                            format!(
                                "initial frame at 0x{:x} unparseable ({skip_reason:?})",
                                frame_addr.as_usize(),
                            )
                        });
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
        // base side of the importlib stack — i.e. the parent in flamegraphs.
        self.imports.observe(
            self.unwinder,
            &frame,
            localsplus0,
            self.ctx.max_addrs,
            &mut self.frame_info,
            &mut self.frame_addrs,
        );
        self.record_frame(frame, frame_addr)?;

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
            self.unwinder.core.stats.error_stats.record_with_log(
                SampleErrorKind::FrameChainBroken,
                || {
                    format!(
                        "frame chain broken: expected frame at 0x{:x}, got 0x{:x}",
                        self.prev_frame_addr.as_usize(),
                        frame_addr.as_usize(),
                    )
                },
            );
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

    fn walk_chain(&mut self) -> Result<FrameChainTermination> {
        self.reset_walk_state();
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
                    self.prev_was_native = true;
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
            self.unwinder.core.stats.error_stats.record_with_log(
                SampleErrorKind::FrameChainIncomplete,
                || {
                    format!(
                        "frame walk did not reach base: expected 0x{:x}, got 0x{:x}",
                        self.ctx.base_frame.as_usize(),
                        self.last_frame_addr.as_usize(),
                    )
                },
            );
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

fn read_frame_cache_anchor<P: ProcessMemory>(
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
        return process
            .read_value::<[usize; 2]>(frame_address)
            .map(|[frame, sequence]| {
                (
                    FrameCacheAnchor {
                        frame: FrameAddr::new(frame),
                        sequence,
                    },
                    1,
                )
            });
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

impl<'a, P: ProcessMemory, C: ThreadCapture, S: ControllerState, N: NativeState>
    FrameWalker<'a, P, C, S, N>
{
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
                self.unwinder.core.stats.memory_reads += reads;
                self.unwinder.core.stats.memory_bytes_read += (2 * word_size) as u64;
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
        let cached_rc = self.unwinder.frame_cache().and_then(|cache| {
            cache.full_candidate(self.ctx.thread_id, self.owner_tstate, frame_addr, anchor)
        });
        let Some(cached_rc) = cached_rc else {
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

        if let Some(cache) = self.unwinder.frame_cache_mut() {
            cache.record_full_hit(cached_rc.len());
        }

        self.unwinder.core.stats.frames_read_from_memory += 1;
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

        Ok(Some(result))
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
                    cache.extend_above(
                        original_ctx.thread_id,
                        self.owner_tstate,
                        anchor,
                        &mut self.frame_info,
                        &mut self.frame_addrs,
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

        let frames_before_walk = self.frame_info.len();
        self.ctx = FrameWalkContext {
            initial_frame: walk_resume_addr,
            frame_cache_anchor: None,
            max_addrs: FRAME_CACHE_MAX_FRAMES,
            ..original_ctx
        };
        let top_frame_snapshot = self.top_frame_snapshot.take();
        let chain_result = self.walk_chain();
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

        self.unwinder.core.stats.frames_read_from_memory +=
            (self.frame_info.len() - frames_before_walk) as u64;
        Ok(true)
    }

    fn record_cache_miss(&mut self) {
        if let Some(cache) = self.unwinder.frame_cache_mut() {
            cache.record_miss();
        }
    }

    fn collect_with_cache(mut self) -> Result<FrameList> {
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

        let chain_result = self.walk_chain()?;
        // A specified base frame that was not reached indicates missing or
        // inconsistent memory, so do not cache or return the partial sample.
        if chain_result.is_incomplete() {
            self.record_cache_miss();
            debug_log!(
                "Incomplete walk rejected",
                "FrameWalker::collect_with_cache: incomplete walk - sample rejected"
            );
            return Ok(FrameList::new());
        }

        let walk_resume_addr = if let FrameChainTermination::StoppedAtCachedFrame {
            walk_resume_addr,
        } = chain_result
        {
            Some(walk_resume_addr)
        } else {
            None
        };
        self.unwinder.core.stats.frames_read_from_memory += self.frame_info.len() as u64;

        if let Some(walk_resume_addr) = walk_resume_addr {
            if !self.extend_from_cache_or_walk(walk_resume_addr)? {
                return Ok(FrameList::new());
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{StackChunkInfo, StackChunkList};
    use chronon_process::{MockProcess, RemoteAddress, StructOffset};
    use chronon_python_engine::offsets::STACK_CHUNK_DATA_OFFSET;

    fn addr(val: usize) -> FrameAddr {
        FrameAddr::new(val)
    }

    #[test]
    fn live_frame_cache_anchor_read_observes_sequence_change() {
        let process = MockProcess::new(1);
        let tstate = ThreadStateAddr::new(0x1_000);
        let frame_offset = StructOffset::new(0x20);
        let sequence_offset = StructOffset::new(0x20 + std::mem::size_of::<usize>());
        process.set_value(0x1_020, [0x2_000_usize, 17]);

        let (original, reads) =
            read_frame_cache_anchor(&process, tstate, frame_offset, sequence_offset)
                .expect("read original anchor");
        process.set_value(0x1_020, [0x2_000_usize, 18]);
        let (changed, _) = read_frame_cache_anchor(&process, tstate, frame_offset, sequence_offset)
            .expect("read changed anchor");

        assert_eq!(reads, 1);
        assert_eq!(
            original,
            FrameCacheAnchor {
                frame: FrameAddr::new(0x2_000),
                sequence: 17,
            }
        );
        assert_eq!(
            changed,
            FrameCacheAnchor {
                frame: FrameAddr::new(0x2_000),
                sequence: 18,
            }
        );
    }

    #[test]
    fn live_frame_cache_anchor_read_supports_split_offsets() {
        let process = MockProcess::new(1);
        let tstate = ThreadStateAddr::new(0x1_000);
        let frame_offset = StructOffset::new(0x20);
        let sequence_offset = StructOffset::new(0x80);
        process.set_value(0x1_020, 0x2_000_usize);
        process.set_value(0x1_080, 17_usize);

        let (anchor, reads) =
            read_frame_cache_anchor(&process, tstate, frame_offset, sequence_offset)
                .expect("read split anchor");

        assert_eq!(
            anchor,
            FrameCacheAnchor {
                frame: FrameAddr::new(0x2_000),
                sequence: 17,
            }
        );
        assert_eq!(reads, 2);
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
        tracker.flush(64, &mut info, &mut addrs);
        assert!(info.is_empty());
        assert!(addrs.is_empty());
    }

    #[test]
    fn import_tracker_flush_emits_synthetic_with_module_name() {
        let mut tracker = ImportTracker::new(true);
        tracker.pending_name = Some("foo.bar".into());

        let mut info = Vec::new();
        let mut addrs = Vec::new();
        tracker.flush(64, &mut info, &mut addrs);

        assert_eq!(info.len(), 1);
        assert_eq!(info[0].func_name.as_ref(), "<import foo.bar>");
        assert!(info[0].is_synthetic());
        assert_eq!(addrs, vec![FrameAddr::NULL]);

        // Pending should be cleared after a flush so a second call is a no-op.
        let info_len = info.len();
        tracker.flush(64, &mut info, &mut addrs);
        assert_eq!(info.len(), info_len);
    }

    #[test]
    fn import_tracker_flush_respects_max_addrs() {
        let mut tracker = ImportTracker::new(true);
        tracker.pending_name = Some("os".into());

        let mut info = Vec::new();
        let mut addrs = vec![FrameAddr::new(0x1); 4];
        // addrs is already at the cap — info still grows but addrs must not.
        tracker.flush(4, &mut info, &mut addrs);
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
        assert!(term.seal(Vec::new(), Vec::new()).is_none());
        assert!(FrameChainTermination::FullyWalked
            .seal(Vec::new(), Vec::new())
            .is_some());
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

    #[test]
    fn test_validate_frame_result_reports_the_offending_owner_byte() {
        let code = CodeObjectAddr::new(0x1000);

        for (code_object, owner, expected) in [
            (code, FRAME_OWNED_BY_THREAD, Ok(())),
            (code, FRAME_OWNED_BY_GENERATOR, Ok(())),
            (
                code,
                FRAME_OWNED_BY_INTERPRETER,
                Err(FrameSkipReason::InterpreterOwned),
            ),
            (
                code,
                FRAME_OWNED_BY_FRAME_OBJECT,
                Err(FrameSkipReason::FrameObjectOwned),
            ),
            (code, 0x7f, Err(FrameSkipReason::GarbageOwner(0x7f))),
            (code, 0xff, Err(FrameSkipReason::GarbageOwner(0xff))),
            (
                CodeObjectAddr::NULL,
                FRAME_OWNED_BY_THREAD,
                Err(FrameSkipReason::NullCodeObject),
            ),
            // A null code object outranks a bad owner, so this row fails if the
            // checks are ever reordered.
            (
                CodeObjectAddr::NULL,
                0x7f,
                Err(FrameSkipReason::NullCodeObject),
            ),
        ] {
            assert_eq!(
                validate_frame_result(code_object, owner),
                expected,
                "owner {owner:#x}"
            );
        }
    }
}
