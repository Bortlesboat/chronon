//! Python 3.12 (patched fork) specific structures.
//!
//! The patched 3.12 fork has `debug_offsets` at a non-zero offset. Its 8-byte
//! cookie is stored in a 9-byte field. It backports some 3.15 features
//! (`holds_gil`, `base_frame`, etc.) and exports later additions through an
//! extensible tail block. It still lacks free-threaded-only features such as TLBC.

use crate::{ErrorContext, Result as PythonResult};
use bytemuck::{Pod, Zeroable};
use chronon_process::ProcessMemory;

use super::canonical::{
    CodeObjectOffsets, GCOffsets, InterpreterFrameOffsets, InterpreterStateOffsets, PyDebugOffsets,
    ThreadStateOffsets,
};
use super::common::{
    WireBytesObjectOffsets, WireDictObjectOffsets, WireErrStackItemOffsets, WireFloatObjectOffsets,
    WireGenObjectOffsets, WireListObjectOffsets, WireLongObjectOffsets, WirePyObjectOffsets,
    WireRuntimeStateOffsets, WireTupleObjectOffsets, WireTypeObjectOffsets,
    WireUnicodeObjectOffsets, PY_DEBUG_COOKIE,
};
use crate::InterpreterStateAddr;

/// Fields before `debug_offsets` in the patched 3.12 fork's _`PyRuntimeState`.
/// Used to calculate the offset to _`Py_DebugOffsets`. I know, i know...
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub struct PyRuntimePrefix312 {
    pub inner_initialized: i32,
    preinitializing: i32,
    preinitialized: i32,
    pub core_initialized: i32,
    pub initialized: i32,
    pad: [u8; 4],
    pub finalizing: usize,
    interpreters_mutex: usize,
    interpreters_head: usize,
    interpreters_main: usize,
    interpreters_next_id: i64,
    pub main_thread: u64,
}

/// Offset to `debug_offsets` in the patched 3.12 fork
pub const PY312_DEBUG_OFFSETS_OFFSET: usize = std::mem::size_of::<PyRuntimePrefix312>();

wire_offsets! {
    /// Patched Python 3.12 interpreter-state offset group in wire order.
    pub(super) struct InterpreterStateOffsets312 -> InterpreterStateOffsets {
        fields {
            size: store, id: store, next: store, threads_head: store, gc: store,
            sysdict: validate, builtins: validate, ceval_gil: validate,
            gil_runtime_state: validate, gil_runtime_state_locked: store,
            gil_runtime_state_holder: store,
        }
        missing { threads_main, code_object_generation, tlbc_generation }
    }
}

wire_offsets! {
    /// Patched Python 3.12 thread-state offset group in wire order.
    pub(super) struct ThreadStateOffsets312 -> ThreadStateOffsets {
        fields {
            size: store, prev: validate, next: store, interp: store, current_frame: store,
            base_frame: store, last_profiled_frame: store, thread_id: store,
            native_thread_id: store, datastack_chunk: store, status: store,
            current_exception: store, exc_state: store, holds_gil: store,
            gil_requested: store, gc_frame: store,
        }
        missing { last_profiled_frame_seq }
    }
}

wire_offsets! {
    /// Patched Python 3.12 garbage-collector offset group in wire order.
    pub(super) struct GCOffsets312 -> GCOffsets {
        fields { size: store, collecting: store }
        missing { frame }
    }
}

wire_offsets! {
    /// Patched Python 3.12 interpreter-frame offset group in wire order.
    pub(super) struct InterpreterFrameOffsets312 -> InterpreterFrameOffsets {
        present { size, previous, executable, instr_ptr, localsplus, owner }
        missing { stackpointer, tlbc_index }
    }
}

wire_offsets! {
    /// Patched Python 3.12 code-object offset group in wire order.
    pub(super) struct CodeObjectOffsets312 -> CodeObjectOffsets {
        fields {
            size: store, filename: store, name: validate, qualname: store, linetable: store,
            firstlineno: store, argcount: store, localsplusnames: store,
            localspluskinds: store, co_code_adaptive: store,
        }
        missing { co_tlbc }
    }
}

/// PEP 768 fields appended to the patched 3.12 debug-offset table.
///
/// The 3.12 backport includes `remote_debugger_pending`, which is not present
/// in the upstream 3.15 group, so its wire layout must remain version-specific.
#[repr(C)]
#[derive(Clone, Copy, Default, Pod, Zeroable)]
struct DebuggerSupportOffsets312 {
    eval_breaker: u64,
    remote_debugger_support: u64,
    remote_debugging_enabled: u64,
    remote_debugger_pending: u64,
    debugger_pending_call: u64,
    debugger_script_path: u64,
    debugger_script_path_size: u64,
}

/// GC statistics fields appended after debugger support in the patched fork.
#[repr(C)]
#[derive(Clone, Copy, Default, Pod, Zeroable)]
struct GCStatsOffsets312 {
    generation_stats_size: u64,
    generation_stats: u64,
    total_gc_time_ns: u64,
}

/// Extensible tail of the patched 3.12 debug-offset table.
#[repr(C)]
#[derive(Clone, Copy, Default, Pod, Zeroable)]
pub(super) struct ExtraOffsets312 {
    pub(super) last_profiled_frame_seq: u64,
    pub(super) code_object_generation: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Pod, Zeroable)]
