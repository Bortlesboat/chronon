//! Debug Offsets - Rust port of `Include/internal/pycore_debug_offsets.h`
//!
//! This module provides the debug offset structures that allow out-of-process
//! profilers to locate Python runtime data structures.
//!
//! Version-specific layouts are handled by separate submodules, with all
//! versions being converted to the canonical format for uniform handling.

/// Validates one raw debug-offset field and converts it to its stored type.
trait FromWireField: Sized {
    /// Return `None` when the wire value cannot represent this field type.
    fn from_wire(value: u64) -> Option<Self>;
}

impl FromWireField for RemoteStructSize {
    fn from_wire(value: u64) -> Option<Self> {
        Self::from_wire(value)
    }
}

impl FromWireField for chronon_process::StructOffset {
    fn from_wire(value: u64) -> Option<Self> {
        Self::try_new(value)
    }
}

impl FromWireField for Option<chronon_process::StructOffset> {
    fn from_wire(value: u64) -> Option<Self> {
        if value == 0 {
            Some(None)
        } else {
            chronon_process::StructOffset::try_new(value).map(Some)
        }
    }
}

// One declaration per wire group, fields in CPython wire order. Each mode says
// what conversion does with the field: `store` keeps it in the canonical group
// (optional canonical offsets map zero to `None`), `validate` and
// `validate_size` check it and drop it, and `ignore` only consumes its wire
// position. Canonical fields absent from this wire group are listed in
// `missing` and become `None`. A group without `-> Canonical` is only validated.
macro_rules! wire_offsets {
    (
        $(#[$meta:meta])*
        $visibility:vis struct $wire:ident -> $canonical:ty {
            $($field:ident : $mode:ident),* $(,)?
        }
        $(missing { $($missing:ident),* $(,)? })?
    ) => {
        wire_offsets! {
            $(#[$meta])*
            $visibility struct $wire { $($field : $mode),* }
        }

        impl TryFrom<$wire> for $canonical {
            type Error = ();

            fn try_from(src: $wire) -> Result<Self, Self::Error> {
                src.validate().ok_or(())?;
                wire_offsets!(@build src [$($($missing),*)?] []; $($field : $mode),*)
            }
        }
    };
    (
        $(#[$meta:meta])*
        $visibility:vis struct $wire:ident {
            $($field:ident : $mode:ident),* $(,)?
        }
    ) => {
        $(#[$meta])*
        #[repr(C)]
        #[derive(Clone, Copy, Default, bytemuck::Pod, bytemuck::Zeroable)]
        $visibility struct $wire {
            $(pub(super) $field: u64,)*
        }

        impl $wire {
            /// Check the fields that are validated but not kept.
            pub(super) fn validate(&self) -> Option<()> {
                $(wire_offsets!(@check $mode self.$field);)*
                Some(())
            }
        }
    };
    // Internal: validate one field according to its mode.
    (@check store $value:expr) => {};
    (@check ignore $value:expr) => {};
    (@check validate $value:expr) => {
        let _ = chronon_process::StructOffset::try_new($value)?;
    };
    (@check validate_size $value:expr) => {
        let _ = $crate::offsets::RemoteStructSize::from_wire($value)?;
    };
    // Internal: collect the `store` fields, then build the canonical group.
    (@build $src:ident [$($missing:ident),*] [$($stored:ident),*];) => {
        Ok(Self {
            $($stored: $crate::offsets::FromWireField::from_wire($src.$stored).ok_or(())?,)*
            $($missing: None,)*
        })
    };
    (@build $src:ident [$($missing:ident),*] [$($stored:ident),*];
        $field:ident : store $(, $($rest:tt)*)?
    ) => {
        wire_offsets!(@build $src [$($missing),*] [$($stored,)* $field]; $($($rest)*)?)
    };
    (@build $src:ident [$($missing:ident),*] [$($stored:ident),*];
        $field:ident : $mode:ident $(, $($rest:tt)*)?
    ) => {
        wire_offsets!(@build $src [$($missing),*] [$($stored),*]; $($($rest)*)?)
    };
}

/// Builds the canonical table from a wire table. Every version carries the
/// required groups under their canonical names; `optional` lists the
/// version-dependent groups this wire table has, `absent` the ones it lacks.
macro_rules! canonical_from_wire {
    (
        $src:expr, cookie: $cookie:expr,
        optional { $($optional:ident),* $(,)? }
        absent { $($absent:ident),* $(,)? }
    ) => {{
        let src = $src;
        // Every PyTypeObject starts with a PyObject header.
        if src.pyobject.size > src.type_object.size {
            return None;
        }
        Some($crate::offsets::PyDebugOffsets {
            cookie: $cookie,
            version: $crate::offsets::PyVersion::from_hex(src.version),
            free_threaded: src.free_threaded != 0,
            runtime_state: src.runtime_state.try_into().ok()?,
            interpreter_state: src.interpreter_state.try_into().ok()?,
            thread_state: src.thread_state.try_into().ok()?,
            interpreter_frame: src.interpreter_frame.try_into().ok()?,
            code_object: src.code_object.try_into().ok()?,
            pyobject: src.pyobject.try_into().ok()?,
            type_object: src.type_object.try_into().ok()?,
            tuple_object: src.tuple_object.try_into().ok()?,
            list_object: src.list_object.try_into().ok()?,
            dict_object: src.dict_object.try_into().ok()?,
            float_object: src.float_object.try_into().ok()?,
            long_object: src.long_object.try_into().ok()?,
            bytes_object: src.bytes_object.try_into().ok()?,
            unicode_object: src.unicode_object.try_into().ok()?,
            gc: src.gc.try_into().ok()?,
            $($optional: Some(src.$optional.try_into().ok()?),)*
            $($absent: None,)*
        })
    }};
}

mod canonical;
mod common;
pub mod v312;
mod v313;
mod v314;
mod v315;

#[cfg(test)]
pub(crate) use canonical::ErrStackItemOffsets;
pub(crate) use canonical::{
    BytesObjectOffsets, CodeObjectOffsets, GCOffsets, InterpreterFrameOffsets, PyVersion,
    PY_TAG_BITS,
};
pub use canonical::{
    InterpreterStateOffsets, PyDebugOffsets, RemoteStructSize, RuntimeStateOffsets,
    ThreadStateOffsets,
};
pub use common::{
    FRAME_OWNED_BY_FRAME_OBJECT, FRAME_OWNED_BY_GENERATOR, FRAME_OWNED_BY_INTERPRETER,
    FRAME_OWNED_BY_THREAD, PY_DATA_STACK_CHUNK_SIZE, PY_DEBUG_COOKIE, STACK_CHUNK_DATA_OFFSET,
    STACK_CHUNK_PREVIOUS_OFFSET, STACK_CHUNK_SIZE_OFFSET,
};
pub(crate) use common::{
    PYLONG_BITS_IN_DIGIT, PYLONG_DIGIT_BYTES, PYLONG_NON_SIZE_BITS, PYLONG_SIGN_MASK,
    PYLONG_SIGN_NEGATIVE, PY_CODE_LOCATION_INFO_LONG, PY_CODE_LOCATION_INFO_NONE,
    PY_CODE_LOCATION_INFO_NO_COLUMNS, PY_CODE_LOCATION_INFO_ONE_LINE0,
    PY_CODE_LOCATION_INFO_ONE_LINE1, PY_CODE_LOCATION_INFO_ONE_LINE2, PY_TPFLAGS_BYTES_SUBCLASS,
    PY_TPFLAGS_DICT_SUBCLASS, PY_TPFLAGS_HEAPTYPE, PY_TPFLAGS_INLINE_VALUES,
    PY_TPFLAGS_LIST_SUBCLASS, PY_TPFLAGS_LONG_SUBCLASS, PY_TPFLAGS_MANAGED_DICT,
    PY_TPFLAGS_TUPLE_SUBCLASS, PY_TPFLAGS_TYPE_SUBCLASS, PY_TPFLAGS_UNICODE_SUBCLASS,
};
pub use v312::PY312_DEBUG_OFFSETS_OFFSET;

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub mod test_support {
    use super::*;

    fn wire_offsets() -> v315::PyDebugOffsets315 {
        let mut wire = v315::PyDebugOffsets315 {
            cookie: *PY_DEBUG_COOKIE,
            version: (3 << 24) | (15 << 16) | 0xF0,
            ..Default::default()
        };
        wire.runtime_state.size = 1;
        wire.interpreter_state.size = crate::constants::INTERP_STATE_BUFFER_SIZE as u64;
        wire.thread_state.size = crate::constants::SIZEOF_THREAD_STATE as u64;
        wire.interpreter_frame.size = crate::constants::SIZEOF_INTERP_FRAME as u64;
        wire.code_object.size = crate::constants::SIZEOF_CODE_OBJ as u64;
        wire.pyobject.size = std::mem::size_of::<usize>() as u64;
        wire.type_object.size = crate::constants::SIZEOF_TYPE_OBJ as u64;
        wire.heap_type_object.size = crate::constants::SIZEOF_TYPE_OBJ as u64;
        wire.tuple_object.size = 64;
        wire.list_object.size = 64;
        wire.set_object.size = 64;
        wire.dict_object.size = 64;
        wire.float_object.size = 64;
        wire.long_object.size = crate::constants::SIZEOF_LONG_OBJ as u64;
        wire.bytes_object.size = crate::constants::SIZEOF_BYTES_OBJ as u64;
        wire.unicode_object.size = crate::constants::SIZEOF_UNICODE_OBJ as u64;
        wire.gc.size = crate::constants::SIZEOF_GC_RUNTIME_STATE as u64;
        wire.gen_object.size = crate::constants::SIZEOF_GEN_OBJ as u64;
        wire
    }

    #[must_use]
    pub fn debug_offsets() -> PyDebugOffsets {
        let wire = wire_offsets();
        wire.to_canonical().expect("valid test debug offsets")
    }

    /// Non-overlapping interpreter/thread identity fields for memory-backed list fixtures.
    #[must_use]
    pub fn interpreter_thread_debug_offsets() -> PyDebugOffsets {
        use chronon_process::StructOffset;
        let mut offsets = debug_offsets();
        offsets.interpreter_state.id = StructOffset::new(8);
        offsets.interpreter_state.threads_head = StructOffset::new(16);
        offsets.interpreter_state.ceval_gil = StructOffset::new(24);
        offsets.thread_state.status = Some(StructOffset::new(8));
        offsets.thread_state.interp = StructOffset::new(16);
        offsets.thread_state.native_thread_id = StructOffset::new(24);
        offsets
    }

    #[must_use]
    pub fn thread_debug_offsets() -> PyDebugOffsets {
        let mut wire = wire_offsets();
        wire.thread_state.next = 8;
        wire.thread_state.native_thread_id = 16;
        wire.thread_state.datastack_chunk = 24;
        wire.thread_state.interp = 32;
        wire.interpreter_frame.previous = 8;
        wire.interpreter_frame.instr_ptr = 16;
        wire.interpreter_frame.owner = 24;
        wire.interpreter_frame.localsplus = 32;
        wire.to_canonical().expect("valid test thread offsets")
    }

    #[must_use]
    pub fn free_threaded_debug_offsets() -> PyDebugOffsets {
        let mut wire = wire_offsets();
        wire.free_threaded = 1;
        wire.code_object.co_tlbc = 16;
        wire.to_canonical()
            .expect("valid free-threaded test debug offsets")
    }
}

use bytemuck::{Pod, Zeroable};

/// Header containing just enough to detect version
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(crate) struct PyDebugOffsetsHeader {
    pub(crate) cookie: [u8; 8],
    pub(crate) version: u64,
}

impl PyDebugOffsetsHeader {
    #[must_use]
    fn validate_cookie(&self) -> bool {
        self.cookie == *PY_DEBUG_COOKIE
    }

    #[must_use]
    fn version(&self) -> PyVersion {
        PyVersion::from_hex(self.version)
    }
}

/// One version-specific `_Py_DebugOffsets` wire layout.
trait WireTable: Pod {
    /// CPython 3.x minor version that uses this layout.
    const MINOR: u32;

    /// Validate the wire table and normalize it to the canonical offsets.
    fn to_canonical(&self) -> Option<PyDebugOffsets>;

    /// Parse this wire table from the start of `data`.
    ///
    /// A layout overrides this only to add its own trace events.
    #[must_use]
    fn parse(data: &[u8]) -> Option<PyDebugOffsets> {
        parse::<Self>(data)
    }
}

/// Parse a `T` wire table from the start of `data`.
fn parse<T: WireTable>(data: &[u8]) -> Option<PyDebugOffsets> {
    let bytes = data.get(..std::mem::size_of::<T>())?;
    bytemuck::pod_read_unaligned::<T>(bytes).to_canonical()
}

/// Size and parser of one supported wire layout.
struct WireLayout {
    minor: u32,
    size: usize,
    parse: fn(&[u8]) -> Option<PyDebugOffsets>,
}

impl WireLayout {
    const fn of<T: WireTable>() -> Self {
        Self {
            minor: T::MINOR,
            size: std::mem::size_of::<T>(),
            parse: T::parse,
        }
    }
}

static WIRE_LAYOUTS: [WireLayout; 4] = [
    WireLayout::of::<v312::PyDebugOffsets312>(),
    WireLayout::of::<v313::PyDebugOffsets313>(),
    WireLayout::of::<v314::PyDebugOffsets314>(),
    WireLayout::of::<v315::PyDebugOffsets315>(),
];

fn wire_layout(version: PyVersion) -> Option<&'static WireLayout> {
    if version.major() != 3 {
        return None;
    }
    WIRE_LAYOUTS
        .iter()
        .find(|layout| layout.minor == version.minor())
}

/// Parse a standard debug-offset table, dispatching on its own header.
///
/// The header is checked again because it comes from a separate read of the
/// target's memory.
fn parse_debug_offsets(data: &[u8]) -> Option<PyDebugOffsets> {
    let Some(header) = data.get(..std::mem::size_of::<PyDebugOffsetsHeader>()) else {
        tracing::trace!(
            data_len = data.len(),
            required = std::mem::size_of::<PyDebugOffsetsHeader>(),
            "Data too small for debug offsets header"
        );
        return None;
    };
    let header: PyDebugOffsetsHeader = bytemuck::pod_read_unaligned(header);
    let version = header.version();
    tracing::trace!(
        cookie = %format!("{:02x?}", header.cookie),
        cookie_str = %String::from_utf8_lossy(&header.cookie),
        version_raw = %format!("0x{:016x}", header.version),
        major = version.major(),
        minor = version.minor(),
        cookie_valid = header.validate_cookie(),
        "parse_debug_offsets: parsed header"
    );
    if !header.validate_cookie() || version.major() != 3 {
        return None;
    }
    tracing::trace!(
        major = version.major(),
        minor = version.minor(),
        data_len = data.len(),
        "parse_debug_offsets: dispatching to version-specific parser for {}.{}",
        version.major(),
        version.minor()
    );
    let layout = wire_layout(version)?;
    // A 3.12 table only exists in the patched fork, which never places it at
    // offset zero.
    if layout.minor == 12 {
        return None;
    }
    (layout.parse)(data)
}

/// Whether a debug-offset wire layout exists for `version`.
#[cfg(target_os = "linux")]
#[must_use]
pub(crate) fn is_supported_version(version: PyVersion) -> bool {
    wire_layout(version).is_some()
}

#[cfg(test)]
fn test_wire_offsets() -> v315::PyDebugOffsets315 {
    let mut wire = v315::PyDebugOffsets315 {
        cookie: *PY_DEBUG_COOKIE,
        version: (3 << 24) | (15 << 16) | 0xF0,
        ..Default::default()
    };
    wire.runtime_state.size = 1;
    wire.interpreter_state.size = 1;
    wire.thread_state.size = 1;
    wire.interpreter_frame.size = 1;
    wire.code_object.size = 1;
    wire.pyobject.size = 1;
    wire.type_object.size = 1;
    wire.heap_type_object.size = 1;
    wire.tuple_object.size = 1;
    wire.list_object.size = 1;
    wire.set_object.size = 1;
    wire.dict_object.size = 1;
    wire.float_object.size = 1;
    wire.long_object.size = 1;
    wire.bytes_object.size = 1;
    wire.unicode_object.size = 1;
    wire.gc.size = 1;
    wire.gen_object.size = 1;
    wire
}

#[cfg(test)]
pub(crate) fn test_offsets() -> PyDebugOffsets {
    test_wire_offsets()
        .to_canonical()
        .expect("valid test debug offsets")
}

/// Validates that all debug offset sizes fit within our fixed buffer sizes.
///
/// Call this once after parsing debug offsets to catch size mismatches early.
/// This ensures we don't blindly trust hardcoded SIZEOF_* constants and fail
/// with a clear error if the Python runtime has larger structures than expected.
///
/// # Errors
/// Returns a `BufferSizeError` if any Python object size exceeds its corresponding buffer constant.
pub fn validate_buffer_sizes(offsets: &PyDebugOffsets) -> Result<(), BufferSizeError> {
    use crate::constants::{
        SIZEOF_BYTES_OBJ, SIZEOF_CODE_OBJ, SIZEOF_GC_RUNTIME_STATE, SIZEOF_GEN_OBJ,
        SIZEOF_INTERP_FRAME, SIZEOF_LONG_OBJ, SIZEOF_THREAD_STATE, SIZEOF_TYPE_OBJ,
        SIZEOF_UNICODE_OBJ,
    };

    let checks = [
        (
            "thread_state",
            Some(offsets.thread_state.size),
            SIZEOF_THREAD_STATE,
        ),
        (
            "interpreter_frame",
            Some(offsets.interpreter_frame.size),
            SIZEOF_INTERP_FRAME,
        ),
        (
            "code_object",
            Some(offsets.code_object.size),
            SIZEOF_CODE_OBJ,
        ),
        (
            "unicode_object",
            Some(offsets.unicode_object.size),
            SIZEOF_UNICODE_OBJ,
        ),
        (
            "bytes_object",
            Some(offsets.bytes_object.size),
            SIZEOF_BYTES_OBJ,
        ),
        (
            "long_object",
            Some(offsets.long_object.size),
            SIZEOF_LONG_OBJ,
        ),
        ("gc_state", Some(offsets.gc.size), SIZEOF_GC_RUNTIME_STATE),
        (
            "gen_object",
            offsets.gen_object.map(|offsets| offsets.size),
            SIZEOF_GEN_OBJ,
        ),
        (
            "type_object",
            Some(offsets.type_object.size),
            SIZEOF_TYPE_OBJ,
        ),
    ];

    for (name, actual, buffer) in checks {
        let Some(actual) = actual else {
            continue;
        };
        let actual = actual.as_usize();
        if actual > buffer {
            return Err(BufferSizeError {
                object_name: name.to_string(),
                actual_size: actual,
                buffer_size: buffer,
            });
        }
    }

    tracing::trace!(
        name: "Debug offsets parsed",
        "Buffer size validation passed for Python {}.{}",
        offsets.major_version(),
        offsets.minor_version()
    );

    Ok(())
}

/// Where the `b"xdebugpy"` cookie (and the debug-offset table) was found inside
/// `_PyRuntime`.
#[derive(Debug)]
pub enum CookieVariant {
    /// Standard CPython 3.13+ layout with the table at offset zero.
    Standard,
    /// Patched CPython 3.12 layout with the table after `_PyRuntimeState`.
    Patched312Fork,
}

/// Why [`probe_debug_offsets`] could not produce a debug-offset table.
#[derive(Debug, thiserror::Error)]
pub enum DebugOffsetsError {
    /// No valid `xdebugpy` cookie at either layout: not a runtime candidate.
    #[error("no valid CPython debug-offset cookie found")]
    NoCookie,

    /// Cookie present, but this CPython version's layout is unsupported. Lets a
    /// caller report a precise "found Python, unsupported layout".
    #[error("unsupported CPython {major}.{minor} debug-offset layout")]
    UnsupportedVersion { major: u32, minor: u32 },

    /// Cookie present and version supported, but the table bytes didn't parse
    /// (torn/corrupt image).
    #[error("unparseable CPython {major}.{minor} debug-offset table")]
    Unparseable { major: u32, minor: u32 },

    /// A memory read or candidate-address calculation failed.
    /// The source keeps the `.with_context` cause chain when one is available.
    #[error("failed to read CPython debug offsets")]
    Read(#[source] crate::Error),
}

/// Read and parse the CPython debug-offset table at a candidate `_PyRuntime`
/// address.
pub fn probe_debug_offsets<P: chronon_process::ProcessMemory>(
    process: &P,
    runtime_start_address: chronon_process::RemoteAddress,
) -> std::result::Result<(PyDebugOffsets, CookieVariant), DebugOffsetsError> {
    use crate::ErrorContext;

    // Standard 3.13+ layout: `_Py_DebugOffsets` (cookie + version) sits at
    // offset 0, so one header read both proves the cookie and gives the version.
    let header_size = std::mem::size_of::<PyDebugOffsetsHeader>();
    let header_data = process
        .read_memory(runtime_start_address, header_size)
        .with_context(|| {
            format!(
                "while reading the Python debug-offset header from PyRuntime at 0x{:x}",
                runtime_start_address.as_usize()
            )
        })
        .map_err(DebugOffsetsError::Read)?;
    let header: &PyDebugOffsetsHeader = bytemuck::from_bytes(&header_data);

    if header.validate_cookie() {
        let version = header.version();
        let (major, minor) = (version.major(), version.minor());
        let Some(layout) = wire_layout(version) else {
            return Err(DebugOffsetsError::UnsupportedVersion { major, minor });
        };
        let data = process
            .read_memory(runtime_start_address, layout.size)
            .with_context(|| {
                format!(
                    "while reading the full CPython {major}.{minor} debug-offset table from PyRuntime at 0x{:x}",
                    runtime_start_address.as_usize()
                )
            })
            .map_err(DebugOffsetsError::Read)?;
        let offsets =
            parse_debug_offsets(&data).ok_or(DebugOffsetsError::Unparseable { major, minor })?;
        return Ok((offsets, CookieVariant::Standard));
    }

    // Patched 3.12 fork: cookie + debug-offset table live at
    // `PY312_DEBUG_OFFSETS_OFFSET` into `_PyRuntime`.
    let adjusted_address = runtime_start_address
        .checked_add(PY312_DEBUG_OFFSETS_OFFSET)
        .ok_or_else(|| {
            DebugOffsetsError::Read(crate::Error::InvalidData(
                "patched debug-offset address overflow".to_string(),
            ))
        })?;
    let data = process
        .read_memory(
            adjusted_address,
            std::mem::size_of::<v312::PyDebugOffsets312>(),
        )
        .with_context(|| {
            format!(
                "while checking for Chronon's patched CPython 3.12 debug-offset table at 0x{:x}",
                adjusted_address.as_usize()
            )
        })
        .map_err(DebugOffsetsError::Read)?;
    let offsets = parse::<v312::PyDebugOffsets312>(&data).ok_or(DebugOffsetsError::NoCookie)?;
    Ok((offsets, CookieVariant::Patched312Fork))
}

/// Error returned when a Python object size exceeds our buffer size.
#[derive(Debug, thiserror::Error)]
#[error(
    "Python {object_name} size ({actual_size} bytes) exceeds buffer size ({buffer_size} bytes)"
)]
pub struct BufferSizeError {
    object_name: String,
    actual_size: usize,
    buffer_size: usize,
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
