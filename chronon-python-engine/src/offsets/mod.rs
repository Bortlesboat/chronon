//! Debug Offsets - Rust port of `Include/internal/pycore_debug_offsets.h`
//!
//! This module provides the debug offset structures that allow out-of-process
//! profilers to locate Python runtime data structures.
//!
//! Version-specific layouts are handled by separate submodules, with all
//! versions being converted to the canonical format for uniform handling.

mod canonical;
mod common;
pub mod v312;
pub mod v313;
pub mod v314;
pub mod v315;

pub use canonical::*;
pub use common::*;
pub use v312::PY312_DEBUG_OFFSETS_OFFSET;

use bytemuck::{Pod, Zeroable};

/// Header containing just enough to detect version
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Pod, Zeroable)]
pub struct PyDebugOffsetsHeader {
    pub cookie: [u8; 8],
    pub version: u64,
}

impl PyDebugOffsetsHeader {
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
}

/// Parse debug offsets from raw bytes, handling version differences.
///
/// This function reads the version first, then uses the appropriate
/// struct layout for that version, converting to the canonical format.
#[must_use]
pub fn parse_debug_offsets(data: &[u8]) -> Option<PyDebugOffsets> {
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
        15 | 16 => v315::parse(data),
        _ => None,
    }
}

/// Parse debug offsets for patched Python 3.12 fork (9-byte cookie at offset 72).
#[must_use]
pub fn parse_debug_offsets_312(data: &[u8]) -> Option<PyDebugOffsets> {
    v312::parse(data)
}

