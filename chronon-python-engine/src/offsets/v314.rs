//! Python 3.14 specific structures (760 bytes total).

use bytemuck::{Pod, Zeroable};

use super::canonical::{
    CodeObjectOffsets, GCOffsets, InterpreterFrameOffsets, InterpreterStateOffsets, PyDebugOffsets,
    ThreadStateOffsets,
};
use super::common::{
    WireBytesObjectOffsets, WireDebuggerSupportOffsets, WireDictObjectOffsets,
    WireFloatObjectOffsets, WireGenObjectOffsets, WireListObjectOffsets, WireLlistNodeOffsets,
    WireLongObjectOffsets, WirePyObjectOffsets, WireRuntimeStateOffsets, WireSetObjectOffsets,
    WireTupleObjectOffsets, WireTypeObjectOffsets, WireUnicodeObjectOffsets,
};

wire_offsets! {
    /// Python 3.14 interpreter-state offset group in wire order.
    pub struct InterpreterStateOffsets314 -> InterpreterStateOffsets {
        present {
            size, id, next, threads_head, threads_main, gc, imports_modules, sysdict, builtins,
            ceval_gil, gil_runtime_state, gil_runtime_state_enabled, gil_runtime_state_locked,
            gil_runtime_state_holder, code_object_generation, tlbc_generation,
        }
        missing {}
    }
}

wire_offsets! {
    /// Python 3.14 thread-state offset group in wire order.
    /// GIL and exception-status offsets first appear in the 3.15 wire group.
    pub struct ThreadStateOffsets314 -> ThreadStateOffsets {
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
    /// Python 3.14 interpreter-frame offset group in wire order.
    pub struct InterpreterFrameOffsets314 -> InterpreterFrameOffsets {
        present {
            size, previous, executable, instr_ptr, localsplus, owner, stackpointer, tlbc_index,
        }
        missing {}
    }
}

wire_offsets! {
    /// Python 3.14 code-object offset group in wire order.
    pub struct CodeObjectOffsets314 -> CodeObjectOffsets {
        present {
            size, filename, name, qualname, linetable, firstlineno, argcount, localsplusnames,
            localspluskinds, co_code_adaptive, co_tlbc,
        }
        missing {}
    }
}

wire_offsets! {
    /// Python 3.14 garbage-collector offset group in wire order.
    pub struct GCOffsets314 -> GCOffsets {
        present { size, collecting }
        missing { frame, generation_stats_size, generation_stats }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct PyDebugOffsets314 {
    pub cookie: [u8; 8],
    pub version: u64,
    pub free_threaded: u64,
    pub runtime_state: WireRuntimeStateOffsets,
    pub interpreter_state: InterpreterStateOffsets314,
    pub thread_state: ThreadStateOffsets314,
    // NOTE: err_stackitem is only in 3.15
    pub interpreter_frame: InterpreterFrameOffsets314,
    pub code_object: CodeObjectOffsets314,
    pub pyobject: WirePyObjectOffsets,
    pub type_object: WireTypeObjectOffsets,
    pub tuple_object: WireTupleObjectOffsets,
    pub list_object: WireListObjectOffsets,
    pub set_object: WireSetObjectOffsets,
    pub dict_object: WireDictObjectOffsets,
    pub float_object: WireFloatObjectOffsets,
    pub long_object: WireLongObjectOffsets,
    pub bytes_object: WireBytesObjectOffsets,
    pub unicode_object: WireUnicodeObjectOffsets,
    pub gc: GCOffsets314,
    pub gen_object: WireGenObjectOffsets,
    pub llist_node: WireLlistNodeOffsets,
    pub debugger_support: WireDebuggerSupportOffsets,
}

/// Convert Python 3.14 debug offsets to canonical format
#[must_use]
pub fn convert_to_canonical(src: &PyDebugOffsets314) -> Option<PyDebugOffsets> {
    Some(PyDebugOffsets {
        cookie: src.cookie,
        version: src.version,
        free_threaded: src.free_threaded,
        runtime_state: src.runtime_state.try_into().ok()?,
        interpreter_state: src.interpreter_state.try_into().ok()?,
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

/// Parse Python 3.14 debug offsets
#[must_use]
pub fn parse(data: &[u8]) -> Option<PyDebugOffsets> {
    let expected_size = std::mem::size_of::<PyDebugOffsets314>();
    tracing::trace!(
        data_len = data.len(),
        expected_size = expected_size,
        "v314::parse: attempting to parse Python 3.14 debug offsets"
    );
    if data.len() < expected_size {
        tracing::trace!(
            data_len = data.len(),
            expected_size = expected_size,
            "v314::parse: data too small"
        );
        return None;
    }
    let offsets: &PyDebugOffsets314 = bytemuck::from_bytes(&data[..expected_size]);
    tracing::trace!(
        cookie = %format!("{:02x?}", offsets.cookie),
        cookie_str = %String::from_utf8_lossy(&offsets.cookie),
        version = %format!("0x{:016x}", offsets.version),
        free_threaded = offsets.free_threaded,
        runtime_state_size = offsets.runtime_state.size,
        runtime_state_interpreters_head = offsets.runtime_state.interpreters_head,
        thread_state_size = offsets.thread_state.size,
        interp_frame_size = offsets.interpreter_frame.size,
        code_object_size = offsets.code_object.size,
        "v314::parse: parsed raw offsets struct"
    );
    convert_to_canonical(offsets)
}
