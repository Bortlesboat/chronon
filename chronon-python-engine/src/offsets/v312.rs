//! Python 3.12 (patched fork) specific structures.
//!
//! The patched 3.12 fork has `debug_offsets` at a non-zero offset and uses a
//! 9-byte cookie. It backports some 3.15 features (`holds_gil`, `base_frame`, etc.)
//! but lacks 3.14+ features (TLBC, `code_object_generation`, etc.)

use bytemuck::{Pod, Zeroable};

use super::canonical::{
    CodeObjectOffsets, GCOffsets, InterpreterFrameOffsets, InterpreterStateOffsets, PyDebugOffsets,
    ThreadStateOffsets,
};
use super::common::{
    BytesObjectOffsets, DebuggerSupportOffsets, DictObjectOffsets, ErrStackItemOffsets,
    FloatObjectOffsets, GenObjectOffsets, ListObjectOffsets, LlistNodeOffsets, LongObjectOffsets,
    PyObjectOffsets, RuntimeStateOffsets, SetObjectOffsets, TupleObjectOffsets, TypeObjectOffsets,
    UnicodeObjectOffsets, PY_DEBUG_COOKIE,
};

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

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct InterpreterStateOffsets312 {
    pub size: u64,
    pub id: u64,
    pub next: u64,
    pub threads_head: u64,
    pub gc: u64,
    pub sysdict: u64,
    pub builtins: u64,
    pub ceval_gil: u64,
    pub gil_runtime_state: u64,
    pub gil_runtime_state_locked: u64,
    pub gil_runtime_state_holder: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct ThreadStateOffsets312 {
    pub size: u64,
    pub prev: u64,
    pub next: u64,
    pub interp: u64,
    pub current_frame: u64,
    pub base_frame: u64,
    pub last_profiled_frame: u64,
    pub thread_id: u64,
    pub native_thread_id: u64,
    pub datastack_chunk: u64,
    pub status: u64,
    pub current_exception: u64,
    pub exc_state: u64,
    pub holds_gil: u64,
    pub gil_requested: u64,
    pub gc_frame: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct GCOffsets312 {
    pub size: u64,
    pub collecting: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct InterpreterFrameOffsets312 {
    pub size: u64,
    pub previous: u64,
    pub executable: u64,
    pub instr_ptr: u64,
    pub localsplus: u64,
    pub owner: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct CodeObjectOffsets312 {
    pub size: u64,
    pub filename: u64,
    pub name: u64,
    pub qualname: u64,
    pub linetable: u64,
    pub firstlineno: u64,
    pub argcount: u64,
    pub localsplusnames: u64,
    pub localspluskinds: u64,
    pub co_code_adaptive: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct PyDebugOffsets312 {
    pub cookie: [u8; 9], // 9 bytes in 3.12 fork
    pub pad: [u8; 7],    // Padding to align version to 8 bytes
    pub version: u64,
    pub free_threaded: u64,
    pub runtime_state: RuntimeStateOffsets,
    pub interpreter_state: InterpreterStateOffsets312,
    pub thread_state: ThreadStateOffsets312,
    pub err_stackitem: ErrStackItemOffsets,
    pub interpreter_frame: InterpreterFrameOffsets312,
    pub code_object: CodeObjectOffsets312,
    pub pyobject: PyObjectOffsets,
    pub type_object: TypeObjectOffsets,
    pub tuple_object: TupleObjectOffsets,
    pub list_object: ListObjectOffsets,
    pub dict_object: DictObjectOffsets,
    pub float_object: FloatObjectOffsets,
    pub long_object: LongObjectOffsets,
    pub bytes_object: BytesObjectOffsets,
    pub unicode_object: UnicodeObjectOffsets,
    pub gc: GCOffsets312,
    pub gen_object: GenObjectOffsets,
}

/// Convert Python 3.12 fork debug offsets to canonical format
#[must_use]
pub fn convert_to_canonical(src: &PyDebugOffsets312) -> PyDebugOffsets {
    let mut cookie = [0u8; 8];
    cookie.copy_from_slice(&src.cookie[..8]);

    PyDebugOffsets {
        cookie,
        version: src.version,
        free_threaded: src.free_threaded,
        runtime_state: src.runtime_state,
        interpreter_state: InterpreterStateOffsets {
            size: src.interpreter_state.size,
            id: src.interpreter_state.id,
            next: src.interpreter_state.next,
            threads_head: src.interpreter_state.threads_head,
            threads_main: 0,
            gc: src.interpreter_state.gc,
            imports_modules: 0,
            sysdict: src.interpreter_state.sysdict,
            builtins: src.interpreter_state.builtins,
            ceval_gil: src.interpreter_state.ceval_gil,
            gil_runtime_state: src.interpreter_state.gil_runtime_state,
            gil_runtime_state_enabled: 0,
            gil_runtime_state_locked: src.interpreter_state.gil_runtime_state_locked,
            gil_runtime_state_holder: src.interpreter_state.gil_runtime_state_holder,
            code_object_generation: 0,
            tlbc_generation: 0,
        },
        thread_state: ThreadStateOffsets {
            size: src.thread_state.size,
            prev: src.thread_state.prev,
            next: src.thread_state.next,
            interp: src.thread_state.interp,
            current_frame: src.thread_state.current_frame,
            base_frame: src.thread_state.base_frame,
            last_profiled_frame: src.thread_state.last_profiled_frame,
            thread_id: src.thread_state.thread_id,
            native_thread_id: src.thread_state.native_thread_id,
            datastack_chunk: src.thread_state.datastack_chunk,
            status: src.thread_state.status,
            holds_gil: src.thread_state.holds_gil,
            gil_requested: src.thread_state.gil_requested,
            gc_frame: src.thread_state.gc_frame,
            current_exception: src.thread_state.current_exception,
            exc_state: src.thread_state.exc_state,
        },
        err_stackitem: src.err_stackitem,
        interpreter_frame: InterpreterFrameOffsets {
            size: src.interpreter_frame.size,
            previous: src.interpreter_frame.previous,
            executable: src.interpreter_frame.executable,
            instr_ptr: src.interpreter_frame.instr_ptr,
            localsplus: src.interpreter_frame.localsplus,
            owner: src.interpreter_frame.owner,
            stackpointer: 0,
            tlbc_index: 0,
        },
        code_object: CodeObjectOffsets {
            size: src.code_object.size,
            filename: src.code_object.filename,
            name: src.code_object.name,
            qualname: src.code_object.qualname,
            linetable: src.code_object.linetable,
            firstlineno: src.code_object.firstlineno,
            argcount: src.code_object.argcount,
            localsplusnames: src.code_object.localsplusnames,
            localspluskinds: src.code_object.localspluskinds,
            co_code_adaptive: src.code_object.co_code_adaptive,
            co_tlbc: 0,
        },
        pyobject: src.pyobject,
        type_object: src.type_object.into(),
        heap_type_object: Default::default(),
        tuple_object: src.tuple_object,
        list_object: src.list_object,
        set_object: SetObjectOffsets::default(),
        dict_object: src.dict_object,
        float_object: src.float_object,
        long_object: src.long_object,
        bytes_object: src.bytes_object,
        unicode_object: src.unicode_object,
        gc: GCOffsets {
            size: src.gc.size,
            collecting: src.gc.collecting,
            frame: 0,
            generation_stats_size: 0,
            generation_stats: 0,
        },
        gen_object: src.gen_object,
        llist_node: LlistNodeOffsets::default(),
        debugger_support: DebuggerSupportOffsets::default(),
    }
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

    Some(convert_to_canonical(offsets312))
}
