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

/// Where the `b"xdebugpy"` cookie (and the debug-offset table) was found inside
/// `_PyRuntime`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CookieVariant {
    Standard,
    Patched312Fork,
}

/// Why [`probe_debug_offsets`] could not produce a debug-offset table.
#[derive(Debug)]
pub enum DebugOffsetsError {
    /// No valid `xdebugpy` cookie at either layout: not a runtime candidate.
    NoCookie,

    /// Cookie present, but this CPython version's layout is unsupported. Lets a
    /// caller report a precise "found Python, unsupported layout".
    UnsupportedVersion { major: u32, minor: u32 },

    /// Cookie present and version supported, but the table bytes didn't parse
    /// (torn/corrupt image).
    Unparseable { major: u32, minor: u32 },

    /// A memory read failed (permission, evicted/torn mapping). Carries the
    /// underlying error and its `.with_context` cause chain.
    Read(chronon_process::Error),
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
    let adjusted_address = runtime_start_address + PY312_DEBUG_OFFSETS_OFFSET;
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
    let offsets = parse_debug_offsets_312(&data).ok_or(DebugOffsetsError::NoCookie)?;
    Ok((offsets, CookieVariant::Patched312Fork))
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

    /// Pack a `PY_VERSION_HEX` with just major/minor (bits 24..32 / 16..24).
    #[cfg(target_os = "linux")]
    fn py_version_hex(major: u32, minor: u32) -> u64 {
        (u64::from(major) << 24) | (u64::from(minor) << 16)
    }

    /// Lay out a valid standard 3.13 debug-offset table at `base`, with
    /// `interpreters_head` pointing to `head_value`.
    #[cfg(target_os = "linux")]
    fn setup_std_runtime(
        mock: &chronon_process::MockProcess,
        base: usize,
        interpreters_head_off: u64,
        head_value: usize,
    ) {
        use bytemuck::Zeroable;

        let mut offsets = v313::PyDebugOffsets313::zeroed();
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
        mock: &chronon_process::MockProcess,
        base: usize,
        interpreters_head_off: u64,
        head_value: usize,
    ) {
        use bytemuck::Zeroable;

        // Real patched-3.12 processes map `_PyRuntime` from offset 0 (the
        // `PyRuntimePrefix312`), just without the cookie there — so the standard
        // probe reads it, finds no cookie, and falls through to the 3.12 table.
        let prefix = vec![0u8; PY312_DEBUG_OFFSETS_OFFSET];
        mock.set_memory(base, &prefix);

        let mut offsets = v312::PyDebugOffsets312::zeroed();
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
    fn probed_interpreters_head(mock: &chronon_process::MockProcess, base: usize) -> u64 {
        use chronon_process::{ProcessMemory, RemoteAddress};
        let addr = RemoteAddress::new(base);
        let (offsets, _) = probe_debug_offsets(mock, addr).expect("offsets should parse");
        mock.read_ptr(addr + offsets.runtime_state.interpreters_head as usize)
            .expect("interpreters_head read should succeed")
            .as_usize() as u64
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn probe_rejects_unmapped() {
        // Bogus address: the header read fails with a non-permission cause, so
        // the search loop skips it rather than aborting.
        use chronon_process::{MockProcess, RemoteAddress};

        let mock = MockProcess::new(1);
        let err = probe_debug_offsets(&mock, RemoteAddress::new(0xdead_beef)).unwrap_err();
        assert!(matches!(err, DebugOffsetsError::Read(e) if !e.is_permission_denied()));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn probe_rejects_wrong_bytes() {
        // Mapped with enough bytes for both layout reads but no cookie: NoCookie.
        use chronon_process::{MockProcess, RemoteAddress};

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
                unreachable!("probe_debug_offsets does not write")
            }
            fn pid(&self) -> i32 {
                1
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
        use chronon_process::{MockProcess, RemoteAddress};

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
        use chronon_process::{MockProcess, RemoteAddress};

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
        use chronon_process::MockProcess;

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
        use chronon_process::MockProcess;

        let mock = MockProcess::new(1);
        let base: usize = 0x7000_0000_0000;
        setup_std_runtime(&mock, base, 0x2000, 0);

        assert_eq!(probed_interpreters_head(&mock, base), 0);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn probe_handles_patched_312_fork_live() {
        use chronon_process::MockProcess;

        let mock = MockProcess::new(1);
        let base: usize = 0x7000_0000_0000;
        setup_patched_312_runtime(&mock, base, 0x4000, 0xabcd);

        assert_eq!(probed_interpreters_head(&mock, base), 0xabcd);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn probe_handles_patched_312_fork_uninitialised() {
        use chronon_process::MockProcess;

        let mock = MockProcess::new(1);
        let base: usize = 0x7000_0000_0000;
        setup_patched_312_runtime(&mock, base, 0x4000, 0);

        assert_eq!(probed_interpreters_head(&mock, base), 0);
    }
}
