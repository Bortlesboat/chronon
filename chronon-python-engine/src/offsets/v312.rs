//! Python 3.12 (patched fork) specific structures.
//!
//! The patched 3.12 fork has `debug_offsets` at a non-zero offset and uses a
//! 9-byte cookie. It backports some 3.15 features (`holds_gil`, `base_frame`, etc.)
//! and exports later additions through an extensible tail block. It still lacks
//! free-threaded-only features such as TLBC.

use bytemuck::{Pod, Zeroable};
use chronon_process::{ErrorContext, ProcessMemory, Result as ProcessResult};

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
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct PyRuntimePrefix312 {
    pub inner_initialized: i32,
    pub preinitializing: i32,
    pub preinitialized: i32,
    pub core_initialized: i32,
    pub initialized: i32,
    pub pad: [u8; 4],
    pub finalizing: usize,
    pub interpreters_mutex: usize,
    pub interpreters_head: usize,
    pub interpreters_main: usize,
    pub interpreters_next_id: i64,
    pub main_thread: u64,
}

/// Offset to `debug_offsets` in the patched 3.12 fork
pub const PY312_DEBUG_OFFSETS_OFFSET: usize = std::mem::size_of::<PyRuntimePrefix312>();

wire_offsets! {
    /// Patched Python 3.12 interpreter-state offset group in wire order.
    pub struct InterpreterStateOffsets312 -> InterpreterStateOffsets {
        present {
            size, id, next, threads_head, gc, sysdict, builtins, ceval_gil, gil_runtime_state,
            gil_runtime_state_locked, gil_runtime_state_holder,
        }
        missing {
            threads_main, imports_modules, gil_runtime_state_enabled, code_object_generation,
            tlbc_generation,
        }
    }
}

wire_offsets! {
    /// Patched Python 3.12 thread-state offset group in wire order.
    pub struct ThreadStateOffsets312 -> ThreadStateOffsets {
        present {
            size, prev, next, interp, current_frame, base_frame, last_profiled_frame, thread_id,
            native_thread_id, datastack_chunk, status, current_exception, exc_state, holds_gil,
            gil_requested, gc_frame,
        }
        missing { last_profiled_frame_seq }
    }
}

wire_offsets! {
    /// Patched Python 3.12 garbage-collector offset group in wire order.
    pub struct GCOffsets312 -> GCOffsets {
        present { size, collecting }
        missing { frame, generation_stats_size, generation_stats }
    }
}

wire_offsets! {
    /// Patched Python 3.12 interpreter-frame offset group in wire order.
    pub struct InterpreterFrameOffsets312 -> InterpreterFrameOffsets {
        present { size, previous, executable, instr_ptr, localsplus, owner }
        missing { stackpointer, tlbc_index }
    }
}

wire_offsets! {
    /// Patched Python 3.12 code-object offset group in wire order.
    pub struct CodeObjectOffsets312 -> CodeObjectOffsets {
        present {
            size, filename, name, qualname, linetable, firstlineno, argcount, localsplusnames,
            localspluskinds, co_code_adaptive,
        }
        missing { co_tlbc }
    }
}

/// PEP 768 fields appended to the patched 3.12 debug-offset table.
///
/// The 3.12 backport includes `remote_debugger_pending`, which is not present
/// in the upstream 3.15 group, so its wire layout must remain version-specific.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct DebuggerSupportOffsets312 {
    pub eval_breaker: u64,
    pub remote_debugger_support: u64,
    pub remote_debugging_enabled: u64,
    pub remote_debugger_pending: u64,
    pub debugger_pending_call: u64,
    pub debugger_script_path: u64,
    pub debugger_script_path_size: u64,
}

/// GC statistics fields appended after debugger support in the patched fork.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct GCStatsOffsets312 {
    pub generation_stats_size: u64,
    pub generation_stats: u64,
    pub total_gc_time_ns: u64,
}

/// Extensible tail of the patched 3.12 debug-offset table.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct ExtraOffsets312 {
    pub last_profiled_frame_seq: u64,
    pub code_object_generation: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct PyDebugOffsets312 {
    pub cookie: [u8; 9], // 9 bytes in 3.12 fork
    pub pad: [u8; 7],    // Padding to align version to 8 bytes
    pub version: u64,
    pub free_threaded: u64,
    pub runtime_state: WireRuntimeStateOffsets,
    pub interpreter_state: InterpreterStateOffsets312,
    pub thread_state: ThreadStateOffsets312,
    pub err_stackitem: WireErrStackItemOffsets,
    pub interpreter_frame: InterpreterFrameOffsets312,
    pub code_object: CodeObjectOffsets312,
    pub pyobject: WirePyObjectOffsets,
    pub type_object: WireTypeObjectOffsets,
    pub tuple_object: WireTupleObjectOffsets,
    pub list_object: WireListObjectOffsets,
    pub dict_object: WireDictObjectOffsets,
    pub float_object: WireFloatObjectOffsets,
    pub long_object: WireLongObjectOffsets,
    pub bytes_object: WireBytesObjectOffsets,
    pub unicode_object: WireUnicodeObjectOffsets,
    pub gc: GCOffsets312,
    pub gen_object: WireGenObjectOffsets,
    pub debugger_support: DebuggerSupportOffsets312,
    pub gc_stats: GCStatsOffsets312,
    pub extra: ExtraOffsets312,
}

/// Convert Python 3.12 fork debug offsets to canonical format
#[must_use]
pub fn convert_to_canonical(src: &PyDebugOffsets312) -> Option<PyDebugOffsets> {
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
        llist_node: None,
        debugger_support: None,
    })
}

/// Whether the patched 3.12 generation counter lives outside the bounded
/// interpreter-state prefix read.
#[must_use]
pub fn has_extended_code_object_generation(offsets: &PyDebugOffsets) -> bool {
    offsets.minor_version() == 12 && offsets.interpreter_state.code_object_generation.is_some()
}

/// Read the patched 3.12 code-object generation counter directly.
pub fn read_code_object_generation<P: ProcessMemory>(
    process: &P,
    interp_addr: InterpreterStateAddr,
    offsets: &PyDebugOffsets,
) -> ProcessResult<u64> {
    let generation_offset = offsets
        .interpreter_state
        .code_object_generation
        .ok_or_else(|| {
            chronon_process::Error::InvalidData(
                "Python 3.12 code-object generation offset is unavailable".to_string(),
            )
        })?;
    let address = crate::types::checked_remote_offset(interp_addr.as_remote(), generation_offset)?;
    process.read_u64(address).with_context(|| {
        format!(
            "failed to read the Python 3.12 code-object generation counter from interpreter at 0x{:x}",
            interp_addr.as_usize()
        )
    })
}

/// Parse debug offsets for patched Python 3.12 fork (9-byte cookie at the runtime offset).
#[must_use]
pub fn parse(data: &[u8]) -> Option<PyDebugOffsets> {
    let expected_size = std::mem::size_of::<PyDebugOffsets312>();
    if data.len() < expected_size {
        return None;
    }

    let offsets312: &PyDebugOffsets312 = bytemuck::from_bytes(&data[..expected_size]);

    // Validate 9-byte cookie (first 8 bytes should be "xdebugpy")
    if &offsets312.cookie[..8] != PY_DEBUG_COOKIE {
        return None;
    }

    convert_to_canonical(offsets312)
}
