//! Debug Offsets - Rust port of `Include/internal/pycore_debug_offsets.h`
//!
//! This module provides the debug offset structures that allow out-of-process
//! profilers to locate Python runtime data structures.
//!
//! Version-specific layouts are handled by separate submodules, with all
//! versions being converted to the canonical format for uniform handling.

trait FromWireField {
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
    Standard,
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

    /// A memory read failed (permission, evicted/torn mapping). Carries the
    /// underlying error and its `.with_context` cause chain.
    #[error("failed to read CPython debug offsets")]
    Read(#[source] chronon_process::Error),
}

/// Read and parse the CPython debug-offset table at a candidate `_PyRuntime`
/// address.
pub fn probe_debug_offsets<P: chronon_process::ProcessMemory>(
    process: &P,
    runtime_start_address: chronon_process::RemoteAddress,
) -> std::result::Result<(PyDebugOffsets, CookieVariant), DebugOffsetsError> {
    use chronon_process::ErrorContext;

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
            DebugOffsetsError::Read(chronon_process::Error::InvalidData(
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
mod tests {
    use super::*;

    fn size(value: usize) -> RemoteStructSize {
        RemoteStructSize::try_new(value).expect("nonzero test size")
    }

    fn wire_offsets_313() -> v313::PyDebugOffsets313 {
        let mut wire = v313::PyDebugOffsets313::default();
        wire.runtime_state.size = 1;
        wire.interpreter_state.size = 1;
        wire.thread_state.size = 1;
        wire.interpreter_frame.size = 1;
        wire.code_object.size = 1;
        wire.pyobject.size = 1;
        wire.type_object.size = 1;
        wire.tuple_object.size = 1;
        wire.list_object.size = 1;
        wire.dict_object.size = 1;
        wire.float_object.size = 1;
        wire.long_object.size = 1;
        wire.bytes_object.size = 1;
        wire.unicode_object.size = 1;
        wire.gc.size = 1;
        wire
    }

    #[cfg(target_os = "linux")]
    fn wire_offsets_312() -> v312::PyDebugOffsets312 {
        let mut wire = v312::PyDebugOffsets312::default();
        wire.runtime_state.size = 1;
        wire.interpreter_state.size = 1;
        wire.thread_state.size = 1;
        wire.interpreter_frame.size = 1;
        wire.code_object.size = 1;
        wire.pyobject.size = 1;
        wire.type_object.size = 1;
        wire.tuple_object.size = 1;
        wire.list_object.size = 1;
        wire.dict_object.size = 1;
        wire.float_object.size = 1;
        wire.long_object.size = 1;
        wire.bytes_object.size = 1;
        wire.unicode_object.size = 1;
        wire.gc.size = 1;
        wire.gen_object.size = 1;
        wire
    }

    /// Create a test `PyDebugOffsets` with configurable sizes.
    fn make_test_offsets() -> PyDebugOffsets {
        let mut offsets = test_offsets();

        // Set sizes that are well within our buffer limits
        offsets.thread_state.size = size(256);
        offsets.interpreter_frame.size = size(64);
        offsets.code_object.size = size(200);
        offsets.unicode_object.size = size(56);
        offsets.bytes_object.size = size(48);
        offsets.long_object.size = size(32);
        offsets.gc.size = size(128);
        offsets.gen_object.as_mut().expect("test gen offsets").size = size(128);
        offsets.type_object.size = size(256);

        offsets
    }

    #[test]
    fn test_validate_buffer_sizes_passes_for_valid_sizes() {
        let offsets = make_test_offsets();
        assert!(validate_buffer_sizes(&offsets).is_ok());
    }

    #[test]
    fn test_validate_buffer_sizes_fails_for_oversized_thread_state() {
        let mut offsets = make_test_offsets();
        offsets.thread_state.size = size(2048);

        let result = validate_buffer_sizes(&offsets);
        assert!(result.is_err());

        let err = result.unwrap_err();
        assert_eq!(err.object_name, "thread_state");
        assert_eq!(err.actual_size, 2048);
        assert!(err.to_string().contains("thread_state"));
        assert!(err.to_string().contains("1024 bytes"));
    }

    #[test]
    fn test_validate_buffer_sizes_fails_for_oversized_code_object() {
        let mut offsets = make_test_offsets();
        offsets.code_object.size = size(512);

        let result = validate_buffer_sizes(&offsets);
        assert!(result.is_err());

        let err = result.unwrap_err();
        assert_eq!(err.object_name, "code_object");
    }

    #[test]
    fn canonical_conversion_rejects_zero_required_size() {
        let wire = v315::PyDebugOffsets315 {
            cookie: *PY_DEBUG_COOKIE,
            version: (3 << 24) | (15 << 16) | 0xF0,
            ..Default::default()
        };
        assert!(v315::convert_to_canonical(&wire).is_none());
    }

    #[test]
    fn canonical_conversion_rejects_zero_validate_only_size() {
        let mut wire = test_wire_offsets();
        wire.heap_type_object.size = 0;
        assert!(v315::convert_to_canonical(&wire).is_none());
    }

    #[test]
    fn canonical_conversion_accepts_zero_removed_optional_offsets() {
        let mut wire = test_wire_offsets();
        wire.interpreter_state.imports_modules = 0;
        wire.interpreter_state.gil_runtime_state_enabled = 0;
        wire.gc.generation_stats_size = 0;
        wire.gc.generation_stats = 0;
        assert!(v315::convert_to_canonical(&wire).is_some());

        let mut wire = wire_offsets_313();
        wire.interpreter_state.imports_modules = 0;
        wire.interpreter_state.gil_runtime_state_enabled = 0;
        assert!(v313::convert_to_canonical(&wire).is_some());
    }

    #[test]
    fn test_validate_buffer_sizes_at_exact_limit() {
        use crate::constants::*;

        let mut offsets = make_test_offsets();
        // Set sizes exactly at buffer limits - should pass
        offsets.thread_state.size = size(SIZEOF_THREAD_STATE);
        offsets.interpreter_frame.size = size(SIZEOF_INTERP_FRAME);
        offsets.code_object.size = size(SIZEOF_CODE_OBJ);

        assert!(validate_buffer_sizes(&offsets).is_ok());
    }

    #[test]
    fn test_buffer_size_error_display() {
        let err = BufferSizeError {
            object_name: "test_object".to_string(),
            actual_size: 100,
            buffer_size: 50,
        };

        let msg = err.to_string();
        assert!(msg.contains("test_object"));
        assert!(msg.contains("100 bytes"));
        assert!(msg.contains("50 bytes"));
    }

    #[test]
    fn test_debug_offsets_size_for_version_uses_versioned_wire_layouts() {
        assert_eq!(
            debug_offsets_size_for_version(3, 15).unwrap(),
            std::mem::size_of::<v315::PyDebugOffsets315>()
        );
        assert_eq!(debug_offsets_size_for_version(3, 16), None);
        assert_eq!(debug_offsets_size_for_version(3, 17), None);
        assert_eq!(debug_offsets_size_for_version(4, 15), None);
    }

    #[test]
    fn canonical_offsets_normalize_wire_zero_sentinels() {
        assert_eq!(std::mem::size_of::<v313::PyDebugOffsets313>(), 584);
        assert_eq!(std::mem::size_of::<v314::PyDebugOffsets314>(), 760);
        assert_eq!(std::mem::size_of::<v315::PyDebugOffsets315>(), 888);

        let mut raw313 = wire_offsets_313();
        raw313.interpreter_state.threads_head = 0x100;
        let offsets313 = v313::convert_to_canonical(&raw313).expect("valid 3.13 offsets");
        assert_eq!(
            offsets313.interpreter_state.threads_main,
            Some(chronon_process::StructOffset::new(0x108))
        );
        assert!(offsets313.thread_state.base_frame.is_none());
        assert!(offsets313.interpreter_frame.stackpointer.is_none());
        assert!(offsets313.code_object.co_tlbc.is_none());
        assert!(offsets313.gc.frame.is_none());
        assert!(offsets313.err_stackitem.is_none());
        assert!(offsets313.set_object.is_none());

        let mut raw315 = test_wire_offsets();
        let offsets315 = v315::convert_to_canonical(&raw315).expect("valid 3.15 offsets");
        assert!(offsets315.thread_state.base_frame.is_none());
        assert!(offsets315.thread_state.last_profiled_frame_seq.is_none());
        assert!(offsets315.interpreter_frame.stackpointer.is_none());
        assert!(offsets315.interpreter_frame.tlbc_index.is_none());
        assert!(offsets315.code_object.co_tlbc.is_none());
        assert!(offsets315.type_object.tp_basicsize.is_none());
        assert!(offsets315.err_stackitem.is_some());
        assert!(offsets315.set_object.is_some());

        raw315.thread_state.base_frame = 8;
        raw315.thread_state.last_profiled_frame_seq = 12;
        raw315.interpreter_frame.stackpointer = 16;
        raw315.interpreter_frame.tlbc_index = 24;
        raw315.code_object.co_tlbc = 32;
        let offsets315 = v315::convert_to_canonical(&raw315).expect("valid 3.15 offsets");
        assert_eq!(
            offsets315.thread_state.base_frame,
            Some(chronon_process::StructOffset::new(8))
        );
        assert_eq!(
            offsets315.thread_state.last_profiled_frame_seq,
            Some(chronon_process::StructOffset::new(12))
        );
        assert_eq!(
            offsets315.interpreter_frame.stackpointer,
            Some(chronon_process::StructOffset::new(16))
        );
        assert_eq!(
            offsets315.interpreter_frame.tlbc_index,
            Some(chronon_process::StructOffset::new(24))
        );
        assert_eq!(
            offsets315.code_object.co_tlbc,
            Some(chronon_process::StructOffset::new(32))
        );
    }

    #[test]
    fn parse_debug_offsets_rejects_non_cpython_3_major_version() {
        let raw = v315::PyDebugOffsets315 {
            cookie: *PY_DEBUG_COOKIE,
            version: (4 << 24) | (15 << 16) | 0xF0,
            ..v315::PyDebugOffsets315::default()
        };

        assert!(parse_debug_offsets(bytemuck::bytes_of(&raw)).is_none());
    }

    #[test]
    fn parse_debug_offsets_rejects_python_316() {
        let header = PyDebugOffsetsHeader {
            cookie: *PY_DEBUG_COOKIE,
            version: (3 << 24) | (16 << 16),
        };

        assert!(parse_debug_offsets(bytemuck::bytes_of(&header)).is_none());
    }

    #[test]
    fn parse_debug_offsets_keeps_315_tail_groups_aligned() {
        assert_eq!(
            std::mem::offset_of!(v315::ThreadStateOffsets315, last_profiled_frame_seq),
            std::mem::offset_of!(v315::ThreadStateOffsets315, last_profiled_frame)
                + std::mem::size_of::<u64>()
        );
        assert_eq!(
            std::mem::offset_of!(v315::ThreadStateOffsets315, thread_id),
            std::mem::offset_of!(v315::ThreadStateOffsets315, last_profiled_frame_seq)
                + std::mem::size_of::<u64>()
        );
        assert_eq!(
            std::mem::offset_of!(v315::PyDebugOffsets315, tuple_object),
            std::mem::offset_of!(v315::PyDebugOffsets315, heap_type_object)
                + std::mem::size_of::<v315::HeapTypeObjectOffsets315>()
        );
        assert_eq!(
            std::mem::offset_of!(v315::PyDebugOffsets315, gc),
            std::mem::offset_of!(v315::PyDebugOffsets315, unicode_object)
                + std::mem::size_of::<v315::UnicodeObjectOffsets315>()
        );

        const TYPE_BASICSIZE_SENTINEL: u64 = 0x3160_0001;
        const TYPE_DICTOFFSET_SENTINEL: u64 = 0x3160_0002;
        const HEAP_CACHED_KEYS_SENTINEL: u64 = 0x3160_0003;
        const TUPLE_SIZE_SENTINEL: u64 = 0x3160_0004;
        const UNICODE_COMPACT_SIZE_SENTINEL: u64 = 0x3160_0005;
        const GC_SIZE_SENTINEL: u64 = 0x3160_0006;

        let mut raw = test_wire_offsets();
        raw.version = (3 << 24) | (15 << 16) | 0xB1;

        raw.type_object.tp_basicsize = TYPE_BASICSIZE_SENTINEL;
        raw.type_object.tp_dictoffset = TYPE_DICTOFFSET_SENTINEL;
        raw.heap_type_object.ht_cached_keys = HEAP_CACHED_KEYS_SENTINEL;
        raw.tuple_object.size = TUPLE_SIZE_SENTINEL;
        raw.unicode_object.compactunicodeobject_size = UNICODE_COMPACT_SIZE_SENTINEL;
        raw.gc.size = GC_SIZE_SENTINEL;

        let parsed = parse_debug_offsets(bytemuck::bytes_of(&raw)).unwrap();

        assert_eq!(
            parsed.type_object.tp_basicsize,
            chronon_process::StructOffset::try_new(raw.type_object.tp_basicsize)
        );
        assert_eq!(
            parsed.type_object.tp_dictoffset,
            chronon_process::StructOffset::try_new(raw.type_object.tp_dictoffset)
        );
        assert_eq!(
            parsed
                .heap_type_object
                .map(|offsets| offsets.ht_cached_keys),
            chronon_process::StructOffset::try_new(raw.heap_type_object.ht_cached_keys)
        );
        assert_eq!(
            parsed.tuple_object.size.as_usize(),
            raw.tuple_object.size as usize
        );
        assert_eq!(parsed.gc.size.as_usize(), raw.gc.size as usize);
        assert_ne!(
            parsed.gc.size.as_usize(),
            raw.unicode_object.compactunicodeobject_size as usize
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn patched_312_tail_exports_code_object_generation() {
        assert_eq!(std::mem::size_of::<v312::PyDebugOffsets312>(), 768);

        let mut raw = wire_offsets_312();
        raw.cookie[..PY_DEBUG_COOKIE.len()].copy_from_slice(PY_DEBUG_COOKIE);
        raw.version = py_version_hex(3, 12);
        raw.extra.code_object_generation = 0x140;

        let parsed = v312::convert_to_canonical(&raw).expect("valid patched 3.12 offsets");
        assert_eq!(
            parsed.interpreter_state.code_object_generation,
            Some(chronon_process::StructOffset::new(0x140))
        );

        let mock = chronon_test_support::MockProcess::new(1);
        let interpreter = crate::InterpreterStateAddr::new(0x1_000);
        mock.set_value(interpreter.as_usize() + 0x140, 73_u64);
        assert_eq!(
            v312::read_code_object_generation(&mock, interpreter, &parsed)
                .expect("read extended generation"),
            73
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn patched_312_tail_exports_last_profiled_frame_sequence() {
        let mut raw = wire_offsets_312();
        raw.cookie[..PY_DEBUG_COOKIE.len()].copy_from_slice(PY_DEBUG_COOKIE);
        raw.version = py_version_hex(3, 12);
        raw.extra.last_profiled_frame_seq = 0x138;

        let parsed = v312::convert_to_canonical(&raw).expect("valid patched 3.12 offsets");
        assert_eq!(
            parsed.thread_state.last_profiled_frame_seq,
            Some(chronon_process::StructOffset::new(0x138))
        );
    }

    /// Pack a `PY_VERSION_HEX` with just major/minor (bits 24..32 / 16..24).
    #[cfg(target_os = "linux")]
    fn py_version_hex(major: u32, minor: u32) -> u64 {
        (u64::from(major) << 24) | (u64::from(minor) << 16)
    }

    /// Lay out a valid standard 3.13 debug-offset table at `base`, with
    /// `interpreters_head` pointing to `head_value`.
    #[cfg(target_os = "linux")]
    fn setup_std_runtime(
        mock: &chronon_test_support::MockProcess,
        base: usize,
        interpreters_head_off: u64,
        head_value: usize,
    ) {
        let mut offsets = wire_offsets_313();
        offsets.cookie = *PY_DEBUG_COOKIE;
        offsets.version = py_version_hex(3, 13);
        offsets.runtime_state.interpreters_head = interpreters_head_off;
        mock.set_memory(base, bytemuck::bytes_of(&offsets));
        mock.set_memory(
            base + interpreters_head_off as usize,
            &head_value.to_ne_bytes(),
        );
    }

    /// Lay out a valid patched-3.12-fork table at `base + PY312_DEBUG_OFFSETS_OFFSET`.
    #[cfg(target_os = "linux")]
    fn setup_patched_312_runtime(
        mock: &chronon_test_support::MockProcess,
        base: usize,
        interpreters_head_off: u64,
        head_value: usize,
    ) {
        // Real patched-3.12 processes map `_PyRuntime` from offset 0 (the
        // `PyRuntimePrefix312`), just without the cookie there — so the standard
        // probe reads it, finds no cookie, and falls through to the 3.12 table.
        let prefix = vec![0u8; PY312_DEBUG_OFFSETS_OFFSET];
        mock.set_memory(base, &prefix);

        let mut offsets = wire_offsets_312();
        offsets.cookie[..PY_DEBUG_COOKIE.len()].copy_from_slice(PY_DEBUG_COOKIE);
        offsets.version = py_version_hex(3, 12);
        offsets.runtime_state.interpreters_head = interpreters_head_off;
        mock.set_memory(
            base + PY312_DEBUG_OFFSETS_OFFSET,
            bytemuck::bytes_of(&offsets),
        );
        mock.set_memory(
            base + interpreters_head_off as usize,
            &head_value.to_ne_bytes(),
        );
    }

    /// Probe `base`, then follow `interpreters_head` — the liveness check the
    /// search loop applies to a parsed candidate.
    #[cfg(target_os = "linux")]
    fn probed_interpreters_head(mock: &chronon_test_support::MockProcess, base: usize) -> u64 {
        use chronon_process::{ProcessMemory, RemoteAddress};
        let addr = RemoteAddress::new(base);
        let (offsets, _) = probe_debug_offsets(mock, addr).expect("offsets should parse");
        mock.read_ptr(
            addr.checked_add(offsets.runtime_state.interpreters_head.as_usize())
                .expect("interpreter head address remains valid"),
        )
        .expect("interpreters_head read should succeed")
        .as_usize() as u64
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn probe_rejects_unmapped() {
        // Bogus address: the header read fails with a non-permission cause, so
        // the search loop skips it rather than aborting.
        use chronon_process::RemoteAddress;
        use chronon_test_support::MockProcess;

        let mock = MockProcess::new(1);
        let err = probe_debug_offsets(&mock, RemoteAddress::new(0xdead_beef)).unwrap_err();
        assert!(matches!(err, DebugOffsetsError::Read(e) if !e.is_permission_denied()));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn probe_rejects_wrong_bytes() {
        // Mapped with enough bytes for both layout reads but no cookie: NoCookie.
        use chronon_process::RemoteAddress;
        use chronon_test_support::MockProcess;

        let mock = MockProcess::new(1);
        let base: usize = 0x7000_0000_0000;
        let region = vec![
            0xAAu8;
            PY312_DEBUG_OFFSETS_OFFSET
                + std::mem::size_of::<v312::PyDebugOffsets312>()
        ];
        mock.set_memory(base, &region);

        let err = probe_debug_offsets(&mock, RemoteAddress::new(base)).unwrap_err();
        assert!(matches!(err, DebugOffsetsError::NoCookie));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn probe_propagates_permission_denied() {
        // EPERM/EACCES is process-wide — surface it as a Read error the caller
        // recognises, not a cookie mismatch.
        use chronon_process::{Error, ProcessMemory, RemoteAddress, Result};

        struct DeniedProcess;
        impl ProcessMemory for DeniedProcess {
            fn read(&self, addr: RemoteAddress, buf: &mut [u8]) -> Result<()> {
                Err(Error::memory_read(
                    addr.as_usize(),
                    buf.len(),
                    std::io::Error::from_raw_os_error(libc::EPERM),
                ))
            }
            fn write(&self, _: RemoteAddress, _: &[u8]) -> Result<()> {
                Err(Error::InvalidData("unexpected write during probe".into()))
            }
            fn pid(&self) -> chronon_process::Pid {
                chronon_process::Pid::from_raw(1)
            }
        }

        let err =
            probe_debug_offsets(&DeniedProcess, RemoteAddress::new(0x7000_0000_0000)).unwrap_err();
        assert!(matches!(&err, DebugOffsetsError::Read(e) if e.is_permission_denied()));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn probe_errors_on_torn_table() {
        // Cookie + version present, but only the header is mapped: the full-table
        // read runs off the end of the region.
        use chronon_process::RemoteAddress;
        use chronon_test_support::MockProcess;

        let mock = MockProcess::new(1);
        let base: usize = 0x7000_0000_0000;
        let header = PyDebugOffsetsHeader {
            cookie: *PY_DEBUG_COOKIE,
            version: py_version_hex(3, 13),
        };
        mock.set_memory(base, bytemuck::bytes_of(&header));

        let err = probe_debug_offsets(&mock, RemoteAddress::new(base)).unwrap_err();
        assert!(matches!(err, DebugOffsetsError::Read(_)));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn probe_reports_unsupported_version() {
        // Valid cookie but a version we have no layout for: distinct from a
        // cookie mismatch so the attach can report the real version.
        use chronon_process::RemoteAddress;
        use chronon_test_support::MockProcess;

        let mock = MockProcess::new(1);
        let base: usize = 0x7000_0000_0000;
        let header = PyDebugOffsetsHeader {
            cookie: *PY_DEBUG_COOKIE,
            version: py_version_hex(3, 11),
        };
        mock.set_memory(base, bytemuck::bytes_of(&header));

        let err = probe_debug_offsets(&mock, RemoteAddress::new(base)).unwrap_err();
        assert!(matches!(
            err,
            DebugOffsetsError::UnsupportedVersion {
                major: 3,
                minor: 11
            }
        ));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn probe_reports_live_interpreter() {
        use chronon_test_support::MockProcess;

        let mock = MockProcess::new(1);
        let base: usize = 0x7000_0000_0000;
        // Head stored clear of the table so it doesn't overlap the field.
        setup_std_runtime(&mock, base, 0x2000, 0x1234_5678);

        assert_eq!(probed_interpreters_head(&mock, base), 0x1234_5678);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn probe_reports_uninitialised_duplicate() {
        // gh-144563 / ctypes-CDLL: cookie present but Py_Initialize never ran, so
        // interpreters_head is NULL — the search loop skips it.
        use chronon_test_support::MockProcess;

        let mock = MockProcess::new(1);
        let base: usize = 0x7000_0000_0000;
        setup_std_runtime(&mock, base, 0x2000, 0);

        assert_eq!(probed_interpreters_head(&mock, base), 0);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn probe_handles_patched_312_fork_live() {
        use chronon_test_support::MockProcess;

        let mock = MockProcess::new(1);
        let base: usize = 0x7000_0000_0000;
        setup_patched_312_runtime(&mock, base, 0x4000, 0xabcd);

        assert_eq!(probed_interpreters_head(&mock, base), 0xabcd);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn probe_handles_patched_312_fork_uninitialised() {
        use chronon_test_support::MockProcess;

        let mock = MockProcess::new(1);
        let base: usize = 0x7000_0000_0000;
        setup_patched_312_runtime(&mock, base, 0x4000, 0);

        assert_eq!(probed_interpreters_head(&mock, base), 0);
    }
}
