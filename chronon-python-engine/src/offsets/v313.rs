//! Python 3.13 specific structures (584 bytes total).

use bytemuck::{Pod, Zeroable};

use super::canonical::{
    CodeObjectOffsets, GCOffsets, InterpreterFrameOffsets, InterpreterStateOffsets, PyDebugOffsets,
    ThreadStateOffsets,
};
use super::common::{
    WireBytesObjectOffsets, WireDictObjectOffsets, WireFloatObjectOffsets, WireListObjectOffsets,
    WireLongObjectOffsets, WirePyObjectOffsets, WireRuntimeStateOffsets, WireTupleObjectOffsets,
    WireTypeObjectOffsets, WireUnicodeObjectOffsets,
};

wire_offsets! {
    /// Python 3.13 interpreter-state offset group in wire order.
    pub(super) struct InterpreterStateOffsets313 -> InterpreterStateOffsets {
        fields {
            size: store, id: store, next: store, threads_head: store, gc: store,
            imports_modules: ignore, sysdict: validate, builtins: validate,
            ceval_gil: validate, gil_runtime_state: validate,
            gil_runtime_state_enabled: ignore, gil_runtime_state_locked: store,
            gil_runtime_state_holder: store,
        }
        missing { threads_main, code_object_generation, tlbc_generation }
    }
}

wire_offsets! {
    /// Python 3.13 thread-state offset group in wire order.
    pub(super) struct ThreadStateOffsets313 -> ThreadStateOffsets {
        fields {
            size: store, prev: validate, next: store, interp: store, current_frame: store,
            thread_id: store, native_thread_id: store, datastack_chunk: store, status: store,
        }
        missing {
            base_frame, last_profiled_frame, last_profiled_frame_seq, holds_gil, gil_requested,
            gc_frame, current_exception, exc_state,
        }
    }
}

wire_offsets! {
    /// Python 3.13 interpreter-frame offset group in wire order.
    pub(super) struct InterpreterFrameOffsets313 -> InterpreterFrameOffsets {
        present { size, previous, executable, instr_ptr, localsplus, owner }
        missing { stackpointer, tlbc_index }
    }
}

wire_offsets! {
    /// Python 3.13 code-object offset group in wire order.
    pub(super) struct CodeObjectOffsets313 -> CodeObjectOffsets {
        fields {
            size: store, filename: store, name: validate, qualname: store, linetable: store,
            firstlineno: store, argcount: store, localsplusnames: store,
            localspluskinds: store, co_code_adaptive: store,
        }
        missing { co_tlbc }
    }
}

wire_offsets! {
    /// Python 3.13 garbage-collector offset group in wire order.
    pub(super) struct GCOffsets313 -> GCOffsets {
        fields { size: store, collecting: store }
        missing { frame }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default, Pod, Zeroable)]
pub(super) struct PyDebugOffsets313 {
    pub(super) cookie: [u8; 8],
    pub(super) version: u64,
    pub(super) free_threaded: u64,
    pub(super) runtime_state: WireRuntimeStateOffsets,
    pub(super) interpreter_state: InterpreterStateOffsets313,
    pub(super) thread_state: ThreadStateOffsets313,
    // NO err_stackitem
    pub(super) interpreter_frame: InterpreterFrameOffsets313,
    pub(super) code_object: CodeObjectOffsets313,
    pub(super) pyobject: WirePyObjectOffsets,
    pub(super) type_object: WireTypeObjectOffsets,
    pub(super) tuple_object: WireTupleObjectOffsets,
    pub(super) list_object: WireListObjectOffsets,
    // NO set_object
    pub(super) dict_object: WireDictObjectOffsets,
    pub(super) float_object: WireFloatObjectOffsets,
    pub(super) long_object: WireLongObjectOffsets,
    pub(super) bytes_object: WireBytesObjectOffsets,
    pub(super) unicode_object: WireUnicodeObjectOffsets,
    pub(super) gc: GCOffsets313,
    // NO gen_object, llist_node, debugger_support
}

/// Convert Python 3.13 debug offsets to canonical format
#[must_use]
pub(super) fn convert_to_canonical(src: &PyDebugOffsets313) -> Option<PyDebugOffsets> {
    let mut interpreter_state: InterpreterStateOffsets = src.interpreter_state.try_into().ok()?;
    // The 3.13 table omits `threads_main`. It follows `threads_head` in this
    // exact interpreter-state layout.
    interpreter_state.threads_main = src
        .interpreter_state
        .threads_head
        .checked_add(std::mem::size_of::<usize>() as u64)
        .and_then(chronon_process::StructOffset::try_new);

    Some(PyDebugOffsets {
        cookie: src.cookie,
        version: src.version,
        free_threaded: src.free_threaded,
        runtime_state: src.runtime_state.try_into().ok()?,
        interpreter_state,
        thread_state: src.thread_state.try_into().ok()?,
        err_stackitem: None,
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
        gen_object: None,
    })
}

/// Parse Python 3.13 debug offsets
#[must_use]
pub(super) fn parse(data: &[u8]) -> Option<PyDebugOffsets> {
    if data.len() < std::mem::size_of::<PyDebugOffsets313>() {
        return None;
    }
    let offsets: &PyDebugOffsets313 =
        bytemuck::from_bytes(&data[..std::mem::size_of::<PyDebugOffsets313>()]);
    convert_to_canonical(offsets)
}
