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
    assert!(wire.to_canonical().is_none());
}

#[test]
fn canonical_conversion_rejects_a_header_larger_than_its_type_object() {
    let mut wire = wire_offsets_313();
    wire.pyobject.size = wire.type_object.size + 1;
    assert!(wire.to_canonical().is_none());
}

#[test]
fn canonical_conversion_rejects_zero_validate_only_size() {
    let mut wire = test_wire_offsets();
    wire.heap_type_object.size = 0;
    assert!(wire.to_canonical().is_none());
}

#[test]
fn canonical_conversion_accepts_zero_removed_optional_offsets() {
    let mut wire = test_wire_offsets();
    wire.interpreter_state.imports_modules = 0;
    wire.interpreter_state.gil_runtime_state_enabled = 0;
    wire.gc.generation_stats_size = 0;
    wire.gc.generation_stats = 0;
    assert!(wire.to_canonical().is_some());

    let mut wire = wire_offsets_313();
    wire.interpreter_state.imports_modules = 0;
    wire.interpreter_state.gil_runtime_state_enabled = 0;
    assert!(wire.to_canonical().is_some());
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
fn wire_layouts_are_looked_up_by_version() {
    let size = |major, minor| wire_layout(PyVersion::new(major, minor)).map(|layout| layout.size);
    assert_eq!(
        size(3, 12),
        Some(std::mem::size_of::<v312::PyDebugOffsets312>())
    );
    assert_eq!(
        size(3, 15),
        Some(std::mem::size_of::<v315::PyDebugOffsets315>())
    );
    assert_eq!(size(3, 11), None);
    assert_eq!(size(3, 16), None);
    assert_eq!(size(3, 17), None);
    assert_eq!(size(4, 15), None);
}

#[test]
fn canonical_offsets_normalize_wire_zero_sentinels() {
    assert_eq!(std::mem::size_of::<v313::PyDebugOffsets313>(), 584);
    assert_eq!(std::mem::size_of::<v314::PyDebugOffsets314>(), 760);
    assert_eq!(std::mem::size_of::<v315::PyDebugOffsets315>(), 888);

    let mut raw313 = wire_offsets_313();
    raw313.interpreter_state.threads_head = 0x100;
    let offsets313 = raw313.to_canonical().expect("valid 3.13 offsets");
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
    let offsets315 = raw315.to_canonical().expect("valid 3.15 offsets");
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
    let offsets315 = raw315.to_canonical().expect("valid 3.15 offsets");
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
fn parse_debug_offsets_rejects_a_table_without_the_cookie() {
    let mut raw = test_wire_offsets();
    raw.cookie = [0; 8];

    assert!(parse_debug_offsets(bytemuck::bytes_of(&raw)).is_none());
}

#[test]
fn parse_keeps_315_tail_groups_aligned() {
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

    let parsed = parse::<v315::PyDebugOffsets315>(bytemuck::bytes_of(&raw)).unwrap();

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
    raw.version = PyVersion::new(3, 12).hex();
    raw.extra.code_object_generation = 0x140;

    let parsed = raw.to_canonical().expect("valid patched 3.12 offsets");
    assert_eq!(
        parsed.interpreter_state.code_object_generation,
        Some(chronon_process::StructOffset::new(0x140))
    );
}

#[test]
#[cfg(target_os = "linux")]
fn patched_312_tail_exports_last_profiled_frame_sequence() {
    let mut raw = wire_offsets_312();
    raw.cookie[..PY_DEBUG_COOKIE.len()].copy_from_slice(PY_DEBUG_COOKIE);
    raw.version = PyVersion::new(3, 12).hex();
    raw.extra.last_profiled_frame_seq = 0x138;

    let parsed = raw.to_canonical().expect("valid patched 3.12 offsets");
    assert_eq!(
        parsed.thread_state.last_profiled_frame_seq,
        Some(chronon_process::StructOffset::new(0x138))
    );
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
    offsets.version = PyVersion::new(3, 13).hex();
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
    // `PyRuntimePrefix312`), just without the cookie there, so the standard
    // probe reads it, finds no cookie, and falls through to the 3.12 table.
    let prefix = vec![0u8; PY312_DEBUG_OFFSETS_OFFSET];
    mock.set_memory(base, &prefix);

    let mut offsets = wire_offsets_312();
    offsets.cookie[..PY_DEBUG_COOKIE.len()].copy_from_slice(PY_DEBUG_COOKIE);
    offsets.version = PyVersion::new(3, 12).hex();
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

/// Probe `base`, then follow `interpreters_head`, the liveness check the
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
    let region =
        vec![0xAAu8; PY312_DEBUG_OFFSETS_OFFSET + std::mem::size_of::<v312::PyDebugOffsets312>()];
    mock.set_memory(base, &region);

    let err = probe_debug_offsets(&mock, RemoteAddress::new(base)).unwrap_err();
    assert!(matches!(err, DebugOffsetsError::NoCookie));
}

#[test]
#[cfg(target_os = "linux")]
fn probe_propagates_permission_denied() {
    // EPERM/EACCES is process-wide. Surface it as a Read error the caller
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
        version: PyVersion::new(3, 13).hex(),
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

    for (major, minor) in [(3, 11), (3, 16), (4, 15)] {
        let mock = MockProcess::new(1);
        let base: usize = 0x7000_0000_0000;
        let header = PyDebugOffsetsHeader {
            cookie: *PY_DEBUG_COOKIE,
            version: PyVersion::new(major, minor).hex(),
        };
        mock.set_memory(base, bytemuck::bytes_of(&header));

        let err = probe_debug_offsets(&mock, RemoteAddress::new(base)).unwrap_err();
        assert!(
            matches!(
                err,
                DebugOffsetsError::UnsupportedVersion { major: m, minor: n }
                    if (m, n) == (u32::from(major), u32::from(minor))
            ),
            "{major}.{minor}: {err:?}"
        );
    }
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
    // interpreters_head is NULL, so the search loop skips it.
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
