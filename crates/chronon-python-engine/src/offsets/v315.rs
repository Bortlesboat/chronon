//! Python 3.15 specific structures.

use bytemuck::{Pod, Zeroable};

use super::canonical::{
    CanonicalHeapTypeObjectOffsets, CanonicalTypeObjectOffsets, GCOffsets, PyDebugOffsets,
    ThreadStateOffsets, UnicodeObjectOffsets,
};
use super::common::{
    WireBytesObjectOffsets, WireDebuggerSupportOffsets, WireDictObjectOffsets,
    WireErrStackItemOffsets, WireFloatObjectOffsets, WireGenObjectOffsets, WireListObjectOffsets,
    WireLlistNodeOffsets, WireLongObjectOffsets, WirePyObjectOffsets, WireRuntimeStateOffsets,
    WireSetObjectOffsets, WireTupleObjectOffsets,
};
use super::v314::{CodeObjectOffsets314, InterpreterFrameOffsets314, InterpreterStateOffsets314};
use super::WireTable;

wire_offsets! {
    /// Python 3.15 thread-state offset group in wire order.
    pub(super) struct ThreadStateOffsets315 -> ThreadStateOffsets {
        size: store, prev: validate, next: store, interp: store, current_frame: store,
        base_frame: store, last_profiled_frame: store, last_profiled_frame_seq: store,
        thread_id: store, native_thread_id: store, datastack_chunk: store, status: store,
        holds_gil: store, gil_requested: store, current_exception: store, exc_state: store,
    }
    missing { gc_frame }
}

wire_offsets! {
    /// Python 3.15 garbage-collector offset group in wire order.
    pub(super) struct GCOffsets315 -> GCOffsets {
        size: store, collecting: store, frame: store,
        generation_stats_size: ignore, generation_stats: ignore,
    }
}

wire_offsets! {
    /// Python 3.15 type-object offset group in wire order.
    pub(super) struct TypeObjectOffsets315 -> CanonicalTypeObjectOffsets {
        size: store, tp_name: store, tp_repr: validate, tp_flags: store,
        tp_basicsize: store, tp_dictoffset: store,
    }
}

wire_offsets! {
    /// Python 3.15 heap-type offset group in wire order.
    pub(super) struct HeapTypeObjectOffsets315 -> CanonicalHeapTypeObjectOffsets {
        size: validate_size, ht_cached_keys: store,
    }
}

wire_offsets! {
    /// Python 3.15 Unicode-object offset group in wire order.
    /// `compactunicodeobject_size` is carried on the wire but not normalized.
    pub(super) struct UnicodeObjectOffsets315 -> UnicodeObjectOffsets {
        size: store, state: store, length: store, asciiobject_size: store,
        compactunicodeobject_size: ignore,
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default, Pod, Zeroable)]
pub(super) struct PyDebugOffsets315 {
    pub(super) cookie: [u8; 8],
    pub(super) version: u64,
    pub(super) free_threaded: u64,
    pub(super) runtime_state: WireRuntimeStateOffsets,
    pub(super) interpreter_state: InterpreterStateOffsets314,
    pub(super) thread_state: ThreadStateOffsets315,
    pub(super) err_stackitem: WireErrStackItemOffsets,
    pub(super) interpreter_frame: InterpreterFrameOffsets314,
    pub(super) code_object: CodeObjectOffsets314,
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

impl WireTable for PyDebugOffsets315 {
    const MINOR: u32 = 15;

    fn to_canonical(&self) -> Option<PyDebugOffsets> {
        self.llist_node.validate()?;
        self.debugger_support.validate()?;
        canonical_from_wire!(self, cookie: self.cookie,
            optional { err_stackitem, heap_type_object, set_object, gen_object }
            absent {}
        )
    }
}
