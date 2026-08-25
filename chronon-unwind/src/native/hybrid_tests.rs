use super::*;
use crate::native::{NativeFrameResolution, NativeSymbol, NativeUnwindStopReason, SourceLocation};
use crate::types::LocationInfo;
use chronon_native_engine::RawNativeFrame;
use std::rc::Rc;

fn python_frame(name: &str, is_entry: bool) -> FrameInfo {
    FrameInfo {
        file_name: Rc::from("test.py"),
        location: LocationInfo {
            lineno: 10,
            end_lineno: 10,
            column: 0,
            end_column: 0,
        },
        func_name: Rc::from(name),
        opcode: None,
        is_entry,
        basename_start: 0,
    }
}

fn native_frame_with_runtime(
    name: &str,
    is_python_runtime: bool,
    symbol_is_python_runtime: bool,
) -> NativeFrame {
    let symbol = if symbol_is_python_runtime {
        NativeSymbol::python_runtime(name, SourceLocation::default(), "test.so", 0)
    } else {
        NativeSymbol::new(name, SourceLocation::default(), "test.so", 0)
    };
    NativeFrame {
        pc: 0x1000,
        resolution: NativeFrameResolution::Symbol(symbol.into()),
        is_python_runtime,
        kind: Default::default(),
    }
}

fn native_frame(name: &str) -> NativeFrame {
    native_frame_with_runtime(name, false, false)
}

fn python_runtime_frame(name: &str) -> NativeFrame {
    native_frame_with_runtime(name, true, true)
}

struct TestNativeStack {
    raw: RawNativeStack,
    symbolized: Vec<NativeFrame>,
}

fn stack(
    mut frames: Vec<NativeFrame>,
    stack_pointers: Vec<u64>,
    stop_reason: NativeUnwindStopReason,
) -> TestNativeStack {
    assert_eq!(frames.len(), stack_pointers.len());
    let raw = frames
        .iter_mut()
        .zip(stack_pointers)
        .enumerate()
        .map(|(index, (frame, stack_pointer))| {
            frame.pc = index as u64 + 1;
            RawNativeFrame::new(frame.pc, stack_pointer, frame.is_python_runtime, frame.kind)
        })
        .collect();
    TestNativeStack {
        raw: RawNativeStack::from_parts(raw, stop_reason),
        symbolized: frames,
    }
}

fn complete_stack(frames: Vec<NativeFrame>, stack_pointers: Vec<u64>) -> TestNativeStack {
    stack(frames, stack_pointers, NativeUnwindStopReason::Complete)
}

fn merge_test(
    python_frames: Vec<FrameInfo>,
    native_stack: TestNativeStack,
    entry_frame_addrs: &[FrameAddr],
    hide_python_runtime: bool,
) -> Result<Vec<HybridFrame>, (MergeError, Vec<FrameInfo>)> {
    let TestNativeStack { raw, symbolized } = native_stack;
    let prepared =
        prepare_stacks_by_entry_frames(python_frames, raw, entry_frame_addrs, hide_python_runtime)?;
    let (native_frames, mut sink) = prepared.into_symbolization();
    sink.reserve_frames(native_frames.len());
    for (input_index, frame) in native_frames.into_iter().enumerate() {
        sink.push_frame(input_index, symbolized[frame.pc() as usize - 1].clone());
    }
    Ok(sink.finish())
}

fn frame_name(frame: &HybridFrame) -> &str {
    match frame {
        HybridFrame::Python(frame) => &frame.func_name,
        HybridFrame::Native(frame) => frame.symbol().map_or("<unknown>", |symbol| &symbol.name),
    }
}

fn names(result: Vec<HybridFrame>) -> Vec<String> {
    result.iter().map(frame_name).map(str::to_owned).collect()
}

