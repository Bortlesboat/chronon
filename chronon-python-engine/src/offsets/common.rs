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

wire_offset_group!(pub(super) struct WireRuntimeStateOffsets { size, finalizing, interpreters_head });
wire_offset_group!(pub(super) struct WireErrStackItemOffsets { exc_value });
wire_offset_group!(pub(super) struct WirePyObjectOffsets { size, ob_type });
wire_offset_group!(pub(super) struct WireTypeObjectOffsets { size, tp_name, tp_repr, tp_flags });
wire_offset_group!(pub(super) struct WireTupleObjectOffsets { size, ob_item, ob_size });
wire_offset_group!(pub(super) struct WireListObjectOffsets { size, ob_item, ob_size });
wire_offset_group!(pub(super) struct WireSetObjectOffsets { size, used, table, mask });
wire_offset_group!(pub(super) struct WireDictObjectOffsets { size, ma_keys, ma_values });
wire_offset_group!(pub(super) struct WireFloatObjectOffsets { size, ob_fval });
wire_offset_group!(pub(super) struct WireLongObjectOffsets { size, lv_tag, ob_digit });
wire_offset_group!(pub(super) struct WireBytesObjectOffsets { size, ob_size, ob_sval });
wire_offset_group!(pub(super) struct WireUnicodeObjectOffsets { size, state, length, asciiobject_size });
wire_offset_group!(pub(super) struct WireGenObjectOffsets { size, gi_name, gi_iframe, gi_frame_state });
wire_offset_group!(pub(super) struct WireLlistNodeOffsets { next, prev });
wire_offset_group!(pub(super) struct WireDebuggerSupportOffsets {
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

impl TryFrom<WireRuntimeStateOffsets> for super::canonical::RuntimeStateOffsets {
    type Error = ();

    fn try_from(src: WireRuntimeStateOffsets) -> Result<Self, Self::Error> {
        let _ = super::RemoteStructSize::from_wire(src.size).ok_or(())?;
        let _ = chronon_process::StructOffset::try_new(src.finalizing).ok_or(())?;
        Ok(Self {
            interpreters_head: super::FromWireField::from_wire(src.interpreters_head).ok_or(())?,
        })
    }
}
convert_wire_group!(WireErrStackItemOffsets -> ErrStackItemOffsets { exc_value });
convert_wire_group!(WirePyObjectOffsets -> PyObjectOffsets { size, ob_type });
impl TryFrom<WireTypeObjectOffsets> for super::canonical::TypeObjectOffsets {
    type Error = ();

    fn try_from(src: WireTypeObjectOffsets) -> Result<Self, Self::Error> {
        let _ = chronon_process::StructOffset::try_new(src.tp_repr).ok_or(())?;
        Ok(Self {
            size: super::FromWireField::from_wire(src.size).ok_or(())?,
            tp_name: super::FromWireField::from_wire(src.tp_name).ok_or(())?,
            tp_flags: super::FromWireField::from_wire(src.tp_flags).ok_or(())?,
        })
    }
}
convert_wire_group!(WireTupleObjectOffsets -> TupleObjectOffsets { size, ob_item, ob_size });
convert_wire_group!(WireListObjectOffsets -> ListObjectOffsets { size, ob_item, ob_size });
convert_wire_group!(WireSetObjectOffsets -> SetObjectOffsets { size, used, table, mask });
convert_wire_group!(WireDictObjectOffsets -> DictObjectOffsets { size, ma_keys, ma_values });
convert_wire_group!(WireFloatObjectOffsets -> FloatObjectOffsets { size, ob_fval });
convert_wire_group!(WireLongObjectOffsets -> LongObjectOffsets { size, lv_tag, ob_digit });
convert_wire_group!(WireBytesObjectOffsets -> BytesObjectOffsets { size, ob_size, ob_sval });
convert_wire_group!(WireUnicodeObjectOffsets -> UnicodeObjectOffsets { size, state, length, asciiobject_size });
impl TryFrom<WireGenObjectOffsets> for super::canonical::GenObjectOffsets {
    type Error = ();

    fn try_from(src: WireGenObjectOffsets) -> Result<Self, Self::Error> {
        let _ = chronon_process::StructOffset::try_new(src.gi_name).ok_or(())?;
        let _ = chronon_process::StructOffset::try_new(src.gi_iframe).ok_or(())?;
        let _ = chronon_process::StructOffset::try_new(src.gi_frame_state).ok_or(())?;
        Ok(Self {
            size: super::FromWireField::from_wire(src.size).ok_or(())?,
        })
    }
}

impl WireLlistNodeOffsets {
    pub(super) fn validate(self) -> Result<(), ()> {
        let _ = chronon_process::StructOffset::try_new(self.next).ok_or(())?;
        let _ = chronon_process::StructOffset::try_new(self.prev).ok_or(())?;
        Ok(())
    }
}

impl WireDebuggerSupportOffsets {
    pub(super) fn validate(self) -> Result<(), ()> {
        let fields = [
            self.eval_breaker,
            self.remote_debugger_support,
            self.remote_debugging_enabled,
            self.debugger_pending_call,
            self.debugger_script_path,
            self.debugger_script_path_size,
        ];
        for field in fields {
            let _ = chronon_process::StructOffset::try_new(field).ok_or(())?;
        }
        Ok(())
    }
}
