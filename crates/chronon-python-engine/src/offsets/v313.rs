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
use super::WireTable;

wire_offsets! {
    /// Python 3.13 interpreter-state offset group in wire order.
    pub(super) struct InterpreterStateOffsets313 -> InterpreterStateOffsets {
        size: store, id: store, next: store, threads_head: store, gc: store,
        imports_modules: ignore, sysdict: validate, builtins: validate,
        ceval_gil: validate, gil_runtime_state: validate,
        gil_runtime_state_enabled: ignore, gil_runtime_state_locked: store,
        gil_runtime_state_holder: store,
    }
    missing { threads_main, code_object_generation, tlbc_generation }
}

wire_offsets! {
    /// Python 3.13 thread-state offset group in wire order; 3.14 keeps it.
    pub(super) struct ThreadStateOffsets313 -> ThreadStateOffsets {
        size: store, prev: validate, next: store, interp: store, current_frame: store,
        thread_id: store, native_thread_id: store, datastack_chunk: store, status: store,
    }
    missing {
        base_frame, last_profiled_frame, last_profiled_frame_seq, holds_gil, gil_requested,
        gc_frame, current_exception, exc_state,
    }
}

wire_offsets! {
    /// Python 3.13 interpreter-frame offset group in wire order; the patched
    /// 3.12 fork uses it too.
    pub(super) struct InterpreterFrameOffsets313 -> InterpreterFrameOffsets {
        size: store, previous: store, executable: store, instr_ptr: store, localsplus: store,
        owner: store,
    }
    missing { stackpointer, tlbc_index }
}

wire_offsets! {
    /// Python 3.13 code-object offset group in wire order; the patched 3.12
    /// fork uses it too.
    pub(super) struct CodeObjectOffsets313 -> CodeObjectOffsets {
        size: store, filename: store, name: validate, qualname: store, linetable: store,
        firstlineno: store, argcount: store, localsplusnames: store,
        localspluskinds: store, co_code_adaptive: store,
    }
    missing { co_tlbc }
}

wire_offsets! {
    /// Python 3.13 garbage-collector offset group in wire order; the patched
    /// 3.12 fork and 3.14 use it too.
    pub(super) struct GCOffsets313 -> GCOffsets {
        size: store, collecting: store,
    }
    missing { frame }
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

impl WireTable for PyDebugOffsets313 {
    const MINOR: u32 = 13;

    fn to_canonical(&self) -> Option<PyDebugOffsets> {
        let mut offsets = canonical_from_wire!(self, cookie: self.cookie,
            optional {}
            absent { err_stackitem, heap_type_object, set_object, gen_object }
        )?;
        // The 3.13 table omits `threads_main`. It follows `threads_head` in this
        // exact interpreter-state layout.
        offsets.interpreter_state.threads_main = self
            .interpreter_state
            .threads_head
            .checked_add(std::mem::size_of::<usize>() as u64)
            .and_then(chronon_process::StructOffset::try_new);
        Some(offsets)
    }
}
