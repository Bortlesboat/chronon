//! Common offset structures shared across Python versions.

use bytemuck::{Pod, Zeroable};

pub const PY_DEBUG_COOKIE: &[u8; 8] = b"xdebugpy";

pub const FRAME_SUSPENDED_YIELD_FROM: i8 = -1;
pub const FRAME_CLEARED: i8 = 4;
// CPython _PyInterpreterFrame.owner values (enum _frameowner in pycore_interpframe_structs.h).
// Only THREAD and GENERATOR frames contain active user code suitable for unwinding.
// FRAME_OBJECT frames are stale (kept alive by sys._getframe() or similar).
// INTERPRETER frames are internal scaffolding: the entry shim pushed by
// _PyEval_EvalFrameDefault and the base sentinel in each PyThreadState.
pub const FRAME_OWNED_BY_THREAD: u8 = 0;
pub const FRAME_OWNED_BY_GENERATOR: u8 = 1;
pub const FRAME_OWNED_BY_FRAME_OBJECT: u8 = 2;
pub const FRAME_OWNED_BY_INTERPRETER: u8 = 3;

pub const PY_TPFLAGS_INLINE_VALUES: u64 = 1 << 2;
pub const PY_TPFLAGS_MANAGED_DICT: u64 = 1 << 4;
pub const PY_TPFLAGS_HEAPTYPE: u64 = 1 << 9;
pub const PY_TPFLAGS_LONG_SUBCLASS: u64 = 1 << 24;
pub const PY_TPFLAGS_LIST_SUBCLASS: u64 = 1 << 25;
pub const PY_TPFLAGS_TUPLE_SUBCLASS: u64 = 1 << 26;
pub const PY_TPFLAGS_BYTES_SUBCLASS: u64 = 1 << 27;
pub const PY_TPFLAGS_UNICODE_SUBCLASS: u64 = 1 << 28;
pub const PY_TPFLAGS_DICT_SUBCLASS: u64 = 1 << 29;
pub const PY_TPFLAGS_TYPE_SUBCLASS: u64 = 1 << 31;

#[cfg(target_pointer_width = "64")]
pub const PYLONG_BITS_IN_DIGIT: u32 = 30;
#[cfg(target_pointer_width = "32")]
pub const PYLONG_BITS_IN_DIGIT: u32 = 15;

/// Width of a single PyLong `digit` in bytes: uint32_t on 64-bit builds,
/// uint16_t on 32-bit builds — matches the cfg split of `PYLONG_BITS_IN_DIGIT`.
#[cfg(target_pointer_width = "64")]
pub const PYLONG_DIGIT_BYTES: usize = 4;
#[cfg(target_pointer_width = "32")]
pub const PYLONG_DIGIT_BYTES: usize = 2;

// Fail to compile if a future edit nudges DIGIT_BYTES out of step with
// BITS_IN_DIGIT — both come from CPython's `Include/cpython/longintrepr.h`
// and must move together.
const _: () = assert!(PYLONG_DIGIT_BYTES * 8 >= PYLONG_BITS_IN_DIGIT as usize);

/// PyLong `lv_tag` layout (CPython 3.12+, `Include/cpython/longintrepr.h`):
/// the low 2 bits are the sign nibble (`_PyLong_SIGN_*`: `ZERO=1`,
/// `NEGATIVE=2`, else positive); the digit count lives in the bits above
/// `_PyLong_NON_SIZE_BITS`.
pub const PYLONG_SIGN_MASK: usize = 3;
pub const PYLONG_SIGN_NEGATIVE: usize = 2;
pub const PYLONG_NON_SIZE_BITS: u32 = 3;

pub const PY_CODE_LOCATION_INFO_SHORT0: u8 = 0;
pub const PY_CODE_LOCATION_INFO_ONE_LINE0: u8 = 10;
pub const PY_CODE_LOCATION_INFO_ONE_LINE1: u8 = 11;
pub const PY_CODE_LOCATION_INFO_ONE_LINE2: u8 = 12;
pub const PY_CODE_LOCATION_INFO_NO_COLUMNS: u8 = 13;
pub const PY_CODE_LOCATION_INFO_LONG: u8 = 14;
pub const PY_CODE_LOCATION_INFO_NONE: u8 = 15;

pub const PY_DATA_STACK_CHUNK_SIZE: usize = 16 * 1024;
pub const STACK_CHUNK_PREVIOUS_OFFSET: usize = 0;
pub const STACK_CHUNK_SIZE_OFFSET: usize = std::mem::size_of::<usize>();
pub const STACK_CHUNK_TOP_OFFSET: usize = std::mem::size_of::<usize>() * 2;
pub const STACK_CHUNK_DATA_OFFSET: usize = std::mem::size_of::<usize>() * 3;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct RuntimeStateOffsets {
    pub size: u64,
    pub finalizing: u64,
    pub interpreters_head: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct ErrStackItemOffsets {
    pub exc_value: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct PyObjectOffsets {
    pub size: u64,
    pub ob_type: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct TypeObjectOffsets {
    pub size: u64,
    pub tp_name: u64,
    pub tp_repr: u64,
    pub tp_flags: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct TupleObjectOffsets {
    pub size: u64,
    pub ob_item: u64,
    pub ob_size: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct ListObjectOffsets {
    pub size: u64,
    pub ob_item: u64,
    pub ob_size: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct SetObjectOffsets {
    pub size: u64,
    pub used: u64,
    pub table: u64,
    pub mask: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct DictObjectOffsets {
    pub size: u64,
    pub ma_keys: u64,
    pub ma_values: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct FloatObjectOffsets {
    pub size: u64,
    pub ob_fval: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct LongObjectOffsets {
    pub size: u64,
    pub lv_tag: u64,
    pub ob_digit: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct BytesObjectOffsets {
    pub size: u64,
    pub ob_size: u64,
    pub ob_sval: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct UnicodeObjectOffsets {
    pub size: u64,
    pub state: u64,
    pub length: u64,
    pub asciiobject_size: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct GenObjectOffsets {
    pub size: u64,
    pub gi_name: u64,
    pub gi_iframe: u64,
    pub gi_frame_state: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct LlistNodeOffsets {
    pub next: u64,
    pub prev: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct DebuggerSupportOffsets {
    pub eval_breaker: u64,
    pub remote_debugger_support: u64,
    pub remote_debugging_enabled: u64,
    pub debugger_pending_call: u64,
    pub debugger_script_path: u64,
    pub debugger_script_path_size: u64,
}
