use super::*;
use chronon_test_support::MockProcess;

fn debug_offsets_for_frame(
    minor: u8,
    free_threaded: bool,
    interpreter_frame: InterpreterFrameOffsets,
) -> PyDebugOffsets {
    let mut offsets = crate::offsets::test_offsets();
    offsets.version = crate::offsets::PyVersion::new(3, minor);
    offsets.free_threaded = free_threaded;
    offsets.interpreter_frame = interpreter_frame;
    offsets
}

fn offsets_from_layout(layout: &FrameNamespaceLayout) -> InterpreterFrameOffsets {
    InterpreterFrameOffsets {
        size: crate::offsets::RemoteStructSize::from_wire(layout.size as u64)
            .expect("nonzero interpreter-frame test size"),
        previous: StructOffset::new(std::mem::size_of::<usize>()),
        executable: StructOffset::new(0),
        instr_ptr: StructOffset::new(7 * std::mem::size_of::<usize>()),
        localsplus: StructOffset::new(layout.localsplus),
        owner: StructOffset::new(layout.owner),
        stackpointer: layout.stackpointer.map(StructOffset::new),
        tlbc_index: layout.tlbc_index.map(StructOffset::new),
    }
}

fn tlbc_code_object(
    process: &MockProcess,
    array: Option<&[usize]>,
) -> (RemoteCodeObject, MockProcess) {
    let code_address = CodeObjectAddr::new(0x1000);
    let array_address = 0x2000usize;
    let mut offsets = crate::offsets::test_offsets();
    offsets.code_object.co_tlbc = Some(StructOffset::new(16));

    let mut code = [0u8; SIZEOF_CODE_OBJ];
    let pointer = array.map_or(0, |_| array_address);
    code[16..16 + std::mem::size_of::<usize>()].copy_from_slice(&pointer.to_ne_bytes());
    process.set_memory(code_address.as_usize(), &code);

    if let Some(entries) = array {
        let mut bytes =
            Vec::with_capacity(std::mem::size_of::<isize>() + std::mem::size_of_val(entries));
        bytes.extend_from_slice(&(entries.len() as isize).to_ne_bytes());
        for entry in entries {
            bytes.extend_from_slice(&entry.to_ne_bytes());
        }
        process.set_memory(array_address, &bytes);
    }

    let code = RemoteCodeObject::read(process, code_address, &offsets).unwrap();
    (code, process.clone())
}

#[test]
fn reads_thread_local_bytecode_array() {
    let process = MockProcess::new(1);
    let (code, process) = tlbc_code_object(&process, Some(&[0x3000, 0, 0x5000]));

    assert_eq!(
        code.read_tlbc_array(&process, 3).unwrap(),
        [
            RemoteAddress::new(0x3000),
            RemoteAddress::NULL,
            RemoteAddress::new(0x5000),
        ]
    );
}

#[test]
fn reads_tlbc_array_without_a_code_header() {
    let process = MockProcess::new(1);
    let mut offsets = crate::offsets::test_offsets();
    offsets.code_object.co_tlbc = Some(StructOffset::new(16));
    process.set_value(0x1010, 0x2000usize);
    process.set_value(0x2000, [1usize, 0x3000]);

    let code = CodeObjectAddr::new(0x1000);
    let entries = RemoteCodeObject::read_tlbc_array_at(&process, code, &offsets, 1).unwrap();
    assert_eq!(entries, [RemoteAddress::new(0x3000)]);
}

#[test]
fn rejects_unavailable_or_invalid_thread_local_bytecode_arrays() {
    let process = MockProcess::new(1);
    let (code, process) = tlbc_code_object(&process, None);
    assert!(matches!(
        code.read_tlbc_array(&process, 3),
        Err(TlbcArrayError::Unavailable)
    ));

    let process = MockProcess::new(1);
    let (code, process) = tlbc_code_object(&process, Some(&[0x3000, 0x4000]));
    assert!(matches!(
        code.read_tlbc_array(&process, 1),
        Err(TlbcArrayError::InvalidSize)
    ));
}

fn assert_namespace_layout(minor: u8, free_threaded: bool, layout: FrameNamespaceLayout) {
    let debug_offsets = debug_offsets_for_frame(minor, free_threaded, offsets_from_layout(&layout));
    let frame = RemoteInterpreterFrame::from_buffer([0; SIZEOF_INTERP_FRAME], &debug_offsets);
    let namespace = frame
        .namespace_offsets(&debug_offsets)
        .expect("layout should match debug offsets");

    assert_eq!(namespace.f_globals, 3 * std::mem::size_of::<usize>());
    assert_eq!(namespace.f_locals, 5 * std::mem::size_of::<usize>());
}

