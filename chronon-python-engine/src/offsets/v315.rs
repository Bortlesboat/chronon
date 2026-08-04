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
    pub(super) struct InterpreterStateOffsets315 -> InterpreterStateOffsets {
        fields {
            size: store, id: store, next: store, threads_head: store, threads_main: store,
            gc: store, imports_modules: ignore, sysdict: validate, builtins: validate,
            ceval_gil: validate, gil_runtime_state: validate,
            gil_runtime_state_enabled: ignore, gil_runtime_state_locked: store,
            gil_runtime_state_holder: store, code_object_generation: store,
            tlbc_generation: store,
        }
        missing {}
    }
}

wire_offsets! {
    /// Python 3.15 thread-state offset group in wire order.
    pub(super) struct ThreadStateOffsets315 -> ThreadStateOffsets {
        fields {
            size: store, prev: validate, next: store, interp: store, current_frame: store,
            base_frame: store, last_profiled_frame: store, last_profiled_frame_seq: store,
            thread_id: store, native_thread_id: store, datastack_chunk: store, status: store,
            holds_gil: store, gil_requested: store, current_exception: store, exc_state: store,
        }
        missing { gc_frame }
    }
}

wire_offsets! {
    /// Python 3.15 interpreter-frame offset group in wire order.
    pub(super) struct InterpreterFrameOffsets315 -> InterpreterFrameOffsets {
        present {
            size, previous, executable, instr_ptr, localsplus, owner, stackpointer, tlbc_index,
        }
        missing {}
    }
}

wire_offsets! {
    /// Python 3.15 code-object offset group in wire order.
    pub(super) struct CodeObjectOffsets315 -> CodeObjectOffsets {
        fields {
            size: store, filename: store, name: validate, qualname: store, linetable: store,
            firstlineno: store, argcount: store, localsplusnames: store,
            localspluskinds: store, co_code_adaptive: store, co_tlbc: store,
        }
        missing {}
    }
}

wire_offsets! {
    /// Python 3.15 garbage-collector offset group in wire order.
    pub(super) struct GCOffsets315 -> GCOffsets {
        fields {
            size: store, collecting: store, frame: store,
            generation_stats_size: ignore, generation_stats: ignore,
        }
        missing {}
    }
}

wire_offsets! {
    /// Python 3.15 type-object offset group in wire order.
    pub(super) struct TypeObjectOffsets315 -> CanonicalTypeObjectOffsets {
        fields {
            size: store, tp_name: store, tp_repr: validate, tp_flags: store,
            tp_basicsize: store, tp_dictoffset: store,
        }
        missing {}
    }
}

wire_offsets! {
    /// Python 3.15 heap-type offset group in wire order.
    pub(super) struct HeapTypeObjectOffsets315 -> CanonicalHeapTypeObjectOffsets {
        fields { size: validate_size, ht_cached_keys: store }
        missing {}
    }
}

wire_offsets! {
    /// Python 3.15 Unicode-object offset group in wire order.
    /// `compactunicodeobject_size` is carried on the wire but not normalized.
    pub(super) struct UnicodeObjectOffsets315 -> UnicodeObjectOffsets {
        present { size, state, length, asciiobject_size }
        ignored { compactunicodeobject_size }
        missing {}
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default, Pod, Zeroable)]
pub(super) struct PyDebugOffsets315 {
    pub(super) cookie: [u8; 8],
    pub(super) version: u64,
    pub(super) free_threaded: u64,
    pub(super) runtime_state: WireRuntimeStateOffsets,
    pub(super) interpreter_state: InterpreterStateOffsets315,
    pub(super) thread_state: ThreadStateOffsets315,
    pub(super) err_stackitem: WireErrStackItemOffsets,
    pub(super) interpreter_frame: InterpreterFrameOffsets315,
    pub(super) code_object: CodeObjectOffsets315,
    pub(super) pyobject: WirePyObjectOffsets,
    pub(super) type_object: TypeObjectOffsets315,
    pub(super) heap_type_object: HeapTypeObjectOffsets315,
    pub(super) tuple_object: WireTupleObjectOffsets,
    pub(super) list_object: WireListObjectOffsets,
    pub(super) set_object: WireSetObjectOffsets,
    pub(super) dict_object: WireDictObjectOffsets,
    pub(super) float_object: WireFloatObjectOffsets,
    pub(super) long_object: WireLongObjectOffsets,
    pub(super) bytes_object: WireBytesObjectOffsets,
    pub(super) unicode_object: UnicodeObjectOffsets315,
    pub(super) gc: GCOffsets315,
    pub(super) gen_object: WireGenObjectOffsets,
    pub(super) llist_node: WireLlistNodeOffsets,
    pub(super) debugger_support: WireDebuggerSupportOffsets,
}

/// Convert Python 3.15 debug offsets to canonical format
#[must_use]
pub(super) fn convert_to_canonical(src: &PyDebugOffsets315) -> Option<PyDebugOffsets> {
    src.llist_node.validate().ok()?;
    src.debugger_support.validate().ok()?;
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
    })
}

/// Parse Python 3.15 debug offsets
#[must_use]
pub(super) fn parse(data: &[u8]) -> Option<PyDebugOffsets> {
    if data.len() < std::mem::size_of::<PyDebugOffsets315>() {
        return None;
    }
    let offsets: &PyDebugOffsets315 =
        bytemuck::from_bytes(&data[..std::mem::size_of::<PyDebugOffsets315>()]);
    convert_to_canonical(offsets)
}