#[test]
fn entry_address_selects_the_slot_even_when_symbols_disagree() {
    let native = complete_stack(
        vec![
            native_frame("_PyEval_EvalFrameDefault"),
            native_frame("ordinary_symbol"),
            native_frame("main"),
        ],
        vec![0x1000, 0x2000, 0x3000],
    );

    let result = merge_test(
        vec![python_frame("python", false)],
        native,
        &[FrameAddr::new(0x2080)],
        false,
    )
    .unwrap();

    assert_eq!(
        names(result),
        ["_PyEval_EvalFrameDefault", "python", "main"]
    );
}

#[test]
fn replacing_an_activation_preserves_a_frameless_inner_neighbor() {
    let native = complete_stack(
        vec![
            native_frame("frameless_extension"),
            native_frame("python_slot"),
            native_frame("main"),
        ],
        vec![0x2000, 0x2000, 0x3000],
    );

    let result = merge_test(
        vec![python_frame("python", false)],
        native,
        &[FrameAddr::new(0x2080)],
        false,
    )
    .unwrap();

    assert_eq!(names(result), ["frameless_extension", "python", "main"]);
}

#[test]
fn truncated_native_prefix_keeps_all_python_frames() {
    let native = stack(
        vec![native_frame("jit_leaf")],
        vec![0x1000],
        NativeUnwindStopReason::MaxFrames,
    );

    let result = merge_test(
        vec![python_frame("python", false)],
        native,
        &[FrameAddr::new(0x1800)],
        false,
    )
    .unwrap();

    assert_eq!(names(result), ["jit_leaf", TRUNCATED_TAIL, "python"]);
}

#[test]
fn known_groups_precede_a_truncated_tail() {
    let native = stack(
        vec![
            native_frame("leaf_slot"),
            native_frame("extension"),
            native_frame("truncated_at"),
        ],
        vec![0x1000, 0x2000, 0x3000],
        NativeUnwindStopReason::MaxFrames,
    );

    let result = merge_test(
        vec![python_frame("inner", false), python_frame("outer", true)],
        native,
        &[FrameAddr::new(0x1800), FrameAddr::new(0x3800)],
        false,
    )
    .unwrap();

    assert_eq!(
        names(result),
        [
            "inner",
            "extension",
            "truncated_at",
            TRUNCATED_TAIL,
            "outer"
        ]
    );
}

#[test]
fn a_truncated_native_stack_needs_no_marker_when_every_group_maps() {
    let native = stack(
        vec![python_runtime_frame("slot"), native_frame("extension")],
        vec![0x1000, 0x2000],
        NativeUnwindStopReason::MaxFrames,
    );

    let result = merge_test(
        vec![python_frame("python", false)],
        native,
        &[FrameAddr::new(0x1800)],
        true,
    )
    .unwrap();

    assert_eq!(names(result), ["python", "extension"]);
}

#[test]
fn multiple_groups_keep_native_frames_between_activations() {
    let native = complete_stack(
        vec![
            python_runtime_frame("inner_slot"),
            native_frame("extension"),
            python_runtime_frame("outer_slot"),
            native_frame("main"),
        ],
        vec![0x1000, 0x2000, 0x3000, 0x4000],
    );

    let result = merge_test(
        vec![
            python_frame("inner", false),
            python_frame("inner caller", false),
            python_frame("outer", true),
            python_frame("outer caller", false),
        ],
        native,
        &[FrameAddr::new(0x1800), FrameAddr::new(0x3800)],
        true,
    )
    .unwrap();

    assert_eq!(
        names(result),
        [
            "inner",
            "inner caller",
            "extension",
            "outer",
            "outer caller",
            "main"
        ]
    );
}

#[test]
fn adjacent_mapped_activations_share_an_insertion_boundary() {
    let native = complete_stack(
        vec![
            python_runtime_frame("inner_slot"),
            python_runtime_frame("outer_slot"),
            native_frame("main"),
        ],
        vec![0x1000, 0x2000, 0x3000],
    );

    let result = merge_test(
        vec![python_frame("inner", false), python_frame("outer", true)],
        native,
        &[FrameAddr::new(0x1800), FrameAddr::new(0x2800)],
        true,
    )
    .unwrap();

    assert_eq!(names(result), ["inner", "outer", "main"]);
}

