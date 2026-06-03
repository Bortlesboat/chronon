//! Python 3.14 specific structures (760 bytes total).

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
pub struct ThreadStateOffsets314 {
    pub size: u64,
    pub prev: u64,
    pub next: u64,
    pub interp: u64,
    pub current_frame: u64,
    pub thread_id: u64,
    pub native_thread_id: u64,
    pub datastack_chunk: u64,
    pub status: u64,
    // NOTE: holds_gil, gil_requested, current_exception, exc_state are only in 3.15+
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct GCOffsets314 {
    pub size: u64,
    pub collecting: u64,
    // MISSING: frame
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct PyDebugOffsets314 {
    pub cookie: [u8; 8],
    pub version: u64,
    pub free_threaded: u64,
    pub runtime_state: RuntimeStateOffsets,
    pub interpreter_state: InterpreterStateOffsets,
    pub thread_state: ThreadStateOffsets314,
    // NOTE: err_stackitem is only in 3.15+
    pub interpreter_frame: InterpreterFrameOffsets,
    pub code_object: CodeObjectOffsets,
    pub pyobject: PyObjectOffsets,
    pub type_object: TypeObjectOffsets,
    pub tuple_object: TupleObjectOffsets,
    pub list_object: ListObjectOffsets,
    pub set_object: SetObjectOffsets,
    pub dict_object: DictObjectOffsets,
    pub float_object: FloatObjectOffsets,
    pub long_object: LongObjectOffsets,
    pub bytes_object: BytesObjectOffsets,
    pub unicode_object: UnicodeObjectOffsets,
    pub gc: GCOffsets314,
    pub gen_object: GenObjectOffsets,
    pub llist_node: LlistNodeOffsets,
    pub debugger_support: DebuggerSupportOffsets,
}

/// Convert Python 3.14 debug offsets to canonical format
#[must_use]
pub fn convert_to_canonical(src: &PyDebugOffsets314) -> PyDebugOffsets {
    PyDebugOffsets {
        cookie: src.cookie,
        version: src.version,
        free_threaded: src.free_threaded,
        runtime_state: src.runtime_state,
        interpreter_state: src.interpreter_state,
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
        interpreter_frame: src.interpreter_frame,
        code_object: src.code_object,
        pyobject: src.pyobject,
        type_object: src.type_object.into(),
        heap_type_object: Default::default(),
        tuple_object: src.tuple_object,
        list_object: src.list_object,
        set_object: src.set_object,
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
        gen_object: src.gen_object,
        llist_node: src.llist_node,
        debugger_support: src.debugger_support,
    }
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
    Some(convert_to_canonical(offsets))
}
