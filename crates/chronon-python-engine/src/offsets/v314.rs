//! Python 3.14 specific structures (760 bytes total).

use bytemuck::{Pod, Zeroable};

use super::canonical::{
    CodeObjectOffsets, InterpreterFrameOffsets, InterpreterStateOffsets, PyDebugOffsets,
};
use super::common::{
    WireBytesObjectOffsets, WireDebuggerSupportOffsets, WireDictObjectOffsets,
    WireFloatObjectOffsets, WireGenObjectOffsets, WireListObjectOffsets, WireLlistNodeOffsets,
    WireLongObjectOffsets, WirePyObjectOffsets, WireRuntimeStateOffsets, WireSetObjectOffsets,
    WireTupleObjectOffsets, WireTypeObjectOffsets, WireUnicodeObjectOffsets,
};
use super::v313::{GCOffsets313, ThreadStateOffsets313};
use super::WireTable;

wire_offsets! {
    /// Python 3.14 interpreter-state offset group in wire order; 3.15 keeps it.
    pub(super) struct InterpreterStateOffsets314 -> InterpreterStateOffsets {
        size: store, id: store, next: store, threads_head: store, threads_main: store,
        gc: store, imports_modules: ignore, sysdict: validate, builtins: validate,
        ceval_gil: validate, gil_runtime_state: validate,
        gil_runtime_state_enabled: ignore, gil_runtime_state_locked: store,
        gil_runtime_state_holder: store, code_object_generation: store,
        tlbc_generation: store,
    }
}

wire_offsets! {
    /// Python 3.14 interpreter-frame offset group in wire order; 3.15 keeps it.
    pub(super) struct InterpreterFrameOffsets314 -> InterpreterFrameOffsets {
        size: store, previous: store, executable: store, instr_ptr: store, localsplus: store,
        owner: store, stackpointer: store, tlbc_index: store,
    }
}

wire_offsets! {
    /// Python 3.14 code-object offset group in wire order; 3.15 keeps it.
    pub(super) struct CodeObjectOffsets314 -> CodeObjectOffsets {
        size: store, filename: store, name: validate, qualname: store, linetable: store,
        firstlineno: store, argcount: store, localsplusnames: store,
        localspluskinds: store, co_code_adaptive: store, co_tlbc: store,
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct PyDebugOffsets314 {
    pub(super) cookie: [u8; 8],
    pub(super) version: u64,
    pub(super) free_threaded: u64,
    pub(super) runtime_state: WireRuntimeStateOffsets,
    pub(super) interpreter_state: InterpreterStateOffsets314,
    // GIL and exception-status offsets first appear in the 3.15 group.
    pub(super) thread_state: ThreadStateOffsets313,
    // NOTE: err_stackitem is only in 3.15
    pub(super) interpreter_frame: InterpreterFrameOffsets314,
    pub(super) code_object: CodeObjectOffsets314,
    pub(super) pyobject: WirePyObjectOffsets,
    pub(super) type_object: WireTypeObjectOffsets,
    pub(super) tuple_object: WireTupleObjectOffsets,
    pub(super) list_object: WireListObjectOffsets,
    pub(super) set_object: WireSetObjectOffsets,
    pub(super) dict_object: WireDictObjectOffsets,
    pub(super) float_object: WireFloatObjectOffsets,
    pub(super) long_object: WireLongObjectOffsets,
    pub(super) bytes_object: WireBytesObjectOffsets,
    pub(super) unicode_object: WireUnicodeObjectOffsets,
    pub(super) gc: GCOffsets313,
    pub(super) gen_object: WireGenObjectOffsets,
    pub(super) llist_node: WireLlistNodeOffsets,
    pub(super) debugger_support: WireDebuggerSupportOffsets,
}

impl WireTable for PyDebugOffsets314 {
    const MINOR: u32 = 14;

    fn to_canonical(&self) -> Option<PyDebugOffsets> {
        self.llist_node.validate()?;
        self.debugger_support.validate()?;
        canonical_from_wire!(self, cookie: self.cookie,
            optional { set_object, gen_object }
            absent { err_stackitem, heap_type_object }
        )
    }

    fn parse(data: &[u8]) -> Option<PyDebugOffsets> {
        let expected_size = std::mem::size_of::<Self>();
        tracing::trace!(
            data_len = data.len(),
            expected_size = expected_size,
            "v314::parse: attempting to parse Python 3.14 debug offsets"
        );
        let Some(bytes) = data.get(..expected_size) else {
            tracing::trace!(
                data_len = data.len(),
                expected_size = expected_size,
                "v314::parse: data too small"
            );
            return None;
        };
        let offsets: Self = bytemuck::pod_read_unaligned(bytes);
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
        offsets.to_canonical()
    }
}
