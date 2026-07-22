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
    pub struct InterpreterStateOffsets313 -> InterpreterStateOffsets {
        present {
            size, id, next, threads_head, gc, imports_modules, sysdict, builtins, ceval_gil,
            gil_runtime_state, gil_runtime_state_enabled, gil_runtime_state_locked,
            gil_runtime_state_holder,
        }
        missing { threads_main, code_object_generation, tlbc_generation }
    }
}

wire_offsets! {
    /// Python 3.13 thread-state offset group in wire order.
    pub struct ThreadStateOffsets313 -> ThreadStateOffsets {
        present {
            size, prev, next, interp, current_frame, thread_id, native_thread_id, datastack_chunk,
            status,
        }
        missing {
            base_frame, last_profiled_frame, last_profiled_frame_seq, holds_gil, gil_requested,
            gc_frame, current_exception, exc_state,
        }
    }
}

wire_offsets! {
    /// Python 3.13 interpreter-frame offset group in wire order.
    pub struct InterpreterFrameOffsets313 -> InterpreterFrameOffsets {
        present { size, previous, executable, instr_ptr, localsplus, owner }
        missing { stackpointer, tlbc_index }
    }
}

wire_offsets! {
    /// Python 3.13 code-object offset group in wire order.
    pub struct CodeObjectOffsets313 -> CodeObjectOffsets {
        present {
            size, filename, name, qualname, linetable, firstlineno, argcount, localsplusnames,
            localspluskinds, co_code_adaptive,
        }
        missing { co_tlbc }
    }
}

wire_offsets! {
    /// Python 3.13 garbage-collector offset group in wire order.
    pub struct GCOffsets313 -> GCOffsets {
        present { size, collecting }
        missing { frame, generation_stats_size, generation_stats }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct PyDebugOffsets313 {
    pub cookie: [u8; 8],
    pub version: u64,
    pub free_threaded: u64,
    pub runtime_state: WireRuntimeStateOffsets,
    pub interpreter_state: InterpreterStateOffsets313,
    pub thread_state: ThreadStateOffsets313,
    // NO err_stackitem
    pub interpreter_frame: InterpreterFrameOffsets313,
    pub code_object: CodeObjectOffsets313,
    pub pyobject: WirePyObjectOffsets,
    pub type_object: WireTypeObjectOffsets,
    pub tuple_object: WireTupleObjectOffsets,
    pub list_object: WireListObjectOffsets,
    // NO set_object
    pub dict_object: WireDictObjectOffsets,
    pub float_object: WireFloatObjectOffsets,
    pub long_object: WireLongObjectOffsets,
    pub bytes_object: WireBytesObjectOffsets,
    pub unicode_object: WireUnicodeObjectOffsets,
    pub gc: GCOffsets313,
    // NO gen_object, llist_node, debugger_support
}

/// Convert Python 3.13 debug offsets to canonical format
#[must_use]
pub fn convert_to_canonical(src: &PyDebugOffsets313) -> Option<PyDebugOffsets> {
    let mut interpreter_state: InterpreterStateOffsets = src.interpreter_state.try_into().ok()?;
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
        llist_node: None,
        debugger_support: None,
    })
}

/// Parse Python 3.13 debug offsets
#[must_use]
pub fn parse(data: &[u8]) -> Option<PyDebugOffsets> {
    if data.len() < std::mem::size_of::<PyDebugOffsets313>() {
        return None;
    }
    let offsets: &PyDebugOffsets313 =
        bytemuck::from_bytes(&data[..std::mem::size_of::<PyDebugOffsets313>()]);
    convert_to_canonical(offsets)
}
