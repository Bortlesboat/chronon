//! Common offset structures shared across Python versions.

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

wire_offset_group!(pub struct WireRuntimeStateOffsets { size, finalizing, interpreters_head });
wire_offset_group!(pub struct WireErrStackItemOffsets { exc_value });
wire_offset_group!(pub struct WirePyObjectOffsets { size, ob_type });
wire_offset_group!(pub struct WireTypeObjectOffsets { size, tp_name, tp_repr, tp_flags });
wire_offset_group!(pub struct WireTupleObjectOffsets { size, ob_item, ob_size });
wire_offset_group!(pub struct WireListObjectOffsets { size, ob_item, ob_size });
wire_offset_group!(pub struct WireSetObjectOffsets { size, used, table, mask });
wire_offset_group!(pub struct WireDictObjectOffsets { size, ma_keys, ma_values });
wire_offset_group!(pub struct WireFloatObjectOffsets { size, ob_fval });
wire_offset_group!(pub struct WireLongObjectOffsets { size, lv_tag, ob_digit });
wire_offset_group!(pub struct WireBytesObjectOffsets { size, ob_size, ob_sval });
wire_offset_group!(pub struct WireUnicodeObjectOffsets { size, state, length, asciiobject_size });
wire_offset_group!(pub struct WireGenObjectOffsets { size, gi_name, gi_iframe, gi_frame_state });
wire_offset_group!(pub struct WireLlistNodeOffsets { next, prev });
wire_offset_group!(pub struct WireDebuggerSupportOffsets {
    eval_breaker,
    remote_debugger_support,
    remote_debugging_enabled,
    debugger_pending_call,
    debugger_script_path,
    debugger_script_path_size,
});

macro_rules! convert_wire_group {
    ($wire:ident -> $canonical:ident { $($field:ident),* $(,)? }) => {
        impl TryFrom<$wire> for super::canonical::$canonical {
            type Error = ();

            fn try_from(src: $wire) -> Result<Self, Self::Error> {
                Ok(Self {
                    $($field: super::FromWireField::from_wire(src.$field).ok_or(())?,)*
                })
            }
        }
    };
}

convert_wire_group!(WireRuntimeStateOffsets -> RuntimeStateOffsets { size, finalizing, interpreters_head });
convert_wire_group!(WireErrStackItemOffsets -> ErrStackItemOffsets { exc_value });
convert_wire_group!(WirePyObjectOffsets -> PyObjectOffsets { size, ob_type });
convert_wire_group!(WireTypeObjectOffsets -> TypeObjectOffsets { size, tp_name, tp_repr, tp_flags });
convert_wire_group!(WireTupleObjectOffsets -> TupleObjectOffsets { size, ob_item, ob_size });
convert_wire_group!(WireListObjectOffsets -> ListObjectOffsets { size, ob_item, ob_size });
convert_wire_group!(WireSetObjectOffsets -> SetObjectOffsets { size, used, table, mask });
convert_wire_group!(WireDictObjectOffsets -> DictObjectOffsets { size, ma_keys, ma_values });
convert_wire_group!(WireFloatObjectOffsets -> FloatObjectOffsets { size, ob_fval });
convert_wire_group!(WireLongObjectOffsets -> LongObjectOffsets { size, lv_tag, ob_digit });
convert_wire_group!(WireBytesObjectOffsets -> BytesObjectOffsets { size, ob_size, ob_sval });
convert_wire_group!(WireUnicodeObjectOffsets -> UnicodeObjectOffsets { size, state, length, asciiobject_size });
convert_wire_group!(WireGenObjectOffsets -> GenObjectOffsets { size, gi_name, gi_iframe, gi_frame_state });
convert_wire_group!(WireLlistNodeOffsets -> LlistNodeOffsets { next, prev });
convert_wire_group!(WireDebuggerSupportOffsets -> DebuggerSupportOffsets {
    eval_breaker,
    remote_debugger_support,
    remote_debugging_enabled,
    debugger_pending_call,
    debugger_script_path,
    debugger_script_path_size,
});