/// Get the expected debug offsets size for a given Python version.
#[must_use]
pub fn debug_offsets_size_for_version(major: u32, minor: u32) -> Option<usize> {
    if major != 3 {
        return None;
    }

    Some(match minor {
        12 => std::mem::size_of::<v312::PyDebugOffsets312>(),
        13 => std::mem::size_of::<v313::PyDebugOffsets313>(),
        14 => std::mem::size_of::<v314::PyDebugOffsets314>(),
        15 | 16 => std::mem::size_of::<v315::PyDebugOffsets315>(),
        _ => return None,
    })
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

    let checks: &[(&str, u64, usize)] = &[
        (
            "thread_state",
            offsets.thread_state.size,
            SIZEOF_THREAD_STATE,
        ),
        (
            "interpreter_frame",
            offsets.interpreter_frame.size,
            SIZEOF_INTERP_FRAME,
        ),
        ("code_object", offsets.code_object.size, SIZEOF_CODE_OBJ),
        (
            "unicode_object",
            offsets.unicode_object.size,
            SIZEOF_UNICODE_OBJ,
        ),
        ("bytes_object", offsets.bytes_object.size, SIZEOF_BYTES_OBJ),
        ("long_object", offsets.long_object.size, SIZEOF_LONG_OBJ),
        ("gc_state", offsets.gc.size, SIZEOF_GC_RUNTIME_STATE),
        ("gen_object", offsets.gen_object.size, SIZEOF_GEN_OBJ),
        ("type_object", offsets.type_object.size, SIZEOF_TYPE_OBJ),
    ];

    for (name, actual, buffer) in checks {
        // CPython struct sizes fit in usize on 64-bit platforms
        let actual = *actual as usize;
        // Skip validation if size is 0 (field not available in this Python version)
        if actual == 0 {
            continue;
        }
        if actual > *buffer {
            return Err(BufferSizeError {
                object_name: (*name).to_string(),
                actual_size: actual,
                buffer_size: *buffer,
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

/// Error returned when a Python object size exceeds our buffer size.
#[derive(Debug, Clone)]
pub struct BufferSizeError {
    pub object_name: String,
    pub actual_size: usize,
    pub buffer_size: usize,
}

impl std::fmt::Display for BufferSizeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Python {} size ({} bytes) exceeds buffer size ({} bytes). \
             Update SIZEOF_{} in src/constants.rs",
            self.object_name,
            self.actual_size,
            self.buffer_size,
            self.object_name.to_uppercase()
        )
    }
}

impl std::error::Error for BufferSizeError {}

#[cfg(test)]
mod tests {
    use super::*;

    /// Create a test `PyDebugOffsets` with configurable sizes.
    fn make_test_offsets() -> PyDebugOffsets {
        let mut offsets = PyDebugOffsets {
            cookie: *PY_DEBUG_COOKIE,
            version: (3 << 24) | (15 << 16) | 0xF0, // 3.15.0 final
            ..PyDebugOffsets::default()
        };

        // Set sizes that are well within our buffer limits
        offsets.thread_state.size = 256;
        offsets.interpreter_frame.size = 64;
        offsets.code_object.size = 200;
        offsets.unicode_object.size = 56;
        offsets.bytes_object.size = 48;
        offsets.long_object.size = 32;
        offsets.gc.size = 128;
        offsets.gen_object.size = 128;
        offsets.type_object.size = 256;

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
        offsets.thread_state.size = 2048; // Exceeds SIZEOF_THREAD_STATE (1024)

        let result = validate_buffer_sizes(&offsets);
        assert!(result.is_err());

        let err = result.unwrap_err();
        assert_eq!(err.object_name, "thread_state");
        assert_eq!(err.actual_size, 2048);
        assert!(err.to_string().contains("thread_state"));
        assert!(err.to_string().contains("SIZEOF_THREAD_STATE"));
    }

    #[test]
    fn test_validate_buffer_sizes_fails_for_oversized_code_object() {
        let mut offsets = make_test_offsets();
        offsets.code_object.size = 512; // Exceeds SIZEOF_CODE_OBJ (256)

        let result = validate_buffer_sizes(&offsets);
        assert!(result.is_err());

        let err = result.unwrap_err();
        assert_eq!(err.object_name, "code_object");
    }

    #[test]
    fn test_validate_buffer_sizes_skips_zero_sizes() {
        let mut offsets = make_test_offsets();
        // Set all sizes to 0 (simulating fields not available)
        offsets.thread_state.size = 0;
        offsets.interpreter_frame.size = 0;
        offsets.code_object.size = 0;
        offsets.unicode_object.size = 0;
        offsets.bytes_object.size = 0;
        offsets.long_object.size = 0;
        offsets.gc.size = 0;
        offsets.gen_object.size = 0;
        offsets.type_object.size = 0;

        // Should pass because 0 sizes are skipped
        assert!(validate_buffer_sizes(&offsets).is_ok());
    }

    #[test]
    fn test_validate_buffer_sizes_at_exact_limit() {
        use crate::constants::*;

        let mut offsets = make_test_offsets();
        // Set sizes exactly at buffer limits - should pass
        offsets.thread_state.size = SIZEOF_THREAD_STATE as u64;
        offsets.interpreter_frame.size = SIZEOF_INTERP_FRAME as u64;
        offsets.code_object.size = SIZEOF_CODE_OBJ as u64;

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
        assert!(msg.contains("SIZEOF_TEST_OBJECT"));
    }

    #[test]
    fn test_debug_offsets_size_for_version_uses_versioned_wire_layouts() {
        assert_eq!(
            debug_offsets_size_for_version(3, 15).unwrap(),
            std::mem::size_of::<v315::PyDebugOffsets315>()
        );
        assert_eq!(
            debug_offsets_size_for_version(3, 16).unwrap(),
            std::mem::size_of::<v315::PyDebugOffsets315>()
        );
        assert_eq!(debug_offsets_size_for_version(3, 17), None);
        assert_eq!(debug_offsets_size_for_version(4, 15), None);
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
    fn parse_debug_offsets_keeps_315_tail_groups_aligned() {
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

        let mut raw = v315::PyDebugOffsets315 {
            cookie: *PY_DEBUG_COOKIE,
            version: (3 << 24) | (15 << 16) | 0xB1,
            ..v315::PyDebugOffsets315::default()
        };

        raw.type_object.tp_basicsize = TYPE_BASICSIZE_SENTINEL;
        raw.type_object.tp_dictoffset = TYPE_DICTOFFSET_SENTINEL;
        raw.heap_type_object.ht_cached_keys = HEAP_CACHED_KEYS_SENTINEL;
        raw.tuple_object.size = TUPLE_SIZE_SENTINEL;
        raw.unicode_object.compactunicodeobject_size = UNICODE_COMPACT_SIZE_SENTINEL;
        raw.gc.size = GC_SIZE_SENTINEL;

        let parsed = parse_debug_offsets(bytemuck::bytes_of(&raw)).unwrap();

        assert_eq!(
            parsed.type_object.tp_basicsize,
            raw.type_object.tp_basicsize
        );
        assert_eq!(
            parsed.type_object.tp_dictoffset,
            raw.type_object.tp_dictoffset
        );
        assert_eq!(
            parsed.heap_type_object.ht_cached_keys,
            raw.heap_type_object.ht_cached_keys
        );
        assert_eq!(parsed.tuple_object.size, raw.tuple_object.size);
        assert_eq!(parsed.gc.size, raw.gc.size);
        assert_ne!(parsed.gc.size, raw.unicode_object.compactunicodeobject_size);
    }
}
