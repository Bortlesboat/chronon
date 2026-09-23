//! Python 3.12 (patched fork) specific structures.
//!
//! The patched 3.12 fork has `debug_offsets` at a non-zero offset. Its 8-byte
//! cookie is stored in a 9-byte field. It backports some 3.15 features
//! (`holds_gil`, `base_frame`, etc.) and exports later additions through an
//! extensible tail block. It still lacks free-threaded-only features such as TLBC.

use bytemuck::{Pod, Zeroable};

use super::canonical::{InterpreterStateOffsets, PyDebugOffsets, ThreadStateOffsets};
use super::common::{
    WireBytesObjectOffsets, WireDictObjectOffsets, WireErrStackItemOffsets, WireFloatObjectOffsets,
    WireGenObjectOffsets, WireListObjectOffsets, WireLongObjectOffsets, WirePyObjectOffsets,
    WireRuntimeStateOffsets, WireTupleObjectOffsets, WireTypeObjectOffsets,
    WireUnicodeObjectOffsets, PY_DEBUG_COOKIE,
};
use super::v313::{CodeObjectOffsets313, GCOffsets313, InterpreterFrameOffsets313};
use super::WireTable;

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
        size: store, id: store, next: store, threads_head: store, gc: store,
        sysdict: validate, builtins: validate, ceval_gil: validate,
        gil_runtime_state: validate, gil_runtime_state_locked: store,
        gil_runtime_state_holder: store,
    }
    missing { threads_main, code_object_generation, tlbc_generation }
}

wire_offsets! {
    /// Patched Python 3.12 thread-state offset group in wire order.
    pub(super) struct ThreadStateOffsets312 -> ThreadStateOffsets {
        size: store, prev: validate, next: store, interp: store, current_frame: store,
        base_frame: store, last_profiled_frame: store, thread_id: store,
        native_thread_id: store, datastack_chunk: store, status: store,
        current_exception: store, exc_state: store, holds_gil: store,
        gil_requested: store, gc_frame: store,
    }
    missing { last_profiled_frame_seq }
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
    pub(super) interpreter_frame: InterpreterFrameOffsets313,
    pub(super) code_object: CodeObjectOffsets313,
    pub(super) pyobject: WirePyObjectOffsets,
    pub(super) type_object: WireTypeObjectOffsets,
    pub(super) tuple_object: WireTupleObjectOffsets,
    pub(super) list_object: WireListObjectOffsets,
    pub(super) dict_object: WireDictObjectOffsets,
    pub(super) float_object: WireFloatObjectOffsets,
    pub(super) long_object: WireLongObjectOffsets,
    pub(super) bytes_object: WireBytesObjectOffsets,
    pub(super) unicode_object: WireUnicodeObjectOffsets,
    pub(super) gc: GCOffsets313,
    pub(super) gen_object: WireGenObjectOffsets,
    debugger_support: DebuggerSupportOffsets312,
    gc_stats: GCStatsOffsets312,
    pub(super) extra: ExtraOffsets312,
}

impl WireTable for PyDebugOffsets312 {
    const MINOR: u32 = 12;

    fn to_canonical(&self) -> Option<PyDebugOffsets> {
        // Unlike 3.13+, nothing checked the cookie before this table was read.
        // The 9-byte field starts with the 8-byte `xdebugpy` cookie.
        let cookie: [u8; 8] = self.cookie[..8].try_into().ok()?;
        if cookie != *PY_DEBUG_COOKIE {
            return None;
        }
        let mut offsets = canonical_from_wire!(self, cookie: cookie,
            optional { err_stackitem, gen_object }
            absent { heap_type_object, set_object }
        )?;
        offsets.thread_state.last_profiled_frame_seq =
            chronon_process::StructOffset::try_new(self.extra.last_profiled_frame_seq);
        offsets.interpreter_state.code_object_generation =
            chronon_process::StructOffset::try_new(self.extra.code_object_generation);
        Some(offsets)
    }
}