#[test]
fn frame_namespace_layout_handles_312_prefix() {
    assert_namespace_layout(12, false, FrameNamespaceLayout::py312_313());
}

#[test]
fn frame_namespace_layout_handles_313_prefix() {
    assert_namespace_layout(13, false, FrameNamespaceLayout::py312_313());
}

#[test]
fn frame_namespace_layout_handles_314_gil_prefix() {
    assert_namespace_layout(14, false, FrameNamespaceLayout::py314_gil());
}

#[test]
fn frame_namespace_layout_handles_314_free_threaded_prefix() {
    assert_namespace_layout(14, true, FrameNamespaceLayout::py314_free_threaded());
}

#[test]
fn frame_namespace_layout_handles_315_prefixes() {
    assert_namespace_layout(15, false, FrameNamespaceLayout::py314_gil());
    assert_namespace_layout(15, true, FrameNamespaceLayout::py314_free_threaded());
}

#[test]
fn frame_namespace_layout_rejects_316() {
    let debug_offsets = debug_offsets_for_frame(
        16,
        false,
        offsets_from_layout(&FrameNamespaceLayout::py314_gil()),
    );
    let frame = RemoteInterpreterFrame::from_buffer([0; SIZEOF_INTERP_FRAME], &debug_offsets);

    assert!(frame.namespace_offsets(&debug_offsets).is_none());
}

#[test]
fn frame_namespace_layout_rejects_offsets_from_wrong_version_family() {
    let debug_offsets = debug_offsets_for_frame(
        13,
        false,
        offsets_from_layout(&FrameNamespaceLayout::py314_gil()),
    );
    let frame = RemoteInterpreterFrame::from_buffer([0; SIZEOF_INTERP_FRAME], &debug_offsets);

    assert!(frame.namespace_offsets(&debug_offsets).is_none());
}

#[test]
fn frame_namespace_layout_rejects_non_cpython_313_prefix_shape() {
    let debug_offsets = debug_offsets_for_frame(
        13,
        false,
        InterpreterFrameOffsets {
            size: crate::offsets::RemoteStructSize::from_wire(72)
                .expect("nonzero interpreter-frame test size"),
            previous: StructOffset::ZERO,
            executable: StructOffset::new(8),
            instr_ptr: StructOffset::new(16),
            localsplus: StructOffset::new(48),
            owner: StructOffset::new(46),
            stackpointer: Some(StructOffset::new(40)),
            tlbc_index: None,
        },
    );
    let frame = RemoteInterpreterFrame::from_buffer([0; SIZEOF_INTERP_FRAME], &debug_offsets);

    assert!(frame.namespace_offsets(&debug_offsets).is_none());
}

#[test]
fn thread_state_read_size_includes_high_optional_fields() -> Result<()> {
    let mut debug_offsets = crate::offsets::test_offsets();
    debug_offsets.thread_state.size =
        crate::offsets::RemoteStructSize::from_wire(SIZEOF_THREAD_STATE as u64)
            .expect("nonzero thread-state test size");
    debug_offsets.thread_state.last_profiled_frame = Some(StructOffset::new(128));
    debug_offsets.thread_state.gc_frame = Some(StructOffset::new(256));
    debug_offsets.thread_state.current_exception = Some(StructOffset::new(384));
    debug_offsets.thread_state.status = Some(StructOffset::new(512));
    debug_offsets.thread_state.exc_state = Some(StructOffset::new(700));
    debug_offsets.err_stackitem = Some(crate::offsets::ErrStackItemOffsets {
        exc_value: StructOffset::new(24),
    });

    assert_eq!(
        RemoteThreadStateReadSpec::new(&debug_offsets)?.byte_len(),
        700 + 24 + std::mem::size_of::<usize>()
    );
    Ok(())
}

#[test]
fn thread_state_read_size_rejects_fields_outside_local_buffer() {
    let mut debug_offsets = crate::offsets::test_offsets();
    debug_offsets.thread_state.size =
        crate::offsets::RemoteStructSize::from_wire((SIZEOF_THREAD_STATE * 2) as u64)
            .expect("nonzero oversized thread-state test size");
    debug_offsets.thread_state.last_profiled_frame =
        Some(StructOffset::new(SIZEOF_THREAD_STATE + 128));

    assert!(RemoteThreadStateReadSpec::new(&debug_offsets).is_err());
}

