use super::*;
use crate::native::{NativeFrameResolution, NativeSymbol, NativeUnwindStopReason, SourceLocation};
use chronon_native_engine::RawNativeFrame;
use chronon_python_engine::LocationInfo;
use std::rc::Rc;

fn python_frame(name: &str, starts_group: bool) -> FrameInfo {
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
        entry_frame: if starts_group {
            EntryFrameState::PENDING
        } else {
            EntryFrameState::NONE
        },
        basename_start: 0,
    }
}

fn native_frame_with_runtime(name: &str, is_python_runtime: bool) -> NativeFrame {
    let symbol = if is_python_runtime {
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
    native_frame_with_runtime(name, false)
}

fn python_runtime_frame(name: &str) -> NativeFrame {
    native_frame_with_runtime(name, true)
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
            RawNativeFrame::new(frame.pc, stack_pointer, frame.is_python_runtime)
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
    mut python_frames: Vec<FrameInfo>,
    native_stack: TestNativeStack,
    entry_addresses: &[FrameAddr],
    hide_python_runtime: bool,
) -> Result<Vec<HybridFrame>, (MergeAlignmentCause, Vec<FrameInfo>)> {
    bind_entry_frames(&mut python_frames, entry_addresses);
    let TestNativeStack { raw, symbolized } = native_stack;
    let mut boundaries = Vec::new();
    let (native_frames, truncated) = match plan_hybrid_merge(
        &mut python_frames,
        raw,
        hide_python_runtime,
        &mut boundaries,
    ) {
        Ok(plan) => plan,
        Err(error) => return Err((error, python_frames)),
    };
    let (native_frames, mut sink) = prepared_merge(
        python_frames.drain(..),
        native_frames,
        boundaries.drain(..),
        truncated,
    );
    sink.reserve_frames(native_frames.len());
    for (input_index, frame) in native_frames.into_iter().enumerate() {
        sink.push_frame(input_index, symbolized[frame.pc() as usize - 1].clone());
    }
    let frames = sink.finish();
    assert!(python_frames.is_empty());
    assert!(boundaries.is_empty());
    assert!(frames.iter().all(|frame| {
        matches!(frame, HybridFrame::Native(_))
            || matches!(frame, HybridFrame::Python(frame) if frame.entry_frame == EntryFrameState::NONE)
    }));
    Ok(frames)
}

fn bind_entry_frames(frames: &mut [FrameInfo], addresses: &[FrameAddr]) {
    let mut addresses = addresses.iter().copied();
    let mut first_real = true;
    for frame in frames.iter_mut() {
        let real = !frame.is_synthetic();
        let starts_group = real && (first_real || frame.entry_frame.is_pending());
        first_real &= !real;
        if starts_group {
            frame.entry_frame = addresses
                .next()
                .map_or(EntryFrameState::PENDING, EntryFrameState::complete);
        }
    }
    assert!(addresses.next().is_none(), "too many test entry addresses");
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
        &[FrameAddr::new(0x2000)],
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
fn nested_interpreter_labels_follow_the_native_frames_of_their_segment() {
    let native = complete_stack(
        vec![
            python_runtime_frame("inner_slot"),
            native_frame("inner_extension"),
            python_runtime_frame("middle_slot"),
            native_frame("middle_extension"),
            python_runtime_frame("outer_slot"),
            native_frame("native_caller"),
        ],
        vec![0x1000, 0x2000, 0x3000, 0x4000, 0x5000, 0x6000],
    );

    let result = merge_test(
        vec![
            python_frame("inner", false),
            FrameInfo::synthetic("<interpreter 2>"),
            python_frame("middle", true),
            FrameInfo::synthetic("<interpreter 1>"),
            python_frame("outer", true),
            FrameInfo::synthetic("<interpreter 0>"),
        ],
        native,
        &[
            FrameAddr::new(0x1800),
            FrameAddr::new(0x3800),
            FrameAddr::new(0x5800),
        ],
        true,
    )
    .unwrap();

    assert_eq!(
        names(result),
        [
            "inner",
            "inner_extension",
            "<interpreter 2>",
            "middle",
            "middle_extension",
            "<interpreter 1>",
            "outer",
            "<interpreter 0>",
            "native_caller",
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
    let mut python = vec![python_frame("inner", false), python_frame("outer", true)];
    bind_entry_frames(
        &mut python,
        &[FrameAddr::new(0x1800), FrameAddr::new(0x3800)],
    );
    let (native_frames, mut sink) = prepare_hybrid_merge(python, raw, true).unwrap();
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

#[test]
fn unresolved_frames_still_emit_between_insertion_boundaries() {
    use crate::native::NativeUnwinderStats;
    use chronon_native_engine::{NativeConfig, NativeStackSymbolizer};

    let native = complete_stack(
        vec![
            python_runtime_frame("inner_slot"),
            native_frame("unresolved_extension"),
            python_runtime_frame("outer_slot"),
            native_frame("unresolved_main"),
        ],
        vec![0x1000, 0x2000, 0x3000, 0x4000],
    );
    let mut python = vec![python_frame("inner", false), python_frame("outer", true)];
    bind_entry_frames(
        &mut python,
        &[FrameAddr::new(0x1800), FrameAddr::new(0x3800)],
    );
    let (native_frames, mut sink) = prepare_hybrid_merge(python, native.raw, true).unwrap();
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
fn incomplete_entry_metadata_is_rejected() {
    let native = complete_stack(
        vec![native_frame("slot"), native_frame("main")],
        vec![0x1000, 0x2000],
    );
    let python = vec![python_frame("inner", false), python_frame("outer", true)];

    let (error, returned) = merge_test(python, native, &[], false).unwrap_err();

    assert_eq!(error, MergeAlignmentCause::MissingEntryFrame);
    assert_eq!(
        names(returned.into_iter().map(HybridFrame::Python).collect()),
        ["inner", "outer"]
    );
}

#[test]
fn an_unmapped_entry_frame_has_its_own_error() {
    let native = complete_stack(
        vec![native_frame("leaf"), native_frame("main")],
        vec![0x2000, 0x3000],
    );
    let python = vec![python_frame("python", false)];
    let mut expected = python.clone();
    bind_entry_frames(&mut expected, &[FrameAddr::new(0x1800)]);

    let (error, returned) =
        merge_test(python, native, &[FrameAddr::new(0x1800)], false).unwrap_err();

    assert_eq!(
        error,
        MergeAlignmentCause::UnmappedEntryFrame { address: 0x1800 }
    );
    assert_eq!(returned, expected);
}

#[test]
fn entry_beyond_a_complete_native_stack_is_unmapped() {
    let native = complete_stack(
        vec![native_frame("leaf"), native_frame("main")],
        vec![0x1000, 0x2000],
    );
    let python = vec![python_frame("python", false)];

    let (error, _) = merge_test(python, native, &[FrameAddr::new(0x2800)], false).unwrap_err();

    assert_eq!(
        error,
        MergeAlignmentCause::UnmappedEntryFrame { address: 0x2800 }
    );
}

#[test]
fn decreasing_stack_pointers_reject_the_mapping() {
    let native = complete_stack(
        vec![native_frame("leaf"), native_frame("caller")],
        vec![0x3000, 0x2000],
    );
    let python = vec![python_frame("python", false)];
    let mut expected = python.clone();
    bind_entry_frames(&mut expected, &[FrameAddr::new(0x3800)]);

    let (error, returned) =
        merge_test(python, native, &[FrameAddr::new(0x3800)], false).unwrap_err();

    assert_eq!(
        error,
        MergeAlignmentCause::UnmappedEntryFrame { address: 0x3800 }
    );
    assert_eq!(returned, expected);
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

#[test]
fn bootstrap_suffix_is_trimmed_after_structural_merge() {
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
fn import_marker_stays_with_the_following_python_group() {
    let native = complete_stack(
        vec![
            python_runtime_frame("inner slot"),
            native_frame("extension"),
            python_runtime_frame("outer slot"),
            native_frame("main"),
        ],
        vec![0x1000, 0x2000, 0x3000, 0x4000],
    );

    let result = merge_test(
        vec![
            python_frame("inner", false),
            FrameInfo::synthetic("<import package>"),
            python_frame("outer", true),
        ],
        native,
        &[FrameAddr::new(0x1800), FrameAddr::new(0x3800)],
        true,
    )
    .unwrap();

    assert_eq!(
        names(result),
        ["inner", "extension", "<import package>", "outer", "main"]
    );
}

#[test]
fn terminal_import_marker_stays_before_the_native_caller() {
    let native = complete_stack(
        vec![python_runtime_frame("slot"), native_frame("main")],
        vec![0x1000, 0x2000],
    );

    let result = merge_test(
        vec![
            python_frame("python", false),
            FrameInfo::synthetic("<import package>"),
        ],
        native,
        &[FrameAddr::new(0x1800)],
        true,
    )
    .unwrap();

    assert_eq!(names(result), ["python", "<import package>", "main"]);
}
