//! Debug Offsets - Rust port of `Include/internal/pycore_debug_offsets.h`
//!
//! This module provides the debug offset structures that allow out-of-process
//! profilers to locate Python runtime data structures.
//!
//! Version-specific layouts are handled by separate submodules, with all
//! versions being converted to the canonical format for uniform handling.

/// Validates one raw debug-offset field and converts it to its stored type.
trait FromWireField {
    /// Return `None` when the wire value cannot represent this field type.
    fn from_wire(value: u64) -> Option<Self>
    where
        Self: Sized;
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

macro_rules! wire_offset_group {
    (
        $(#[$meta:meta])*
        $visibility:vis struct $name:ident { $($field:ident),* $(,)? }
    ) => {
        $(#[$meta])*
        #[repr(C)]
        #[derive(Clone, Copy, Default, bytemuck::Pod, bytemuck::Zeroable)]
        $visibility struct $name {
            $(pub(super) $field: u64,)*
        }
    };
}

// Conversion modes preserve wire order. `store` validates and retains a field;
// `validate` and `validate_size` validate then drop it; `ignore` only consumes
// its wire position. Optional stored offsets map zero to `None`.
macro_rules! wire_offsets {
    (
        $(#[$meta:meta])*
        $visibility:vis struct $wire:ident -> $canonical:ident {
            fields { $($field:ident : $mode:ident),* $(,)? }
            missing { $($missing:ident),* $(,)? }
        }
    ) => {
        $(#[$meta])*
        #[repr(C)]
        #[derive(Clone, Copy, Default, bytemuck::Pod, bytemuck::Zeroable)]
        $visibility struct $wire {
            $(pub(super) $field: u64,)*
        }

        impl TryFrom<$wire> for $canonical {
            type Error = ();

            fn try_from(src: $wire) -> Result<Self, Self::Error> {
                wire_offsets!(@convert src [] [] [] [$($missing),*]; $($field : $mode),*)
            }
        }
    };
    (@convert $src:ident [$($stored:ident),*] [$($validated:ident),*]
        [$($validated_size:ident),*] [$($missing:ident),*];
    ) => {{
        $(let _ = chronon_process::StructOffset::try_new($src.$validated).ok_or(())?;)*
        $(let _ = $crate::offsets::RemoteStructSize::from_wire($src.$validated_size).ok_or(())?;)*
        Ok(Self {
            $($stored: $crate::offsets::FromWireField::from_wire($src.$stored).ok_or(())?,)*
            $($missing: None,)*
        })
    }};
    (@convert $src:ident [$($stored:ident),*] [$($validated:ident),*]
        [$($validated_size:ident),*] [$($missing:ident),*];
        $field:ident : store $(, $($rest:tt)*)?
    ) => {
        wire_offsets!(@convert $src [$($stored,)* $field] [$($validated),*]
            [$($validated_size),*] [$($missing),*]; $($($rest)*)?)
    };
    (@convert $src:ident [$($stored:ident),*] [$($validated:ident),*]
        [$($validated_size:ident),*] [$($missing:ident),*];
        $field:ident : validate $(, $($rest:tt)*)?
    ) => {
        wire_offsets!(@convert $src [$($stored),*] [$($validated,)* $field]
            [$($validated_size),*] [$($missing),*]; $($($rest)*)?)
    };
    (@convert $src:ident [$($stored:ident),*] [$($validated:ident),*]
        [$($validated_size:ident),*] [$($missing:ident),*];
        $field:ident : validate_size $(, $($rest:tt)*)?
    ) => {
        wire_offsets!(@convert $src [$($stored),*] [$($validated),*]
            [$($validated_size,)* $field] [$($missing),*]; $($($rest)*)?)
    };
    (@convert $src:ident [$($stored:ident),*] [$($validated:ident),*]
        [$($validated_size:ident),*] [$($missing:ident),*];
        $field:ident : ignore $(, $($rest:tt)*)?
    ) => {
        wire_offsets!(@convert $src [$($stored),*] [$($validated),*]
            [$($validated_size),*] [$($missing),*]; $($($rest)*)?)
    };
    (
        $(#[$meta:meta])*
        $visibility:vis struct $wire:ident -> $canonical:ident {
            present { $($present:ident),* $(,)? }
            $(ignored { $($ignored:ident),* $(,)? })?
            missing { $($missing:ident),* $(,)? }
        }
    ) => {
        $(#[$meta])*
        #[repr(C)]
        #[derive(Clone, Copy, Default, bytemuck::Pod, bytemuck::Zeroable)]
        $visibility struct $wire {
            $(pub(super) $present: u64,)*
            $($(pub(super) $ignored: u64,)*)?
        }

        impl TryFrom<$wire> for $canonical {
            type Error = ();

            fn try_from(src: $wire) -> Result<Self, Self::Error> {
                Ok(Self {
                    $($present: $crate::offsets::FromWireField::from_wire(src.$present).ok_or(())?,)*
                    $($missing: None,)*
                })
            }
        }
    };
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
    BytesObjectOffsets, CodeObjectOffsets, GCOffsets, InterpreterFrameOffsets, PY_TAG_BITS,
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
        v315::convert_to_canonical(&wire).expect("valid test debug offsets")
    }

    #[must_use]
    pub fn free_threaded_debug_offsets() -> PyDebugOffsets {
        let mut wire = wire_offsets();
        wire.free_threaded = 1;
        wire.code_object.co_tlbc = 16;
        v315::convert_to_canonical(&wire).expect("valid free-threaded test debug offsets")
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
    fn major_version(&self) -> u32 {
        ((self.version >> 24) & 0xFF) as u32
    }

    #[must_use]
    fn minor_version(&self) -> u32 {
        ((self.version >> 16) & 0xFF) as u32
    }
}

/// Parse debug offsets from raw bytes, handling version differences.
///
/// This function reads the version first, then uses the appropriate
/// struct layout for that version, converting to the canonical format.
#[must_use]
fn parse_debug_offsets(data: &[u8]) -> Option<PyDebugOffsets> {
    if data.len() < std::mem::size_of::<PyDebugOffsetsHeader>() {
        tracing::trace!(
            data_len = data.len(),
            required = std::mem::size_of::<PyDebugOffsetsHeader>(),
            "Data too small for debug offsets header"
        );
        return None;
    }

    let header: &PyDebugOffsetsHeader =
        bytemuck::from_bytes(&data[..std::mem::size_of::<PyDebugOffsetsHeader>()]);
    tracing::trace!(
        cookie = %format!("{:02x?}", header.cookie),
        cookie_str = %String::from_utf8_lossy(&header.cookie),
        version_raw = %format!("0x{:016x}", header.version),
        major = header.major_version(),
        minor = header.minor_version(),
        cookie_valid = header.validate_cookie(),
        "parse_debug_offsets: parsed header"
    );
    if !header.validate_cookie() {
        return None;
    }

    let major = header.major_version();
    let minor = header.minor_version();
    if major != 3 {
        return None;
    }

    tracing::trace!(
        major = major,
        minor = minor,
        data_len = data.len(),
        "parse_debug_offsets: dispatching to version-specific parser for {}.{}",
        major,
        minor
    );

    match minor {
        13 => v313::parse(data),
        14 => v314::parse(data),
        15 => v315::parse(data),
        _ => None,
    }
}

/// Get the expected debug offsets size for a given Python version.
#[must_use]
pub(crate) fn debug_offsets_size_for_version(major: u32, minor: u32) -> Option<usize> {
    if major != 3 {
        return None;
    }

    Some(match minor {
        12 => std::mem::size_of::<v312::PyDebugOffsets312>(),
        13 => std::mem::size_of::<v313::PyDebugOffsets313>(),
        14 => std::mem::size_of::<v314::PyDebugOffsets314>(),
        15 => std::mem::size_of::<v315::PyDebugOffsets315>(),
        _ => return None,
    })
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
    v315::convert_to_canonical(&test_wire_offsets()).expect("valid test debug offsets")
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
        let major = header.major_version();
        let minor = header.minor_version();
        let Some(full_size) = debug_offsets_size_for_version(major, minor) else {
            return Err(DebugOffsetsError::UnsupportedVersion { major, minor });
        };
        let data = process
            .read_memory(runtime_start_address, full_size)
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
    let offsets = v312::parse(&data).ok_or(DebugOffsetsError::NoCookie)?;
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