#[test]
fn inline_expansion_does_not_repeat_an_insertion_boundary() {
    let native = complete_stack(
        vec![
            python_runtime_frame("inner_slot"),
            native_frame("extension"),
            python_runtime_frame("outer_slot"),
            native_frame("main"),
        ],
        vec![0x1000, 0x2000, 0x3000, 0x4000],
    );
    let TestNativeStack { raw, symbolized } = native;
    let prepared = prepare_stacks_by_entry_frames(
        vec![python_frame("inner", false), python_frame("outer", true)],
        raw,
        &[FrameAddr::new(0x1800), FrameAddr::new(0x3800)],
        true,
    )
    .unwrap();
    let (native_frames, mut sink) = prepared.into_symbolization();
    sink.reserve_frames(native_frames.len() + 1);

    for (input_index, frame) in native_frames.into_iter().enumerate() {
        let symbolized_frame = &symbolized[frame.pc() as usize - 1];
        sink.push_frame(input_index, symbolized_frame.clone());
        if input_index == 0 {
            sink.push_frame(input_index, native_frame("extension_inline"));
        }
    }

    assert_eq!(
        names(sink.finish()),
        ["inner", "extension", "extension_inline", "outer", "main"]
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn unresolved_frames_still_emit_between_insertion_boundaries() {
    use crate::native::{NativeConfig, NativeStackSymbolizer, NativeUnwinderStats};

    let native = complete_stack(
        vec![
            python_runtime_frame("inner_slot"),
            native_frame("unresolved_extension"),
            python_runtime_frame("outer_slot"),
            native_frame("unresolved_main"),
        ],
        vec![0x1000, 0x2000, 0x3000, 0x4000],
    );
    let prepared = prepare_stacks_by_entry_frames(
        vec![python_frame("inner", false), python_frame("outer", true)],
        native.raw,
        &[FrameAddr::new(0x1800), FrameAddr::new(0x3800)],
        true,
    )
    .unwrap();
    let (native_frames, mut sink) = prepared.into_symbolization();
    let config = NativeConfig::default();
    let mut symbolizer = NativeStackSymbolizer::new(std::process::id() as i32, config).unwrap();
    let mut stats = NativeUnwinderStats::default();

    symbolizer.symbolize_frames_into(native_frames, &mut sink, &mut stats);

    assert_eq!(
        names(sink.finish()),
        ["inner", "<unknown>", "outer", "<unknown>"]
    );
}

#[test]
fn filtered_outer_runtime_flushes_duplicate_terminal_boundaries() {
    let native = complete_stack(
        vec![
            python_runtime_frame("inner_slot"),
            python_runtime_frame("outer_slot"),
            python_runtime_frame("runtime_caller"),
        ],
        vec![0x1000, 0x2000, 0x3000],
    );

    let result = merge_test(
        vec![python_frame("inner", false), python_frame("outer", true)],
        native,
        &[FrameAddr::new(0x1800), FrameAddr::new(0x2800)],
        true,
    )
    .unwrap();

    assert_eq!(names(result), ["inner", "outer"]);
}

#[test]
fn runtime_filtering_hides_only_unmatched_internal_frames() {
    let native = complete_stack(
        vec![
            python_runtime_frame("runtime_leaf"),
            python_runtime_frame("python_slot"),
            native_frame("extension"),
            python_runtime_frame("runtime_outer"),
            native_frame("main"),
        ],
        vec![0x1000, 0x2000, 0x3000, 0x4000, 0x5000],
    );

    let result = merge_test(
        vec![python_frame("python", false)],
        native,
        &[FrameAddr::new(0x2080)],
        true,
    )
    .unwrap();

    assert_eq!(names(result), ["python", "extension", "main"]);
}

#[test]
fn runtime_filtering_applies_without_python_frames() {
    let native = complete_stack(
        vec![python_runtime_frame("runtime"), native_frame("extension")],
        vec![0x1000, 0x2000],
    );

    let result = merge_test(Vec::new(), native, &[], true).unwrap();

    assert_eq!(names(result), ["extension"]);
}

#[test]
fn count_mismatches_report_entry_frame_counts() {
    let native = complete_stack(
        vec![native_frame("slot"), native_frame("main")],
        vec![0x1000, 0x2000],
    );
    let python = vec![python_frame("inner", false), python_frame("outer", true)];

    let (error, returned) =
        merge_test(python.clone(), native, &[FrameAddr::new(0x1800)], false).unwrap_err();

    assert_eq!(
        error,
        MergeError::TooManyPythonGroups {
            python_groups: 2,
            entry_frames: 1,
        }
    );
    assert_eq!(returned, python);
}

#[test]
fn an_unmapped_entry_frame_has_its_own_error() {
    let native = complete_stack(
        vec![native_frame("leaf"), native_frame("main")],
        vec![0x2000, 0x3000],
    );
    let python = vec![python_frame("python", false)];

    let (error, returned) =
        merge_test(python.clone(), native, &[FrameAddr::new(0x1800)], false).unwrap_err();

    assert_eq!(error, MergeError::UnmappedEntryFrame { address: 0x1800 });
    assert_eq!(returned, python);
}

#[test]
fn decreasing_stack_pointers_reject_the_mapping() {
    let native = complete_stack(
        vec![native_frame("leaf"), native_frame("caller")],
        vec![0x3000, 0x2000],
    );
    let python = vec![python_frame("python", false)];

    let (error, returned) =
        merge_test(python.clone(), native, &[FrameAddr::new(0x3800)], false).unwrap_err();

    assert_eq!(error, MergeError::UnmappedEntryFrame { address: 0x3800 });
    assert_eq!(returned, python);
}

#[test]
fn zero_stack_pointers_do_not_hide_the_first_mappable_activation() {
    let native = complete_stack(
        vec![
            native_frame("kernel"),
            native_frame("slot"),
            native_frame("main"),
        ],
        vec![0, 0x1000, 0x2000],
    );

    let result = merge_test(
        vec![python_frame("python", false)],
        native,
        &[FrameAddr::new(0x1800)],
        false,
    )
    .unwrap();

    assert_eq!(names(result), ["kernel", "python", "main"]);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn bootstrap_trimming_stops_at_an_inserted_python_group() {
    let native = complete_stack(
        vec![python_runtime_frame("slot"), native_frame("_start")],
        vec![0x1000, 0x2000],
    );

    let result = merge_test(
        vec![python_frame("python", false)],
        native,
        &[FrameAddr::new(0x1800)],
        true,
    )
    .unwrap();

    assert_eq!(names(result), ["python"]);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn bootstrap_trimming_preserves_a_truncated_python_tail() {
    let native = stack(
        vec![
            python_runtime_frame("slot"),
            native_frame("extension"),
            native_frame("_start"),
        ],
        vec![0x1000, 0x2000, 0x3000],
        NativeUnwindStopReason::MaxFrames,
    );

    let result = merge_test(
        vec![python_frame("inner", false), python_frame("outer", true)],
        native,
        &[FrameAddr::new(0x1800), FrameAddr::new(0x3800)],
        true,
    )
    .unwrap();

    assert_eq!(
        names(result),
        ["inner", "extension", TRUNCATED_TAIL, "outer"]
    );
}

#[test]
fn synthetic_python_frames_do_not_create_groups() {
    let native = complete_stack(Vec::new(), Vec::new());

    let result = merge_test(
        vec![
            FrameInfo::synthetic("<native>"),
            python_frame("python", false),
            FrameInfo::synthetic("<GC>"),
        ],
        native,
        &[],
        false,
    )
    .unwrap();

    assert_eq!(names(result), ["python"]);
}
