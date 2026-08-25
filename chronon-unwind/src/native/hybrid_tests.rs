use super::*;
use crate::native::{
    NativeFrameResolution, NativeSymbol, NativeSymbolFlags, NativeUnwindStopReason, SourceLocation,
};
use crate::types::LocationInfo;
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

fn native_frame(
    name: &str,
    is_python_runtime: bool,
    should_ignore: bool,
    symbol_claims_eval: bool,
) -> NativeFrame {
    NativeFrame {
        pc: 0x1000,
        resolution: NativeFrameResolution::Symbol(
            NativeSymbol::with_flags(
                name,
                SourceLocation::default(),
                "test.so",
                0,
                NativeSymbolFlags {
                    is_eval_frame: symbol_claims_eval,
                    is_python_runtime: should_ignore,
                },
            )
            .into(),
        ),
        is_python_runtime,
        kind: Default::default(),
    }
}

fn stack(
    frames: Vec<NativeFrame>,
    stack_pointers: Vec<u64>,
    stop_reason: NativeUnwindStopReason,
) -> NativeStack {
    NativeStack::with_stack_pointers(frames, stack_pointers, stop_reason)
}

fn complete_stack(frames: Vec<NativeFrame>, stack_pointers: Vec<u64>) -> NativeStack {
    stack(frames, stack_pointers, NativeUnwindStopReason::Complete)
}

fn frame_name(frame: &HybridFrame) -> &str {
    match frame {
        HybridFrame::Python(frame) => &frame.func_name,
        HybridFrame::Native(frame) => frame.symbol().map_or("<unknown>", |symbol| &symbol.name),
    }
}

fn names(result: MergeSuccess) -> Vec<String> {
    result
        .into_frames()
        .iter()
        .map(frame_name)
        .map(str::to_owned)
        .collect()
}

#[test]
fn entry_address_selects_the_slot_even_when_symbols_disagree() {
    let native = complete_stack(
        vec![
            native_frame("symbol_claims_eval", true, true, true),
            native_frame("ordinary_symbol", false, false, false),
            native_frame("main", false, false, false),
        ],
        vec![0x1000, 0x2000, 0x3000],
    );

    let result = merge_stacks_by_entry_frames(
        vec![python_frame("python", false)],
        native,
        &[FrameAddr::new(0x2080)],
        false,
    )
    .unwrap();

    assert_eq!(names(result), ["symbol_claims_eval", "python", "main"]);
}

#[test]
fn replacing_an_activation_removes_all_of_its_inline_frames() {
    let native = complete_stack(
        vec![
            native_frame("inline_inner", false, false, false),
            native_frame("inline_outer", false, false, false),
            native_frame("main", false, false, false),
        ],
        vec![0x2000, 0x2000, 0x3000],
    );

    let result = merge_stacks_by_entry_frames(
        vec![python_frame("python", false)],
        native,
        &[FrameAddr::new(0x2080)],
        false,
    )
    .unwrap();

    assert_eq!(names(result), ["python", "main"]);
}

#[test]
fn truncated_native_prefix_keeps_all_python_frames() {
    let native = stack(
        vec![native_frame("jit_leaf", false, false, false)],
        vec![0x1000],
        NativeUnwindStopReason::MaxFrames,
    );

    let result = merge_stacks_by_entry_frames(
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
            native_frame("leaf_slot", false, false, false),
            native_frame("extension", false, false, false),
            native_frame("truncated_at", false, false, false),
        ],
        vec![0x1000, 0x2000, 0x3000],
        NativeUnwindStopReason::MaxFrames,
    );

    let result = merge_stacks_by_entry_frames(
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
fn multiple_groups_keep_native_frames_between_activations() {
    let native = complete_stack(
        vec![
            native_frame("inner_slot", true, true, false),
            native_frame("extension", false, false, false),
            native_frame("outer_slot", true, true, false),
            native_frame("main", false, false, false),
        ],
        vec![0x1000, 0x2000, 0x3000, 0x4000],
    );

    let result = merge_stacks_by_entry_frames(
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
fn runtime_filtering_hides_only_unmatched_internal_frames() {
    let native = complete_stack(
        vec![
            native_frame("runtime_leaf", true, true, false),
            native_frame("python_slot", true, true, false),
            native_frame("extension", false, false, false),
            native_frame("runtime_outer", true, true, false),
            native_frame("main", false, false, false),
        ],
        vec![0x1000, 0x2000, 0x3000, 0x4000, 0x5000],
    );

    let result = merge_stacks_by_entry_frames(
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
        vec![
            native_frame("runtime", true, true, false),
            native_frame("extension", false, false, false),
        ],
        vec![0x1000, 0x2000],
    );

    let result = merge_stacks_by_entry_frames(Vec::new(), native, &[], true).unwrap();

    assert_eq!(names(result), ["extension"]);
}

#[test]
fn count_mismatches_report_entry_frame_counts() {
    let native = complete_stack(
        vec![
            native_frame("slot", false, false, false),
            native_frame("main", false, false, false),
        ],
        vec![0x1000, 0x2000],
    );
    let python = vec![python_frame("inner", false), python_frame("outer", true)];

    let (error, returned) =
        merge_stacks_by_entry_frames(python.clone(), native, &[FrameAddr::new(0x1800)], false)
            .unwrap_err();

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
        vec![
            native_frame("leaf", false, false, false),
            native_frame("main", false, false, false),
        ],
        vec![0x2000, 0x3000],
    );
    let python = vec![python_frame("python", false)];

    let (error, returned) =
        merge_stacks_by_entry_frames(python.clone(), native, &[FrameAddr::new(0x1800)], false)
            .unwrap_err();

    assert_eq!(error, MergeError::UnmappedEntryFrame { address: 0x1800 });
    assert_eq!(returned, python);
}

#[test]
fn synthetic_python_frames_do_not_create_groups() {
    let native = NativeStack::with_stop_reason(Vec::new(), NativeUnwindStopReason::Complete);

    let result = merge_stacks_by_entry_frames(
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
