//! Python 3.13 specific structures (584 bytes total).

use bytemuck::{Pod, Zeroable};

use super::canonical::{
    CodeObjectOffsets, GCOffsets, InterpreterFrameOffsets, InterpreterStateOffsets, PyDebugOffsets,
    ThreadStateOffsets,
};
use super::common::{
    BytesObjectOffsets, DebuggerSupportOffsets, DictObjectOffsets, ErrStackItemOffsets,
    FloatObjectOffsets, GenObjectOffsets, ListObjectOffsets, LlistNodeOffsets, LongObjectOffsets,
    PyObjectOffsets, RuntimeStateOffsets, SetObjectOffsets, TupleObjectOffsets, TypeObjectOffsets,
    UnicodeObjectOffsets,
};

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct InterpreterStateOffsets313 {
    pub size: u64,
    pub id: u64,
    pub next: u64,
    pub threads_head: u64,
    // MISSING: threads_main
    pub gc: u64,
    pub imports_modules: u64,
    pub sysdict: u64,
    pub builtins: u64,
    pub ceval_gil: u64,
    pub gil_runtime_state: u64,
    pub gil_runtime_state_enabled: u64,
    pub gil_runtime_state_locked: u64,
    pub gil_runtime_state_holder: u64,
    // MISSING: code_object_generation, tlbc_generation
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct ThreadStateOffsets313 {
    pub size: u64,
    pub prev: u64,
    pub next: u64,
    pub interp: u64,
    pub current_frame: u64,
    // MISSING: base_frame, last_profiled_frame
    pub thread_id: u64,
    pub native_thread_id: u64,
    pub datastack_chunk: u64,
    pub status: u64,
    // MISSING: holds_gil, gil_requested, current_exception, exc_state
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct InterpreterFrameOffsets313 {
    pub size: u64,
    pub previous: u64,
    pub executable: u64,
    pub instr_ptr: u64,
    pub localsplus: u64,
    pub owner: u64,
    // MISSING: stackpointer, tlbc_index
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct CodeObjectOffsets313 {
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
    // MISSING: co_tlbc
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct GCOffsets313 {
    pub size: u64,
    pub collecting: u64,
    // MISSING: frame
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct PyDebugOffsets313 {
    pub cookie: [u8; 8],
    pub version: u64,
    pub free_threaded: u64,
    pub runtime_state: RuntimeStateOffsets,
    pub interpreter_state: InterpreterStateOffsets313,
    pub thread_state: ThreadStateOffsets313,
    // NO err_stackitem
    pub interpreter_frame: InterpreterFrameOffsets313,
    pub code_object: CodeObjectOffsets313,
    pub pyobject: PyObjectOffsets,
    pub type_object: TypeObjectOffsets,
    pub tuple_object: TupleObjectOffsets,
    pub list_object: ListObjectOffsets,
    // NO set_object
    pub dict_object: DictObjectOffsets,
    pub float_object: FloatObjectOffsets,
    pub long_object: LongObjectOffsets,
    pub bytes_object: BytesObjectOffsets,
    pub unicode_object: UnicodeObjectOffsets,
    pub gc: GCOffsets313,
    // NO gen_object, llist_node, debugger_support
}

/// Convert Python 3.13 debug offsets to canonical format
#[must_use]
pub fn convert_to_canonical(src: &PyDebugOffsets313) -> PyDebugOffsets {
    PyDebugOffsets {
        cookie: src.cookie,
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
            imports_modules: src.interpreter_state.imports_modules,
            sysdict: src.interpreter_state.sysdict,
            builtins: src.interpreter_state.builtins,
            ceval_gil: src.interpreter_state.ceval_gil,
            gil_runtime_state: src.interpreter_state.gil_runtime_state,
            gil_runtime_state_enabled: src.interpreter_state.gil_runtime_state_enabled,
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
            base_frame: 0,
            last_profiled_frame: 0,
            thread_id: src.thread_state.thread_id,
            native_thread_id: src.thread_state.native_thread_id,
            datastack_chunk: src.thread_state.datastack_chunk,
            status: src.thread_state.status,
            holds_gil: 0,
            gil_requested: 0,
            gc_frame: 0,
            current_exception: 0,
            exc_state: 0,
        },
        err_stackitem: ErrStackItemOffsets::default(),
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
        gen_object: GenObjectOffsets::default(),
        llist_node: LlistNodeOffsets::default(),
        debugger_support: DebuggerSupportOffsets::default(),
    }
}

/// Parse Python 3.13 debug offsets
#[must_use]
pub fn parse(data: &[u8]) -> Option<PyDebugOffsets> {
    if data.len() < std::mem::size_of::<PyDebugOffsets313>() {
        return None;
    }
    let offsets: &PyDebugOffsets313 =
        bytemuck::from_bytes(&data[..std::mem::size_of::<PyDebugOffsets313>()]);
    Some(convert_to_canonical(offsets))
}
