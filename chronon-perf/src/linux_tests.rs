//! Tests for the Linux perf implementation.

use super::*;

#[test]
fn perf_map_cleanup_removes_owned_file_but_preserves_replacement() {
    let temp = tempfile::tempdir().unwrap();
    let owned = temp.path().join("owned.map");
    let replaced = temp.path().join("replaced.map");
    let original = temp.path().join("original.map");
    std::fs::write(&owned, "owned").unwrap();
    std::fs::write(&replaced, "first owner").unwrap();

    let owned_identity = FileIdentity::for_path(&owned).unwrap();
    let replaced_identity = FileIdentity::for_path(&replaced).unwrap();

    std::fs::rename(&replaced, &original).unwrap();
    std::fs::write(&replaced, "second owner").unwrap();
    remove_file_if_unchanged(&owned, owned_identity);
    remove_file_if_unchanged(&replaced, replaced_identity);

    assert!(!owned.exists());
    assert!(replaced.exists());
    assert!(original.exists());
}

#[test]
fn perf_map_cleanup_defers_removal_until_process_is_gone() {
    let mut process = std::process::Command::new("true").spawn().unwrap();
    let process_id = i32::try_from(process.id()).unwrap();
    process.wait().unwrap();
    let path = crate::python_perf_map_path(process_id);
    std::fs::write(&path, "owned").unwrap();

    let mut cleanup = PerfMapCleanup::default();
    cleanup.track_process(process_id);
    drop(cleanup);

    assert!(!path.exists());
}

#[test]
fn recording_interrupt_is_consumed_without_erasing_a_later_interrupt() {
    let running = AtomicBool::new(false);

    assert!(take_recording_interrupt(&running));
    assert!(running.load(Ordering::SeqCst));
    running.store(false, Ordering::SeqCst);
    assert!(!running.load(Ordering::SeqCst));
}

#[test]
fn replay_cancellation_precedes_spool_open_and_preserves_output() {
    let temp = tempfile::tempdir().unwrap();
    let output = temp.path().join("profile.txt");
    std::fs::write(&output, "previous profile").unwrap();
    let mut options = perf_run_options(false);
    options.output = output.to_string_lossy().into_owned();
    let running = AtomicBool::new(false);

    let error = replay_stackpulse_spool(
        &temp.path().join("missing.stackpulse"),
        1,
        &running,
        &options,
        None,
        &|_| unreachable!("cancelled replay must not build a collector"),
    )
    .unwrap_err();

    assert!(error.is::<PerfReplayCancelled>());
    assert_eq!(std::fs::read_to_string(output).unwrap(), "previous profile");
}

#[test]
fn cancelled_replay_progress_finishes_at_current_position() {
    let snapshots = Arc::new(std::sync::Mutex::new(Vec::new()));
    let callback_snapshots = Arc::clone(&snapshots);
    let callback: PerfReplayProgressCallback = Arc::new(move |snapshot| {
        callback_snapshots.lock().unwrap().push(snapshot);
    });
    let mut progress = PerfReplayProgress::new(Some(&callback), 100);
    progress.start(0, 0);
    assert!(progress.inc(1));
    progress.cancel(1, 0);

    let snapshots = snapshots.lock().unwrap();
    let terminal = snapshots.last().unwrap();
    assert!(terminal.finished);
    assert_eq!(terminal.processed_samples, 1);
    assert_eq!(terminal.total_samples, 100);
}

#[test]
fn convert_sym_module_recognizes_python_runtime_names() {
    for name in ["python3.14", "python3.14t", "libpython3.14.so.1.0"] {
        assert!(is_python_runtime_module(false, Path::new(name)));
    }
    assert!(!is_python_runtime_module(false, Path::new("libc.so.6")));
    assert!(is_python_runtime_module(true, Path::new("custom-runtime")));
}

#[test]
fn abandoned_spool_cleanup_requires_positive_exit_evidence() {
    use chronon_process::state::ProcessLiveness;

    assert!(should_reap_spool(Some(ProcessLiveness::Gone)));
    assert!(!should_reap_spool(Some(ProcessLiveness::Alive)));
    assert!(!should_reap_spool(None));
    assert_eq!(spool_owner_liveness(u32::MAX), None);
}

#[test]
fn native_symbolizer_rejects_negative_process_id() {
    let Err(error) = ChrononNativeSymbolizer::try_new(-1, SharedSymbolMaps::new()) else {
        panic!("negative process id was accepted");
    };

    assert!(matches!(
        error,
        ChrononNativeSymbolizerInitError::InvalidProcessId { pid: -1 }
    ));
}

fn perf_run_options(inherit_child_processes: bool) -> PerfRunOptions {
    PerfRunOptions {
        output: "profile.svg".to_string(),
        duration: Duration::ZERO,
        rate: 100,
        include_kernel: false,
        inherit_child_processes,
        native_stack_size: None,
        kernel_unavailable: None,
        progress: None,
        replay_progress: None,
    }
}

fn native_frame(name: &str) -> HybridFrame {
    HybridFrame::Native(ChrononNativeFrame {
        pc: 0,
        resolution: chronon_unwind::NativeFrameResolution::Symbol(
            UnwindNativeSymbol::with_flags(
                name,
                UnwindSourceLocation::default(),
                "python",
                0,
                UnwindNativeSymbolFlags::default(),
            )
            .into(),
        ),
        is_python_runtime: false,
        kind: Default::default(),
    })
}

