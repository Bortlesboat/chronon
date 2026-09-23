//! Tests for the Linux perf implementation.

use super::*;
use chronon_formats::collectors::StackCountCollector;
use stackpulse::profile::FrameFlags;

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

    let cleanup = PerfMapCleanup::new(&path.with_extension("missing.stackpulse"), process_id);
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

fn perf_run_options() -> PerfRunOptions {
    PerfRunOptions {
        output: "profile.svg".to_string(),
        duration: Duration::ZERO,
        rate: 100,
        include_kernel: false,
        inherit_child_processes: false,
        native_stack_size: None,
        kernel_unavailable: None,
        progress: None,
    }
}

fn is_perf_permission_error(mut error: &(dyn std::error::Error + 'static)) -> bool {
    loop {
        if error
            .downcast_ref::<io::Error>()
            .is_some_and(|error| error.kind() == io::ErrorKind::PermissionDenied)
        {
            return true;
        }
        let Some(source) = error.source() else {
            return false;
        };
        error = source;
    }
}

#[test]
fn perf_spawn_argument_failure_remains_a_command_error() {
    let error = run_spawn_with_target(
        &["/bin/true".into(), "invalid\0argument".into()],
        Arc::new(AtomicBool::new(true)),
        perf_run_options(),
        |_| Ok(|_| Ok(StackCountCollector::collapsed("unused.collapsed").into())),
    )
    .unwrap_err();
    let command = error.downcast_ref::<PerfCommandError>().unwrap();
    assert_eq!(command.program(), "/bin/true");
    let source = std::error::Error::source(command)
        .unwrap()
        .downcast_ref::<stackpulse::Error>()
        .unwrap();
    assert_eq!(source.kind(), stackpulse::ErrorKind::ProcessLaunch);
    assert_eq!(
        source.io_error().unwrap().kind(),
        io::ErrorKind::InvalidInput
    );
}

#[test]
fn perf_run_processes_samples() {
    let temp = tempfile::tempdir().unwrap();
    let output = temp.path().join("profile.collapsed");
    let mut options = perf_run_options();
    options.output = output.to_string_lossy().into_owned();
    let command = [
        "/bin/sh".to_owned(),
        "-c".to_owned(),
        "i=0; while [ $i -lt 500000 ]; do i=$((i + 1)); done".to_owned(),
    ];

    let outcome =
        match run_spawn_with_target(&command, Arc::new(AtomicBool::new(true)), options, |_| {
            Ok(|_| Ok(StackCountCollector::collapsed(output.to_str().unwrap()).into()))
        }) {
            Ok(outcome) => outcome,
            Err(error) if is_perf_permission_error(error.as_ref()) => {
                eprintln!("skipping real perf capture: {error}");
                return;
            }
            Err(error) => panic!("perf run failed: {error:#}"),
        };

    assert!(outcome.replay.output_samples > 0);
    assert_eq!(
        outcome.replay.local_output_samples,
        outcome.replay.output_samples
    );
    assert!(output.exists());
}

fn native_frame(name: &str) -> HybridFrame {
    HybridFrame::Native(ChrononNativeFrame {
        pc: 0,
        resolution: chronon_process::NativeFrameResolution::Symbol(
            UnwindNativeSymbol::new(name, UnwindSourceLocation::default(), "python", 0).into(),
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
fn converts_truncation_marker_to_visible_frame() {
    let HybridFrame::Native(converted) = convert_frame(&ResolvedFrame::TruncatedStack) else {
        panic!("expected visible native truncation frame");
    };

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
    let frame = StackpulseNativeFrame {
        pc: 0xffff_ffff_8000_106d,
        symbol: Some(
            StackpulseNativeSymbol::new("do_syscall_64+0x6d", "[kernel]").with_offset(0x6d),
        ),
        address_space: AddressSpace::Kernel,
        origin: stackpulse::profile::SymbolOrigin::KernelSymbols,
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
    let frame = StackpulseNativeFrame {
        pc: 0xffff_ffff_8000_1234,
        symbol: None,
        address_space: AddressSpace::Kernel,
        origin: stackpulse::profile::SymbolOrigin::KernelSymbols,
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

#[test]
fn native_runtime_and_visibility_survive_conversion_independently() {
    for runtime in [false, true] {
        for hidden in [false, true] {
            let symbol = StackpulseNativeSymbol::new("function", "module");
            let mut frame = StackpulseNativeFrame::from_address(42);
            frame.symbol = Some(if hidden {
                symbol.hidden_by_default()
            } else {
                symbol
            });
            frame.flags.set(FrameFlags::PYTHON_RUNTIME, runtime);
            let converted = convert_native_frame(&frame);
            let symbol = converted.symbol().unwrap();
            assert_eq!(converted.is_python_runtime, runtime);
            assert_eq!(symbol.is_python_runtime, runtime);
            assert_eq!(symbol.hidden_by_default, hidden);
        }
    }
}

#[test]
fn jit_conversion_demangles_names_without_changing_locations_or_other_origins() {
    use stackpulse::profile::SymbolOrigin;

    for origin in [
        SymbolOrigin::GdbJit,
        SymbolOrigin::Elf,
        SymbolOrigin::PerfMap,
        SymbolOrigin::KernelSymbols,
        SymbolOrigin::AddressOnly,
    ] {
        for (name, demangled) in [
            ("_Z3foov", "foo()"),
            ("plain_jit", "plain_jit"),
            ("<0x1234>", "<0x1234>"),
        ] {
            let source = StackpulseSourceLocation {
                file: Some("generated.cpp".into()),
                line: Some(12),
                column: Some(8),
                function_start_line: Some(10),
                function_start_column: Some(2),
            };
            let original = StackpulseNativeSymbol::new(name, "[jit]")
                .with_source(source)
                .with_offset(42)
                .hidden_by_default();
            let frame = StackpulseNativeFrame {
                pc: 0x1234,
                symbol: Some(original.clone()),
                address_space: if origin == SymbolOrigin::KernelSymbols {
                    AddressSpace::Kernel
                } else {
                    AddressSpace::User
                },
                origin,
                flags: FrameFlags::PYTHON_RUNTIME,
            };
            let converted = convert_native_frame(&frame);
            let symbol = converted.symbol().unwrap();
            if origin == SymbolOrigin::GdbJit {
                assert_eq!(&*symbol.name, demangled);
            } else {
                assert!(Rc::ptr_eq(&symbol.name, original.name_rc()));
            }
            assert_eq!(converted.pc, frame.pc);
            assert!(converted.is_python_runtime);
            assert!(symbol.is_python_runtime);
            assert!(symbol.hidden_by_default);
            assert!(Rc::ptr_eq(symbol.module_rc(), &original.module));
            assert!(Rc::ptr_eq(
                symbol.file_rc().unwrap(),
                original.source.file.as_ref().unwrap()
            ));
            assert_eq!(symbol.line(), Some(12));
            assert_eq!(symbol.column(), Some(8));
            assert_eq!(symbol.function_start_line(), Some(10));
            assert_eq!(symbol.function_start_column(), Some(2));
            assert_eq!(symbol.offset, 42);
        }
    }
}

#[test]
fn python_frame_conversion_preserves_positions_and_shares_strings() {
    use stackpulse::profile::{PythonFrame, PythonSourceLocation};

    for (position, expected) in [
        (None, -1),
        (Some(0), 0),
        (Some(42), 42),
        (Some(i32::MAX as u32), i32::MAX),
        (Some(i32::MAX as u32 + 1), -1),
        (Some(u32::MAX), -1),
    ] {
        let mut frame = PythonFrame::new("/tmp/example.py", "function");
        frame.location = PythonSourceLocation {
            line: position,
            end_line: position,
            column: position,
            end_column: position,
        };
        frame.opcode = Some(83);
        let frame = ResolvedFrame::Python(frame);
        let HybridFrame::Python(converted) = convert_frame(&frame) else {
            panic!("expected Python frame");
        };
        let ResolvedFrame::Python(original) = &frame else {
            unreachable!();
        };
        assert_eq!(
            converted.location,
            LocationInfo {
                lineno: expected,
                end_lineno: expected,
                column: expected,
                end_column: expected,
            }
        );
        assert!(Rc::ptr_eq(&converted.file_name, original.file_name_rc()));
        assert!(Rc::ptr_eq(&converted.func_name, &original.func_name));
        assert_eq!(converted.opcode, Some(83));
        assert_eq!(converted.basename(), "example.py");
    }
}