#[test]
fn thread_state_reads_last_profiled_frame_sequence() -> Result<()> {
    let mut debug_offsets = crate::offsets::test_offsets();
    debug_offsets.thread_state.size =
        crate::offsets::RemoteStructSize::from_wire(SIZEOF_THREAD_STATE as u64)
            .expect("nonzero thread-state test size");
    debug_offsets.thread_state.last_profiled_frame_seq = Some(StructOffset::new(128));
    let mut buffer = [0; SIZEOF_THREAD_STATE];
    buffer[128..128 + std::mem::size_of::<usize>()].copy_from_slice(&73usize.to_ne_bytes());

    let state = RemoteThreadStateReadSpec::new(&debug_offsets)?.parse_array(buffer);
    assert_eq!(state.last_profiled_frame_seq()?, Some(73));
    Ok(())
}

#[test]
fn absent_thread_offsets_do_not_read_the_first_field() -> Result<()> {
    let mut debug_offsets = crate::offsets::test_offsets();
    debug_offsets.thread_state.size =
        crate::offsets::RemoteStructSize::from_wire(SIZEOF_THREAD_STATE as u64)
            .expect("nonzero thread-state test size");
    debug_offsets.thread_state.holds_gil = None;
    debug_offsets.thread_state.last_profiled_frame_seq = None;
    debug_offsets.thread_state.current_exception = None;
    debug_offsets.thread_state.exc_state = None;
    debug_offsets.err_stackitem = None;
    let mut buffer = [0; SIZEOF_THREAD_STATE];
    buffer[..std::mem::size_of::<usize>()].copy_from_slice(&usize::MAX.to_ne_bytes());
    let state = RemoteThreadStateReadSpec::new(&debug_offsets)?.parse_array(buffer);

    assert_eq!(state.holds_gil()?, None);
    assert_eq!(state.last_profiled_frame_seq()?, None);
    assert_eq!(state.current_exception()?, RemoteAddress::NULL);
    assert_eq!(state.exc_state_exc_value()?, RemoteAddress::NULL);
    Ok(())
}

#[test]
fn thread_identifiers_keep_python_and_native_domains_distinct() -> Result<()> {
    let mut debug_offsets = crate::offsets::test_offsets();
    debug_offsets.thread_state.size =
        crate::offsets::RemoteStructSize::from_wire(SIZEOF_THREAD_STATE as u64)
            .expect("nonzero thread-state test size");
    debug_offsets.thread_state.native_thread_id = StructOffset::new(8);
    debug_offsets.thread_state.thread_id = StructOffset::new(16);
    let mut buffer = [0; SIZEOF_THREAD_STATE];
    buffer[8..16].copy_from_slice(&42isize.to_ne_bytes());
    buffer[16..24].copy_from_slice(&99usize.to_ne_bytes());
    let state = RemoteThreadStateReadSpec::new(&debug_offsets)?.parse_array(buffer);

    let native_thread_id = NativeThreadId::try_from(42)?;
    assert_eq!(state.native_thread_id()?, Some(native_thread_id));
    assert_eq!(state.thread_id()?, PythonThreadId::new(99));

    buffer[8..16].copy_from_slice(&(-1isize).to_ne_bytes());
    let state = RemoteThreadStateReadSpec::new(&debug_offsets)?.parse_array(buffer);
    assert_eq!(state.native_thread_id()?, None);
    Ok(())
}

#[test]
fn native_thread_identity_excludes_retired_states_but_keeps_detached_states() {
    let mut offsets = crate::offsets::test_offsets();
    offsets.thread_state.size = crate::offsets::RemoteStructSize::from_wire(32).unwrap();
    offsets.thread_state.status = Some(StructOffset::new(8));
    offsets.thread_state.native_thread_id = StructOffset::new(16);
    let status_offset = offsets.thread_state.status.unwrap().as_usize();
    let tid_offset = offsets.thread_state.native_thread_id.as_usize();
    for (status, eligible) in [
        (0b11_u32, true),    // initialized and bound, but not active
        (0b10011, true),     // active
        (0b111, false),      // unbound, with a retained native ID
        (0b1000011, false),  // cleared
        (0b10000011, false), // finalized
    ] {
        let mut buffer = [0u8; SIZEOF_THREAD_STATE];
        buffer[status_offset..status_offset + 4].copy_from_slice(&status.to_ne_bytes());
        buffer[tid_offset..tid_offset + 8].copy_from_slice(&42isize.to_ne_bytes());
        let thread = RemoteThreadStateReadSpec::new(&offsets)
            .unwrap()
            .parse_array(buffer);
        assert_eq!(thread.native_thread_id().unwrap().is_some(), eligible);
    }
}
