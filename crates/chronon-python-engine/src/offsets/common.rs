//! Common offset structures shared across Python versions.

/// Cookie at the start of a valid CPython debug-offset table.
pub const PY_DEBUG_COOKIE: &[u8; 8] = b"xdebugpy";

// CPython _PyInterpreterFrame.owner values (enum _frameowner in pycore_interpframe_structs.h).
// Only THREAD and GENERATOR frames contain active user code suitable for unwinding.
// FRAME_OBJECT frames are stale (kept alive by sys._getframe() or similar).
// INTERPRETER frames are internal scaffolding: the entry shim pushed by
// _PyEval_EvalFrameDefault and the base sentinel in each PyThreadState.
/// `_PyInterpreterFrame.owner` value for a thread-owned frame.
pub const FRAME_OWNED_BY_THREAD: u8 = 0;
/// `_PyInterpreterFrame.owner` value for a suspended generator frame.
pub const FRAME_OWNED_BY_GENERATOR: u8 = 1;
/// `_PyInterpreterFrame.owner` value for a frame kept by a `PyFrameObject`.
pub const FRAME_OWNED_BY_FRAME_OBJECT: u8 = 2;
/// `_PyInterpreterFrame.owner` value for CPython's internal entry frames.
pub const FRAME_OWNED_BY_INTERPRETER: u8 = 3;

pub(crate) const PY_TPFLAGS_INLINE_VALUES: u64 = 1 << 2;
pub(crate) const PY_TPFLAGS_MANAGED_DICT: u64 = 1 << 4;
pub(crate) const PY_TPFLAGS_HEAPTYPE: u64 = 1 << 9;
pub(crate) const PY_TPFLAGS_LONG_SUBCLASS: u64 = 1 << 24;
pub(crate) const PY_TPFLAGS_LIST_SUBCLASS: u64 = 1 << 25;
pub(crate) const PY_TPFLAGS_TUPLE_SUBCLASS: u64 = 1 << 26;
pub(crate) const PY_TPFLAGS_BYTES_SUBCLASS: u64 = 1 << 27;
pub(crate) const PY_TPFLAGS_UNICODE_SUBCLASS: u64 = 1 << 28;
pub(crate) const PY_TPFLAGS_DICT_SUBCLASS: u64 = 1 << 29;
pub(crate) const PY_TPFLAGS_TYPE_SUBCLASS: u64 = 1 << 31;

#[cfg(target_pointer_width = "64")]
pub(crate) const PYLONG_BITS_IN_DIGIT: u32 = 30;
#[cfg(target_pointer_width = "32")]
pub(crate) const PYLONG_BITS_IN_DIGIT: u32 = 15;

/// Width of a single PyLong `digit` in bytes: uint32_t on 64-bit builds,
/// uint16_t on 32-bit builds, matches the cfg split of `PYLONG_BITS_IN_DIGIT`.
#[cfg(target_pointer_width = "64")]
pub(crate) const PYLONG_DIGIT_BYTES: usize = 4;
#[cfg(target_pointer_width = "32")]
pub(crate) const PYLONG_DIGIT_BYTES: usize = 2;

// Fail to compile if a future edit nudges DIGIT_BYTES out of step with
// BITS_IN_DIGIT, both come from CPython's `Include/cpython/longintrepr.h`
// and must move together.
const _: () = assert!(PYLONG_DIGIT_BYTES * 8 >= PYLONG_BITS_IN_DIGIT as usize);

/// PyLong `lv_tag` layout (CPython 3.12+, `Include/cpython/longintrepr.h`):
/// the low 2 bits are the sign nibble (`_PyLong_SIGN_*`: `ZERO=1`,
/// `NEGATIVE=2`, else positive); the digit count lives in the bits above
/// `_PyLong_NON_SIZE_BITS`.
pub(crate) const PYLONG_SIGN_MASK: usize = 3;
pub(crate) const PYLONG_SIGN_NEGATIVE: usize = 2;
pub(crate) const PYLONG_NON_SIZE_BITS: u32 = 3;

