//! Python 3.15 specific structures.

use bytemuck::{Pod, Zeroable};

use super::canonical::{
    CanonicalHeapTypeObjectOffsets, CanonicalTypeObjectOffsets, CodeObjectOffsets, GCOffsets,
    InterpreterFrameOffsets, InterpreterStateOffsets, PyDebugOffsets, ThreadStateOffsets,
};
use super::common::{
    BytesObjectOffsets, DebuggerSupportOffsets, DictObjectOffsets, ErrStackItemOffsets,
    FloatObjectOffsets, GenObjectOffsets, ListObjectOffsets, LlistNodeOffsets, LongObjectOffsets,
    PyObjectOffsets, RuntimeStateOffsets, SetObjectOffsets, TupleObjectOffsets,
    UnicodeObjectOffsets,
};

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct InterpreterStateOffsets315 {
    pub size: u64,
    pub id: u64,
    pub next: u64,
    pub threads_head: u64,
    pub threads_main: u64,
    pub gc: u64,
    pub imports_modules: u64,
    pub sysdict: u64,
    pub builtins: u64,
    pub ceval_gil: u64,
    pub gil_runtime_state: u64,
    pub gil_runtime_state_enabled: u64,
    pub gil_runtime_state_locked: u64,
    pub gil_runtime_state_holder: u64,
    pub code_object_generation: u64,
    pub tlbc_generation: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct ThreadStateOffsets315 {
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
    pub holds_gil: u64,
    pub gil_requested: u64,
    pub current_exception: u64,
    pub exc_state: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct InterpreterFrameOffsets315 {
    pub size: u64,
    pub previous: u64,
    pub executable: u64,
    pub instr_ptr: u64,
    pub localsplus: u64,
    pub owner: u64,
    pub stackpointer: u64,
    pub tlbc_index: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct CodeObjectOffsets315 {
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
    pub co_tlbc: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct GCOffsets315 {
    pub size: u64,
    pub collecting: u64,
    pub frame: u64,
    pub generation_stats_size: u64,
    pub generation_stats: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct TypeObjectOffsets315 {
    pub size: u64,
    pub tp_name: u64,
    pub tp_repr: u64,
    pub tp_flags: u64,
    pub tp_basicsize: u64,
    pub tp_dictoffset: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct HeapTypeObjectOffsets315 {
    pub size: u64,
    pub ht_cached_keys: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct UnicodeObjectOffsets315 {
    pub size: u64,
    pub state: u64,
    pub length: u64,
    pub asciiobject_size: u64,
    pub compactunicodeobject_size: u64,
}

impl TypeObjectOffsets315 {
    #[must_use]
    fn canonical(self) -> CanonicalTypeObjectOffsets {
        CanonicalTypeObjectOffsets {
            size: self.size,
            tp_name: self.tp_name,
            tp_repr: self.tp_repr,
            tp_flags: self.tp_flags,
            tp_basicsize: self.tp_basicsize,
            tp_dictoffset: self.tp_dictoffset,
        }
    }
}

impl HeapTypeObjectOffsets315 {
    #[must_use]
    fn canonical(self) -> CanonicalHeapTypeObjectOffsets {
        CanonicalHeapTypeObjectOffsets {
            size: self.size,
            ht_cached_keys: self.ht_cached_keys,
        }
    }
}

impl UnicodeObjectOffsets315 {
    #[must_use]
    fn canonical(self) -> UnicodeObjectOffsets {
        UnicodeObjectOffsets {
            size: self.size,
            state: self.state,
            length: self.length,
            asciiobject_size: self.asciiobject_size,
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct PyDebugOffsets315 {
    pub cookie: [u8; 8],
    pub version: u64,
    pub free_threaded: u64,
    pub runtime_state: RuntimeStateOffsets,
    pub interpreter_state: InterpreterStateOffsets315,
    pub thread_state: ThreadStateOffsets315,
    pub err_stackitem: ErrStackItemOffsets,
    pub interpreter_frame: InterpreterFrameOffsets315,
    pub code_object: CodeObjectOffsets315,
    pub pyobject: PyObjectOffsets,
    pub type_object: TypeObjectOffsets315,
    pub heap_type_object: HeapTypeObjectOffsets315,
    pub tuple_object: TupleObjectOffsets,
    pub list_object: ListObjectOffsets,
    pub set_object: SetObjectOffsets,
    pub dict_object: DictObjectOffsets,
    pub float_object: FloatObjectOffsets,
    pub long_object: LongObjectOffsets,
    pub bytes_object: BytesObjectOffsets,
    pub unicode_object: UnicodeObjectOffsets315,
    pub gc: GCOffsets315,
    pub gen_object: GenObjectOffsets,
    pub llist_node: LlistNodeOffsets,
    pub debugger_support: DebuggerSupportOffsets,
}

/// Convert Python 3.15 debug offsets to canonical format
#[must_use]
pub fn convert_to_canonical(src: &PyDebugOffsets315) -> PyDebugOffsets {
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
            threads_main: src.interpreter_state.threads_main,
            gc: src.interpreter_state.gc,
            imports_modules: src.interpreter_state.imports_modules,
            sysdict: src.interpreter_state.sysdict,
            builtins: src.interpreter_state.builtins,
            ceval_gil: src.interpreter_state.ceval_gil,
            gil_runtime_state: src.interpreter_state.gil_runtime_state,
            gil_runtime_state_enabled: src.interpreter_state.gil_runtime_state_enabled,
            gil_runtime_state_locked: src.interpreter_state.gil_runtime_state_locked,
            gil_runtime_state_holder: src.interpreter_state.gil_runtime_state_holder,
            code_object_generation: src.interpreter_state.code_object_generation,
            tlbc_generation: src.interpreter_state.tlbc_generation,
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
            gc_frame: 0,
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
            stackpointer: src.interpreter_frame.stackpointer,
            tlbc_index: src.interpreter_frame.tlbc_index,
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
            co_tlbc: src.code_object.co_tlbc,
        },
        pyobject: src.pyobject,
        type_object: src.type_object.canonical(),
        heap_type_object: src.heap_type_object.canonical(),
        tuple_object: src.tuple_object,
        list_object: src.list_object,
        set_object: src.set_object,
        dict_object: src.dict_object,
        float_object: src.float_object,
        long_object: src.long_object,
        bytes_object: src.bytes_object,
        unicode_object: src.unicode_object.canonical(),
        gc: GCOffsets {
            size: src.gc.size,
            collecting: src.gc.collecting,
            frame: src.gc.frame,
            generation_stats_size: src.gc.generation_stats_size,
            generation_stats: src.gc.generation_stats,
        },
        gen_object: src.gen_object,
        llist_node: src.llist_node,
        debugger_support: src.debugger_support,
    }
}

/// Parse Python 3.15 debug offsets
#[must_use]
pub fn parse(data: &[u8]) -> Option<PyDebugOffsets> {
    if data.len() < std::mem::size_of::<PyDebugOffsets315>() {
        return None;
    }
    let offsets: &PyDebugOffsets315 =
        bytemuck::from_bytes(&data[..std::mem::size_of::<PyDebugOffsets315>()]);
    Some(convert_to_canonical(offsets))
}
