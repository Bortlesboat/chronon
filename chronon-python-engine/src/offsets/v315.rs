//! Python 3.15 specific structures.

use bytemuck::{Pod, Zeroable};

use super::canonical::{
    CanonicalHeapTypeObjectOffsets, CanonicalTypeObjectOffsets, CodeObjectOffsets, GCOffsets,
    InterpreterFrameOffsets, InterpreterStateOffsets, PyDebugOffsets, ThreadStateOffsets,
    UnicodeObjectOffsets,
};
use super::common::{
    WireBytesObjectOffsets, WireDebuggerSupportOffsets, WireDictObjectOffsets,
    WireErrStackItemOffsets, WireFloatObjectOffsets, WireGenObjectOffsets, WireListObjectOffsets,
    WireLlistNodeOffsets, WireLongObjectOffsets, WirePyObjectOffsets, WireRuntimeStateOffsets,
    WireSetObjectOffsets, WireTupleObjectOffsets,
};

wire_offsets! {
    /// Python 3.15 interpreter-state offset group in wire order.
    pub struct InterpreterStateOffsets315 -> InterpreterStateOffsets {
        present {
            size, id, next, threads_head, threads_main, gc, imports_modules, sysdict, builtins,
            ceval_gil, gil_runtime_state, gil_runtime_state_enabled, gil_runtime_state_locked,
            gil_runtime_state_holder, code_object_generation, tlbc_generation,
        }
        missing {}
    }
}

wire_offsets! {
    /// Python 3.15 thread-state offset group in wire order.
    pub struct ThreadStateOffsets315 -> ThreadStateOffsets {
        present {
            size, prev, next, interp, current_frame, base_frame, last_profiled_frame,
            last_profiled_frame_seq, thread_id, native_thread_id, datastack_chunk, status,
            holds_gil, gil_requested, current_exception, exc_state,
        }
        missing { gc_frame }
    }
}

wire_offsets! {
    /// Python 3.15 interpreter-frame offset group in wire order.
    pub struct InterpreterFrameOffsets315 -> InterpreterFrameOffsets {
        present {
            size, previous, executable, instr_ptr, localsplus, owner, stackpointer, tlbc_index,
        }
        missing {}
    }
}

wire_offsets! {
    /// Python 3.15 code-object offset group in wire order.
    pub struct CodeObjectOffsets315 -> CodeObjectOffsets {
        present {
            size, filename, name, qualname, linetable, firstlineno, argcount, localsplusnames,
            localspluskinds, co_code_adaptive, co_tlbc,
        }
        missing {}
    }
}

wire_offsets! {
    /// Python 3.15 garbage-collector offset group in wire order.
    pub struct GCOffsets315 -> GCOffsets {
        present { size, collecting, frame, generation_stats_size, generation_stats }
        missing {}
    }
}

wire_offsets! {
    /// Python 3.15 type-object offset group in wire order.
    pub struct TypeObjectOffsets315 -> CanonicalTypeObjectOffsets {
        present { size, tp_name, tp_repr, tp_flags, tp_basicsize, tp_dictoffset }
        missing {}
    }
}

wire_offsets! {
    /// Python 3.15 heap-type offset group in wire order.
    pub struct HeapTypeObjectOffsets315 -> CanonicalHeapTypeObjectOffsets {
        present { size, ht_cached_keys }
        missing {}
    }
}

wire_offsets! {
    /// Python 3.15 Unicode-object offset group in wire order.
    /// `compactunicodeobject_size` is carried on the wire but not normalized.
    pub struct UnicodeObjectOffsets315 -> UnicodeObjectOffsets {
        present { size, state, length, asciiobject_size }
        ignored { compactunicodeobject_size }
        missing {}
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct PyDebugOffsets315 {
    pub cookie: [u8; 8],
    pub version: u64,
    pub free_threaded: u64,
    pub runtime_state: WireRuntimeStateOffsets,
    pub interpreter_state: InterpreterStateOffsets315,
    pub thread_state: ThreadStateOffsets315,
    pub err_stackitem: WireErrStackItemOffsets,
    pub interpreter_frame: InterpreterFrameOffsets315,
    pub code_object: CodeObjectOffsets315,
    pub pyobject: WirePyObjectOffsets,
    pub type_object: TypeObjectOffsets315,
    pub heap_type_object: HeapTypeObjectOffsets315,
    pub tuple_object: WireTupleObjectOffsets,
    pub list_object: WireListObjectOffsets,
    pub set_object: WireSetObjectOffsets,
    pub dict_object: WireDictObjectOffsets,
    pub float_object: WireFloatObjectOffsets,
    pub long_object: WireLongObjectOffsets,
    pub bytes_object: WireBytesObjectOffsets,
    pub unicode_object: UnicodeObjectOffsets315,
    pub gc: GCOffsets315,
    pub gen_object: WireGenObjectOffsets,
    pub llist_node: WireLlistNodeOffsets,
    pub debugger_support: WireDebuggerSupportOffsets,
}

/// Convert Python 3.15 debug offsets to canonical format
#[must_use]
pub fn convert_to_canonical(src: &PyDebugOffsets315) -> Option<PyDebugOffsets> {
    Some(PyDebugOffsets {
        cookie: src.cookie,
        version: src.version,
        free_threaded: src.free_threaded,
        runtime_state: src.runtime_state.try_into().ok()?,
        interpreter_state: src.interpreter_state.try_into().ok()?,
        thread_state: src.thread_state.try_into().ok()?,
        err_stackitem: Some(src.err_stackitem.try_into().ok()?),
        interpreter_frame: src.interpreter_frame.try_into().ok()?,
        code_object: src.code_object.try_into().ok()?,
        pyobject: src.pyobject.try_into().ok()?,
        type_object: src.type_object.try_into().ok()?,
        heap_type_object: Some(src.heap_type_object.try_into().ok()?),
        tuple_object: src.tuple_object.try_into().ok()?,
        list_object: src.list_object.try_into().ok()?,
        set_object: Some(src.set_object.try_into().ok()?),
        dict_object: src.dict_object.try_into().ok()?,
        float_object: src.float_object.try_into().ok()?,
        long_object: src.long_object.try_into().ok()?,
        bytes_object: src.bytes_object.try_into().ok()?,
        unicode_object: src.unicode_object.try_into().ok()?,
        gc: src.gc.try_into().ok()?,
        gen_object: Some(src.gen_object.try_into().ok()?),
        llist_node: Some(src.llist_node.try_into().ok()?),
        debugger_support: Some(src.debugger_support.try_into().ok()?),
    })
}

/// Parse Python 3.15 debug offsets
#[must_use]
pub fn parse(data: &[u8]) -> Option<PyDebugOffsets> {
    if data.len() < std::mem::size_of::<PyDebugOffsets315>() {
        return None;
    }
    let offsets: &PyDebugOffsets315 =
        bytemuck::from_bytes(&data[..std::mem::size_of::<PyDebugOffsets315>()]);
    convert_to_canonical(offsets)
}