#[test]
fn filters_short_stack_with_evaluator_trampoline() {
    let frames = vec![
        native_frame("py_trampoline_evaluator"),
        native_frame("PyEval_EvalFrameDefault"),
    ];

    assert!(should_filter_stack_sample(&frames));
}

#[test]
fn keeps_long_stack_with_evaluator_trampoline() {
    let frames = vec![
        native_frame("root"),
        native_frame("caller"),
        native_frame("py_trampoline_evaluator"),
        native_frame("leaf"),
    ];

    assert!(!should_filter_stack_sample(&frames));
}

#[test]
fn keeps_short_stack_without_evaluator_trampoline() {
    let frames = vec![
        native_frame("PyEval_EvalFrameDefault"),
        native_frame("leaf"),
    ];

    assert!(!should_filter_stack_sample(&frames));
}

#[test]
fn keeps_partial_stack_with_truncation_marker() {
    let frame = FrameRecord {
        module_id: None,
        file_relative_ip: 0,
        abs_ip: 0x1234,
        mode: stackpulse::FrameMode::User,
    };

    assert!(has_usable_stack_frames(&[
        frame,
        FrameRecord::truncated_stack_marker(),
    ]));
}

#[test]
fn filters_stack_with_only_truncation_marker() {
    assert!(!has_usable_stack_frames(&[
        FrameRecord::truncated_stack_marker(),
    ]));
}

#[test]
fn converts_truncation_marker_to_visible_frame() {
    let converted = convert_native_frame(&stackpulse::NativeFrame::truncated_stack_marker());

    assert_eq!(
        converted
            .symbol()
            .expect("truncation marker symbol")
            .name
            .as_ref(),
        "<stack truncated>"
    );
}

#[test]
fn resolve_stack_size_defaults_to_perf_max() {
    assert_eq!(resolve_stack_size(None).unwrap(), MAX_SAMPLE_USER_STACK);
}

#[test]
fn recorder_options_uses_child_inheritance_flag() {
    let without_children = recorder_options(100, &perf_run_options(false)).unwrap();
    let with_children = recorder_options(100, &perf_run_options(true)).unwrap();

    assert!(!without_children.inherit_child_processes);
    assert!(with_children.inherit_child_processes);
}

#[test]
fn resolve_stack_size_passes_through_in_range_value() {
    assert_eq!(resolve_stack_size(Some(8_192)).unwrap(), 8_192);
    assert_eq!(
        resolve_stack_size(Some(MAX_SAMPLE_USER_STACK)).unwrap(),
        MAX_SAMPLE_USER_STACK
    );
}

#[test]
fn resolve_stack_size_rounds_up_to_eight_byte_multiple() {
    assert_eq!(resolve_stack_size(Some(1)).unwrap(), 8);
    assert_eq!(resolve_stack_size(Some(65_521)).unwrap(), 65_528);
}

#[test]
fn kernel_frames_follow_replay_option_and_preserve_symbol_name() {
    let frame = stackpulse::NativeFrame {
        pc: 0xffff_ffff_8000_106d,
        sp: 0,
        symbol: Some(stackpulse::NativeSymbol::new(
            "do_syscall_64+0x6d",
            StackpulseSourceLocation::default(),
            "[kernel]",
            0x6d,
            false,
            false,
        )),
        is_python_runtime: false,
        kind: FrameKind::Kernel,
        origin: stackpulse::SymbolOrigin::KernelSymbols,
        flags: FrameFlags::empty(),
    };

    assert!(!include_replay_frame(
        &ResolvedFrame::Native(frame.clone()),
        false
    ));
    assert!(include_replay_frame(
        &ResolvedFrame::Native(frame.clone()),
        true
    ));

    let converted = convert_native_frame(&frame);

    assert_eq!(converted.kind, ChrononNativeFrameKind::Kernel);
    let symbol = converted.symbol().expect("kernel symbol");
    assert_eq!(symbol.name.as_ref(), "do_syscall_64+0x6d");
    assert_eq!(symbol.module(), "[kernel]");
    assert_eq!(symbol.offset, 0x6d);
}

#[test]
fn convert_native_frame_preserves_kernel_fallback_pc() {
    let frame = stackpulse::NativeFrame {
        pc: 0xffff_ffff_8000_1234,
        sp: 0,
        symbol: None,
        is_python_runtime: false,
        kind: FrameKind::Kernel,
        origin: stackpulse::SymbolOrigin::KernelSymbols,
        flags: FrameFlags::empty(),
    };

    let converted = convert_native_frame(&frame);

    let symbol = converted.symbol().expect("kernel fallback symbol");
    assert_eq!(symbol.name.as_ref(), "[kernel]");
    assert_eq!(symbol.module(), "[kernel]");
    assert_eq!(symbol.offset, 0xffff_ffff_8000_1234);
}

#[test]
fn resolve_stack_size_rejects_zero() {
    let err = resolve_stack_size(Some(0)).unwrap_err();
    assert_eq!(err.to_string(), "--native-stack-size must be at least 1");
}

#[test]
fn resolve_stack_size_rejects_above_perf_max() {
    let err = resolve_stack_size(Some(MAX_SAMPLE_USER_STACK + 1)).unwrap_err();
    assert_eq!(
        err.to_string(),
        format!(
            "--native-stack-size {} exceeds the perf user-stack limit of \
                 {MAX_SAMPLE_USER_STACK} bytes",
            MAX_SAMPLE_USER_STACK + 1
        )
    );
}