pub(crate) struct PyDebugOffsets312 {
    pub(crate) cookie: [u8; 9], // 9 bytes in 3.12 fork
    pad: [u8; 7],               // Padding to align version to 8 bytes
    pub(crate) version: u64,
    pub(super) free_threaded: u64,
    pub(super) runtime_state: WireRuntimeStateOffsets,
    pub(super) interpreter_state: InterpreterStateOffsets312,
    pub(super) thread_state: ThreadStateOffsets312,
    pub(super) err_stackitem: WireErrStackItemOffsets,
    pub(super) interpreter_frame: InterpreterFrameOffsets312,
    pub(super) code_object: CodeObjectOffsets312,
    pub(super) pyobject: WirePyObjectOffsets,
    pub(super) type_object: WireTypeObjectOffsets,
    pub(super) tuple_object: WireTupleObjectOffsets,
    pub(super) list_object: WireListObjectOffsets,
    pub(super) dict_object: WireDictObjectOffsets,
    pub(super) float_object: WireFloatObjectOffsets,
    pub(super) long_object: WireLongObjectOffsets,
    pub(super) bytes_object: WireBytesObjectOffsets,
    pub(super) unicode_object: WireUnicodeObjectOffsets,
    pub(super) gc: GCOffsets312,
    pub(super) gen_object: WireGenObjectOffsets,
    debugger_support: DebuggerSupportOffsets312,
    gc_stats: GCStatsOffsets312,
    pub(super) extra: ExtraOffsets312,
}

/// Convert Python 3.12 fork debug offsets to canonical format
#[must_use]
pub(super) fn convert_to_canonical(src: &PyDebugOffsets312) -> Option<PyDebugOffsets> {
    let mut cookie = [0u8; 8];
    cookie.copy_from_slice(&src.cookie[..8]);

    let mut thread_state: ThreadStateOffsets = src.thread_state.try_into().ok()?;
    thread_state.last_profiled_frame_seq =
        chronon_process::StructOffset::try_new(src.extra.last_profiled_frame_seq);
    let mut interpreter_state: InterpreterStateOffsets = src.interpreter_state.try_into().ok()?;
    interpreter_state.code_object_generation =
        chronon_process::StructOffset::try_new(src.extra.code_object_generation);

    Some(PyDebugOffsets {
        cookie,
        version: src.version,
        free_threaded: src.free_threaded,
        runtime_state: src.runtime_state.try_into().ok()?,
        interpreter_state,
        thread_state,
        err_stackitem: Some(src.err_stackitem.try_into().ok()?),
        interpreter_frame: src.interpreter_frame.try_into().ok()?,
        code_object: src.code_object.try_into().ok()?,
        pyobject: src.pyobject.try_into().ok()?,
        type_object: super::canonical::TypeObjectOffsets::try_from(src.type_object)
            .ok()?
            .into(),
        heap_type_object: None,
        tuple_object: src.tuple_object.try_into().ok()?,
        list_object: src.list_object.try_into().ok()?,
        set_object: None,
        dict_object: src.dict_object.try_into().ok()?,
        float_object: src.float_object.try_into().ok()?,
        long_object: src.long_object.try_into().ok()?,
        bytes_object: src.bytes_object.try_into().ok()?,
        unicode_object: src.unicode_object.try_into().ok()?,
        gc: src.gc.try_into().ok()?,
        gen_object: Some(src.gen_object.try_into().ok()?),
    })
}

/// Whether the patched 3.12 generation counter lives outside the bounded
/// interpreter-state prefix read.
#[must_use]
pub fn has_extended_code_object_generation(offsets: &PyDebugOffsets) -> bool {
    offsets.minor_version() == 12 && offsets.interpreter_state.code_object_generation.is_some()
}

/// Address of the patched 3.12 code-object generation counter.
pub fn code_object_generation_address(
    interp_addr: InterpreterStateAddr,
    offsets: &PyDebugOffsets,
) -> PythonResult<chronon_process::RemoteAddress> {
    let generation_offset = offsets
        .interpreter_state
        .code_object_generation
        .ok_or_else(|| {
            crate::Error::InvalidData(
                "Python 3.12 code-object generation offset is unavailable".to_string(),
            )
        })?;
    crate::types::checked_remote_offset(interp_addr.as_remote(), generation_offset)
}

/// Read the patched 3.12 code-object generation counter directly.
pub fn read_code_object_generation<P: ProcessMemory>(
    process: &P,
    interp_addr: InterpreterStateAddr,
    offsets: &PyDebugOffsets,
) -> PythonResult<u64> {
    let address = code_object_generation_address(interp_addr, offsets)?;
    process.read_u64(address).with_context(|| {
        format!(
            "failed to read the Python 3.12 code-object generation counter from interpreter at 0x{:x}",
            interp_addr.as_usize()
        )
    })
}

/// Parse debug offsets for the patched Python 3.12 fork.
///
/// The parser checks the 8-byte cookie at the start of its 9-byte wire field.
#[must_use]
pub(super) fn parse(data: &[u8]) -> Option<PyDebugOffsets> {
    let expected_size = std::mem::size_of::<PyDebugOffsets312>();
    if data.len() < expected_size {
        return None;
    }

    let offsets312: &PyDebugOffsets312 = bytemuck::from_bytes(&data[..expected_size]);

    // The 9-byte field starts with the 8-byte `xdebugpy` cookie.
    if &offsets312.cookie[..8] != PY_DEBUG_COOKIE {
        return None;
    }

    convert_to_canonical(offsets312)
}
