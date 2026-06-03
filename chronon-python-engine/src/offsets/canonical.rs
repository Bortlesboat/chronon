//! Canonical debug offsets structure (Python 3.15+).
//!
//! This is the "target" format that all version-specific structs are converted to.

use bytemuck::{Pod, Zeroable};

use super::common::{
    BytesObjectOffsets, DebuggerSupportOffsets, DictObjectOffsets, ErrStackItemOffsets,
    FloatObjectOffsets, GenObjectOffsets, ListObjectOffsets, LlistNodeOffsets, LongObjectOffsets,
    PyObjectOffsets, RuntimeStateOffsets, SetObjectOffsets, TupleObjectOffsets,
    UnicodeObjectOffsets, PY_DEBUG_COOKIE,
};

pub const PY_TAG_BITS: usize = 0b11;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct InterpreterStateOffsets {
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
pub struct ThreadStateOffsets {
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
    pub gc_frame: u64,
    pub current_exception: u64,
    pub exc_state: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct InterpreterFrameOffsets {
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
pub struct CodeObjectOffsets {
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
pub struct GCOffsets {
    pub size: u64,
    pub collecting: u64,
    pub frame: u64,
    pub generation_stats_size: u64,
    pub generation_stats: u64,
}

/// Internal normalized type offsets. Older wire layouts leave the tail fields
/// zero because their debug-offset structs do not carry them.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct CanonicalTypeObjectOffsets {
    pub size: u64,
    pub tp_name: u64,
    pub tp_repr: u64,
    pub tp_flags: u64,
    pub tp_basicsize: u64,
    pub tp_dictoffset: u64,
}

impl From<super::common::TypeObjectOffsets> for CanonicalTypeObjectOffsets {
    fn from(offsets: super::common::TypeObjectOffsets) -> Self {
        Self {
            size: offsets.size,
            tp_name: offsets.tp_name,
            tp_repr: offsets.tp_repr,
            tp_flags: offsets.tp_flags,
            tp_basicsize: 0,
            tp_dictoffset: 0,
        }
    }
}

/// Internal normalized heap-type offsets. They are zero for older wire layouts
/// that do not expose heap-type-specific fields.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct CanonicalHeapTypeObjectOffsets {
    pub size: u64,
    pub ht_cached_keys: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct PyDebugOffsets {
    pub cookie: [u8; 8],
    pub version: u64,
    pub free_threaded: u64,
    pub runtime_state: RuntimeStateOffsets,
    pub interpreter_state: InterpreterStateOffsets,
    pub thread_state: ThreadStateOffsets,
    pub err_stackitem: ErrStackItemOffsets,
    pub interpreter_frame: InterpreterFrameOffsets,
    pub code_object: CodeObjectOffsets,
    pub pyobject: PyObjectOffsets,
    pub type_object: CanonicalTypeObjectOffsets,
    pub heap_type_object: CanonicalHeapTypeObjectOffsets,
    pub tuple_object: TupleObjectOffsets,
    pub list_object: ListObjectOffsets,
    pub set_object: SetObjectOffsets,
    pub dict_object: DictObjectOffsets,
    pub float_object: FloatObjectOffsets,
    pub long_object: LongObjectOffsets,
    pub bytes_object: BytesObjectOffsets,
    pub unicode_object: UnicodeObjectOffsets,
    pub gc: GCOffsets,
    pub gen_object: GenObjectOffsets,
    pub llist_node: LlistNodeOffsets,
    pub debugger_support: DebuggerSupportOffsets,
}

impl PyDebugOffsets {
    #[must_use]
    pub fn validate_cookie(&self) -> bool {
        self.cookie == *PY_DEBUG_COOKIE
    }

    #[must_use]
    pub fn major_version(&self) -> u32 {
        ((self.version >> 24) & 0xFF) as u32
    }

    #[must_use]
    pub fn minor_version(&self) -> u32 {
        ((self.version >> 16) & 0xFF) as u32
    }

    #[must_use]
    pub fn micro_version(&self) -> u32 {
        ((self.version >> 8) & 0xFF) as u32
    }

    /// Get human-readable version string
    #[must_use]
    pub fn version_string(&self) -> String {
        format!(
            "{}.{}.{}",
            self.major_version(),
            self.minor_version(),
            self.micro_version()
        )
    }

    /// Check if GIL detection is available (`holds_gil` offset exists)
    #[must_use]
    pub fn supports_gil_detection(&self) -> bool {
        self.thread_state.holds_gil != 0
    }

    /// Check if exception detection is available (`current_exception` offset exists).
    /// Python 3.12 is excluded because its exception fields have different semantics
    /// (`exc_state.exc_value` contains None instead of NULL when no exception).
    #[must_use]
    pub fn supports_exception_detection(&self) -> bool {
        self.thread_state.current_exception != 0 && self.minor_version() != 12
    }

    /// Check if `exc_state.exc_value` can be used for exception detection.
    /// Python 3.12 is excluded because it sets `exc_state.exc_value` to None (not NULL)
    /// when no exception, which would cause false positives.
    #[must_use]
    pub fn supports_exc_state_detection(&self) -> bool {
        self.thread_state.exc_state != 0 && self.minor_version() != 12
    }
}