pub(crate) const PY_CODE_LOCATION_INFO_ONE_LINE0: u8 = 10;
pub(crate) const PY_CODE_LOCATION_INFO_ONE_LINE1: u8 = 11;
pub(crate) const PY_CODE_LOCATION_INFO_ONE_LINE2: u8 = 12;
pub(crate) const PY_CODE_LOCATION_INFO_NO_COLUMNS: u8 = 13;
pub(crate) const PY_CODE_LOCATION_INFO_LONG: u8 = 14;
pub(crate) const PY_CODE_LOCATION_INFO_NONE: u8 = 15;

/// Maximum data payload expected in one CPython stack chunk.
pub const PY_DATA_STACK_CHUNK_SIZE: usize = 16 * 1024;
/// Byte offset of the previous-chunk pointer.
pub const STACK_CHUNK_PREVIOUS_OFFSET: usize = 0;
/// Byte offset of the chunk-size field.
pub const STACK_CHUNK_SIZE_OFFSET: usize = std::mem::size_of::<usize>();
/// Byte offset where interpreter-frame storage starts.
pub const STACK_CHUNK_DATA_OFFSET: usize = std::mem::size_of::<usize>() * 3;

use super::canonical::{
    BytesObjectOffsets, CanonicalTypeObjectOffsets, DictObjectOffsets, ErrStackItemOffsets,
    FloatObjectOffsets, GenObjectOffsets, ListObjectOffsets, LongObjectOffsets, PyObjectOffsets,
    RuntimeStateOffsets, SetObjectOffsets, TupleObjectOffsets, UnicodeObjectOffsets,
};

// Wire groups whose layout is the same in every version that carries them.

wire_offsets! {
    pub(super) struct WireRuntimeStateOffsets -> RuntimeStateOffsets {
        size: validate_size, finalizing: validate, interpreters_head: store,
    }
}

wire_offsets! {
    pub(super) struct WireErrStackItemOffsets -> ErrStackItemOffsets { exc_value: store }
}

wire_offsets! {
    pub(super) struct WirePyObjectOffsets -> PyObjectOffsets { size: store, ob_type: store }
}

wire_offsets! {
    /// `PyTypeObject` group before 3.15 added `tp_basicsize` and `tp_dictoffset`.
    pub(super) struct WireTypeObjectOffsets -> CanonicalTypeObjectOffsets {
        size: store, tp_name: store, tp_repr: validate, tp_flags: store,
    }
    missing { tp_basicsize, tp_dictoffset }
}

wire_offsets! {
    pub(super) struct WireTupleObjectOffsets -> TupleObjectOffsets {
        size: store, ob_item: store, ob_size: store,
    }
}

wire_offsets! {
    pub(super) struct WireListObjectOffsets -> ListObjectOffsets {
        size: store, ob_item: store, ob_size: store,
    }
}

wire_offsets! {
    pub(super) struct WireSetObjectOffsets -> SetObjectOffsets {
        size: store, used: store, table: store, mask: store,
    }
}

wire_offsets! {
    pub(super) struct WireDictObjectOffsets -> DictObjectOffsets {
        size: store, ma_keys: store, ma_values: store,
    }
}

wire_offsets! {
    pub(super) struct WireFloatObjectOffsets -> FloatObjectOffsets { size: store, ob_fval: store }
}

wire_offsets! {
    pub(super) struct WireLongObjectOffsets -> LongObjectOffsets {
        size: store, lv_tag: store, ob_digit: store,
    }
}

wire_offsets! {
    pub(super) struct WireBytesObjectOffsets -> BytesObjectOffsets {
        size: store, ob_size: store, ob_sval: store,
    }
}

wire_offsets! {
    /// `PyUnicodeObject` group before 3.15 added `compactunicodeobject_size`.
    pub(super) struct WireUnicodeObjectOffsets -> UnicodeObjectOffsets {
        size: store, state: store, length: store, asciiobject_size: store,
    }
}

wire_offsets! {
    pub(super) struct WireGenObjectOffsets -> GenObjectOffsets {
        size: store, gi_name: validate, gi_iframe: validate, gi_frame_state: validate,
    }
}

wire_offsets! {
    pub(super) struct WireLlistNodeOffsets { next: validate, prev: validate }
}

wire_offsets! {
    pub(super) struct WireDebuggerSupportOffsets {
        eval_breaker: validate, remote_debugger_support: validate,
        remote_debugging_enabled: validate, debugger_pending_call: validate,
        debugger_script_path: validate, debugger_script_path_size: validate,
    }
}
