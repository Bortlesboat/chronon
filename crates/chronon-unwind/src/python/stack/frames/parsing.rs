//! Parsing and validation of individual Python interpreter frames.

use super::chunks::find_frame_in_chunks;
use super::{invalid_frame_structure, FrameStructureError};
use crate::python::objects::code::parse_code_object;
use crate::python::stack::prefetch::FrameSnapshot;
use crate::stats::SampleErrorKind;
use crate::unwinder::RemoteUnwinderState;
use crate::{ProcessMemory, Result};
use chronon_process::{debug_log, RemoteAddress};
use chronon_python_engine::objects::remote::RemoteInterpreterFrame;
use chronon_python_engine::offsets::{
    FRAME_OWNED_BY_FRAME_OBJECT, FRAME_OWNED_BY_GENERATOR, FRAME_OWNED_BY_INTERPRETER,
    FRAME_OWNED_BY_THREAD,
};
use chronon_python_engine::{CodeObjectAddr, FrameAddr, FrameInfo, StackChunkList};

/// Reason a frame could not produce user-code frame information.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum FrameSkipReason {
    /// Code object address was null
    NullCodeObject,
    /// Frame is owned by the interpreter (internal, not user code)
    InterpreterOwned,
    /// Frame is owned by a frame object (e.g. `sys._getframe()` reference keeping it alive)
    FrameObjectOwned,
    /// Frame owner field contains an invalid value (likely memory corruption)
    GarbageOwner(u8),
}

/// Result of parsing a single frame from memory.
/// Provides named fields instead of an error-prone 3-tuple.
#[derive(Debug, PartialEq)]
pub(super) struct ParsedFrame {
    /// The parsed frame info, or the reason it was skipped
    pub(super) frame_result: std::result::Result<FrameInfo, FrameSkipReason>,
    /// Address of the next (caller) frame in the chain
    pub(super) next_frame_addr: FrameAddr,
    /// `localsplus[0]` (first local slot, e.g. argument 0) read from the frame
    /// buffer. Used by import tracking to grab the `name` arg of
    /// `_find_and_load_unlocked` without an extra remote read.
    pub(super) localsplus0: RemoteAddress,
}

/// Validate whether a frame object is valid for unwinding. The outer error
/// means the owner field could not be read; the inner one means it was read and
/// the frame is not user code.
pub(crate) fn validate_frame(
    frame: &RemoteInterpreterFrame,
    code_object_addr: CodeObjectAddr,
) -> crate::Result<std::result::Result<(), FrameSkipReason>> {
    Ok(validate_frame_result(code_object_addr, frame.owner()?))
}

pub(super) fn validate_frame_result(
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
fn parse_frame_object<P: ProcessMemory>(
    state: &mut RemoteUnwinderState<P>,
    address: FrameAddr,
) -> Result<ParsedFrame> {
    debug_log!(
        "Frame object parse",
        "parse_frame_object: parsing address=0x{:x}",
        address.as_usize()
    );

    let frame = RemoteInterpreterFrame::read(&state.handle, address, &state.debug_offsets)
        .inspect_err(|_| state.record_sample_error(SampleErrorKind::FrameReadFailure))?;

    state.record_memory_reads(1, RemoteInterpreterFrame::buffer_size() as u64);

    process_interpreter_frame(state, &frame)
}

pub(super) fn parse_frame_object_or_snapshot<P: ProcessMemory>(
    state: &mut RemoteUnwinderState<P>,
    address: FrameAddr,
    frame_snapshot: Option<&FrameSnapshot>,
) -> Result<ParsedFrame> {
    if let Some(snapshot) = frame_snapshot {
        if snapshot.addr == address {
            return process_interpreter_frame(state, &snapshot.frame);
        }
    }

    parse_frame_object(state, address)
}

/// Parse a frame from cached stack chunks (faster than remote memory read).
///
/// # Errors
/// Returns an error if the frame is not found in chunks or if parsing fails.
pub(super) fn parse_frame_from_chunks<P: ProcessMemory>(
    state: &mut RemoteUnwinderState<P>,
    address: FrameAddr,
    chunks: &StackChunkList,
) -> Result<ParsedFrame> {
    let frame_data = find_frame_in_chunks(chunks, address).ok_or_else(|| {
        invalid_frame_structure(FrameStructureError::FrameOutsideChunks {
            address: address.as_usize(),
            chunk_count: chunks.len(),
        })
    })?;

    let frame = RemoteInterpreterFrame::from_slice(frame_data, &state.debug_offsets)?;

    process_interpreter_frame(state, &frame)
}

/// Process an interpreter frame and extract frame info.
///
/// Common logic shared by `parse_frame_object` and `parse_frame_from_chunks`.
fn process_interpreter_frame<P: ProcessMemory>(
    state: &mut RemoteUnwinderState<P>,
    frame: &RemoteInterpreterFrame,
) -> Result<ParsedFrame> {
    // Read link and import-tracking data before owner validation. Skipped
    // internal records must still advance the walk.
    let previous_frame = frame.previous()?;
    let code_object = frame.executable()?;
    let localsplus0 = frame.localsplus0()?;
    let owner = frame.owner()?;

    if let Err(reason) = validate_frame_result(code_object, owner) {
        if matches!(reason, FrameSkipReason::GarbageOwner(_)) {
            state.record_sample_error(SampleErrorKind::FrameUnknownOwner);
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
    let tlbc_index = state.runtime.get_tlbc_index(frame)?;

    let frame_info = parse_code_object(state, code_object, instruction_pointer, tlbc_index)?;
    Ok(ParsedFrame {
        frame_result: Ok(frame_info),
        next_frame_addr: previous_frame,
        localsplus0,
    })
}
