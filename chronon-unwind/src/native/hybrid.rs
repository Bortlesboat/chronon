//! Hybrid stack merging for Python + Native profiling.
//!
//! This module merges Python stack frames with native (C/C++/Rust) stack frames
//! into a unified hybrid stack trace. We walk native frames from innermost to
//! outermost, substituting Python eval frames with actual Python frames
//! while keeping other native frames (libc, C extensions, etc.) and filtering out
//! internal Python implementation frames.
//!
//! Recognized Python eval frame patterns:
//! - Traditional: `_PyEval_EvalFrameDefault`, `PyEval_EvalFrameDefault`, `PyEval_EvalFrameEx`
//! - Python 3.14+: `_TAIL_CALL_*` (tail-call interpreter, with or without an
//!   LLVM suffix)

use crate::native::{NativeFrame, NativeStack};
use crate::stats::SampleErrorKind;
use crate::types::FrameInfo;
use chronon_process::MergeAlignmentCause;

const TRUNCATED_TAIL: &str = "<truncated tail>";

/// Error that can occur during stack merging.
#[derive(Debug, PartialEq, thiserror::Error)]
pub(crate) enum MergeError {
    /// More Python frame groups than eval frames in native stack.
    /// This indicates the Python stack has frames that cannot be placed.
    #[error("Too many Python frame groups ({python_groups}) for eval frames ({eval_frames})")]
    TooManyPythonFrames {
        python_groups: usize,
        eval_frames: usize,
    },
    /// Fewer Python frame groups than eval frames in native stack.
    /// This indicates missing Python frames that should have been captured.
    #[error("Too few Python frame groups ({python_groups}) for eval frames ({eval_frames})")]
    TooFewPythonFrames {
        python_groups: usize,
        eval_frames: usize,
    },
}

impl MergeError {
    pub(crate) fn error_kind(&self) -> SampleErrorKind {
        match self {
            Self::TooManyPythonFrames { .. } => SampleErrorKind::MergeTooManyPythonFrames,
            Self::TooFewPythonFrames { .. } => SampleErrorKind::MergeTooFewPythonFrames,
        }
    }
}

impl From<MergeError> for MergeAlignmentCause {
    fn from(error: MergeError) -> Self {
        match error {
            MergeError::TooManyPythonFrames {
                python_groups,
                eval_frames,
            } => MergeAlignmentCause::TooManyPythonFrames {
                python_groups,
                eval_frames,
            },
            MergeError::TooFewPythonFrames {
                python_groups,
                eval_frames,
            } => MergeAlignmentCause::TooFewPythonFrames {
                python_groups,
                eval_frames,
            },
        }
    }
}

/// A frame that can be either Python or Native.
#[derive(Debug, Clone)]
pub enum HybridFrame {
    /// A Python frame with source information
    Python(FrameInfo),

    /// A native (C/system) frame
    Native(NativeFrame),
}

/// Count the number of Python frame groups based on `is_entry` boundaries.
///
/// Each group corresponds to one eval frame. The first frame starts a group,
/// and each frame with `is_entry=true` starts a new group.
#[inline]
fn is_synthetic(frame: &FrameInfo) -> bool {
    let name = frame.func_name.as_ref();
    name == "<native>" || name == "<GC>" || name == TRUNCATED_TAIL
}

fn count_python_groups(frames: &[FrameInfo]) -> usize {
    let mut groups = 0;
    let mut first_real = true;

    for frame in frames {
        if is_synthetic(frame) {
            continue;
        }
        if first_real || frame.is_entry {
            groups += 1;
            first_real = false;
        }
    }

    groups
}

/// Count the number of eval frames in the native stack.
fn count_eval_frames(native_stack: &NativeStack) -> usize {
    native_stack
        .frames
        .iter()
        .filter(|f| f.symbol.as_ref().is_some_and(|s| s.is_eval_frame))
        .count()
}

fn real_python_frames(frames: Vec<FrameInfo>) -> impl Iterator<Item = FrameInfo> {
    frames.into_iter().filter(|frame| !is_synthetic(frame))
}

/// Merge Python and native frames into a hybrid stack.
///
/// This implements hybrid stack merging using `is_entry` boundaries:
/// 1. Walk native frames from top (innermost) to bottom (outermost)
/// 2. Keep ALL native frames (no filtering)
/// 3. When encountering _`PyEval_EvalFrameDefault`, substitute with Python frames
///    from current position until the next `is_entry=true` frame
///
/// The `is_entry` flag marks Python frames that immediately follow a native frame
/// (C-to-Python transition). Each _`PyEval_EvalFrameDefault` corresponds to a group
/// of Python frames bounded by `is_entry` markers.
///
/// # Arguments
/// * `python_frames` - Python stack frames (from frame walking, with `is_entry` set). Takes ownership to avoid cloning.
/// * `native_stack` - Native stack (from unwinding). Takes ownership to avoid cloning.
///
/// # Returns
/// * `Ok(Vec<HybridFrame>)` - Successfully merged stack
/// * `Err((MergeError, Vec<FrameInfo>))` - Frame mismatch plus Python frames for fallback
///
/// # Errors
/// Returns `MergeError::TooManyPythonFrames` if there are more Python frame groups
/// than eval frames, or `MergeError::TooFewPythonFrames` if there are fewer.
pub(crate) fn merge_stacks(
    python_frames: Vec<FrameInfo>,
    native_stack: NativeStack,
) -> Result<Vec<HybridFrame>, (MergeError, Vec<FrameInfo>)> {
    // Fast path: no native frames, just wrap Python frames
    if native_stack.is_empty() {
        let frames = real_python_frames(python_frames)
            .map(HybridFrame::Python)
            .collect();
        return Ok(frames);
    }

    // Fast path: no Python frames, just wrap native frames (keep ALL of them)
    if python_frames.is_empty() {
        let frames = native_stack
            .frames
            .into_iter()
            .map(HybridFrame::Native)
            .collect();
        return Ok(frames);
    }

    // Count Python groups and eval frames to validate before merging
    let python_groups = count_python_groups(&python_frames);
    let eval_frames = count_eval_frames(&native_stack);

    // If all Python frames are synthetic markers, treat as native-only.
    if python_groups == 0 {
        let frames = native_stack
            .frames
            .into_iter()
            .map(HybridFrame::Native)
            .collect();
        return Ok(frames);
    }

    if python_groups > eval_frames {
        if eval_frames == 0 && native_stack.is_truncated() {
            let mut output =
                Vec::with_capacity(native_stack.frames.len() + python_frames.len() + 1);
            output.extend(native_stack.frames.into_iter().map(HybridFrame::Native));
            output.push(HybridFrame::Python(FrameInfo::synthetic(TRUNCATED_TAIL)));
            output.extend(real_python_frames(python_frames).map(HybridFrame::Python));
            return Ok(output);
        }

        let fallback = real_python_frames(python_frames).collect();
        return Err((
            MergeError::TooManyPythonFrames {
                python_groups,
                eval_frames,
            },
            fallback,
        ));
    }

    if python_groups < eval_frames {
        let fallback = real_python_frames(python_frames).collect();
        return Err((
            MergeError::TooFewPythonFrames {
                python_groups,
                eval_frames,
            },
            fallback,
        ));
    }

    // Full merge: insert Python frames at each _PyEval_EvalFrameDefault
    // using is_entry boundaries to determine which Python frames belong to each eval frame
    let mut output = Vec::with_capacity(python_frames.len() + native_stack.frames.len());

    // Use a draining iterator so we can move Python frames instead of cloning
    let mut python_drain = real_python_frames(python_frames).peekable();

    for native_frame in native_stack.frames {
        let is_eval = native_frame
            .symbol
            .as_ref()
            .is_some_and(|s| s.is_eval_frame);

        if is_eval {
            // Insert Python frames until we hit the next is_entry=true frame
            // The first Python frame for this eval may or may not have is_entry=true
            // (depends on whether there was a native frame before it in the Python walk)

            // First, add the current Python frame (if any)
            if let Some(pf) = python_drain.next() {
                output.push(HybridFrame::Python(pf));

                // Then add subsequent frames until we hit one with is_entry=true
                // (which belongs to the NEXT eval frame)
                while let Some(next_pf) = python_drain.peek() {
                    if next_pf.is_entry {
                        // This frame belongs to the next eval frame, stop here
                        break;
                    }
                    // Safe: peek() returned Some, so next() must also return Some
                    if let Some(pf) = python_drain.next() {
                        output.push(HybridFrame::Python(pf));
                    }
                }
            }
            // Don't add the eval frame itself - it's replaced by Python frames
            continue;
        }

        // Keep ALL native frames (no filtering)
        output.push(HybridFrame::Native(native_frame));
    }

    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::{NativeSymbol, NativeSymbolFlags, NativeUnwindStopReason, SourceLocation};
    use crate::types::LocationInfo;
    use std::rc::Rc;

    fn make_python_frame(name: &str, file: &str, line: i32) -> FrameInfo {
        make_python_frame_with_entry(name, file, line, false)
    }

    fn make_python_frame_with_entry(
        name: &str,
        file: &str,
        line: i32,
        is_entry: bool,
    ) -> FrameInfo {
        // File paths are short; index+1 fits in u16
        let basename_start = chronon_process::basename_start(file);
        FrameInfo {
            file_name: Rc::from(file),
            location: LocationInfo {
                lineno: line,
                end_lineno: line,
                column: 0,
                end_column: 0,
            },
            func_name: Rc::from(name),
            opcode: None,
            is_entry,
            basename_start,
        }
    }

    fn make_native_frame(name: &str, is_eval_frame: bool) -> NativeFrame {
        NativeFrame {
            pc: 0x1000,
            sp: 0x7fff_0000,
            symbol: Some(
                NativeSymbol::with_flags(
                    name,
                    SourceLocation::default(),
                    "test.so",
                    0,
                    NativeSymbolFlags {
                        is_eval_frame,
                        ..Default::default()
                    },
                )
                .into(),
            ),
            is_python_runtime: is_eval_frame,
            kind: Default::default(),
        }
    }

    fn complete_native_stack(frames: Vec<NativeFrame>) -> NativeStack {
        NativeStack {
            frames,
            stop_reason: NativeUnwindStopReason::Complete,
        }
    }

    fn frame_name(frame: &HybridFrame) -> String {
        match frame {
            HybridFrame::Python(frame) => frame.func_name.to_string(),
            HybridFrame::Native(frame) => frame.symbol.as_ref().map_or_else(
                || format!("<0x{:x}>", frame.pc),
                |symbol| symbol.name.to_string(),
            ),
        }
    }

    fn is_python_frame(frame: &HybridFrame) -> bool {
        matches!(frame, HybridFrame::Python(_))
    }

    fn is_native_frame(frame: &HybridFrame) -> bool {
        matches!(frame, HybridFrame::Native(_))
    }

    fn python_frame_count(stack: &[HybridFrame]) -> usize {
        stack.iter().filter(|frame| is_python_frame(frame)).count()
    }

    fn native_frame_count(stack: &[HybridFrame]) -> usize {
        stack.iter().filter(|frame| is_native_frame(frame)).count()
    }

    #[test]
    fn test_merge_stacks_simple() {
        let python_frames = vec![
            make_python_frame("my_python_func", "test.py", 10),
            make_python_frame("<module>", "test.py", 1),
        ];

        let native_frames = vec![
            make_native_frame("some_c_func", false),
            make_native_frame("_PyEval_EvalFrameDefault", true),
            make_native_frame("main", false),
        ];

        let native_stack = complete_native_stack(native_frames);
        let hybrid = merge_stacks(python_frames, native_stack).unwrap();

        // Expected: some_c_func, my_python_func, <module>, main
        // (_PyEval_EvalFrameDefault is replaced with Python frames)
        assert_eq!(hybrid.len(), 4);
        assert!(is_native_frame(&hybrid[0])); // some_c_func
        assert!(is_python_frame(&hybrid[1])); // my_python_func
        assert!(is_python_frame(&hybrid[2])); // <module>
        assert!(is_native_frame(&hybrid[3])); // main
    }

    #[test]
    fn test_merge_stacks_no_native() {
        let python_frames = vec![make_python_frame("func", "test.py", 10)];
        let native_stack = complete_native_stack(Vec::new());

        let hybrid = merge_stacks(python_frames, native_stack).unwrap();

        assert_eq!(hybrid.len(), 1);
        assert!(is_python_frame(&hybrid[0]));
    }

    #[test]
    fn test_merge_stacks_no_python() {
        let python_frames: Vec<FrameInfo> = vec![];
        let native_frames = vec![
            make_native_frame("malloc", false),
            make_native_frame("main", false),
        ];
        let native_stack = complete_native_stack(native_frames);

        let hybrid = merge_stacks(python_frames, native_stack).unwrap();

        assert_eq!(hybrid.len(), 2);
        assert!(is_native_frame(&hybrid[0]));
        assert!(is_native_frame(&hybrid[1]));
    }

    #[test]
    fn test_merge_stacks_single_group_multiple_frames_succeeds() {
        // 4 Python frames all in one group (no is_entry), 1 eval frame - should succeed
        let python_frames = vec![
            make_python_frame("func1", "test.py", 10),
            make_python_frame("func2", "test.py", 20),
            make_python_frame("func3", "test.py", 30),
            make_python_frame("<module>", "test.py", 1),
        ];

        let native_frames = vec![
            make_native_frame("_PyEval_EvalFrameDefault", true),
            make_native_frame("main", false),
        ];
        let native_stack = complete_native_stack(native_frames);

        let hybrid = merge_stacks(python_frames, native_stack).unwrap();

        // Expected: func1, func2, func3, <module>, main
        // All 4 Python frames should be inserted at the single eval frame
        assert_eq!(python_frame_count(&hybrid), 4);
        assert_eq!(native_frame_count(&hybrid), 1); // main
        assert_eq!(hybrid.len(), 5);

        // Verify order
        assert!(is_python_frame(&hybrid[0])); // func1
        assert!(is_python_frame(&hybrid[1])); // func2
        assert!(is_python_frame(&hybrid[2])); // func3
        assert!(is_python_frame(&hybrid[3])); // <module>
        assert!(is_native_frame(&hybrid[4])); // main
        assert_eq!(frame_name(&hybrid[4]), "main");
    }

    #[test]
    fn test_merge_stacks_too_many_python_groups_errors() {
        // 2 Python frame groups but only 1 eval frame - should error
        let python_frames = vec![
            FrameInfo::synthetic("<native>"),
            make_python_frame("func1", "test.py", 10),
            make_python_frame_with_entry("func2", "test.py", 20, true), // Second group starts
        ];

        let native_frames = vec![
            make_native_frame("_PyEval_EvalFrameDefault", true),
            make_native_frame("main", false),
        ];
        let native_stack = complete_native_stack(native_frames);

        let result = merge_stacks(python_frames, native_stack);

        let (error, fallback) = result.unwrap_err();
        assert_eq!(
            error,
            MergeError::TooManyPythonFrames {
                python_groups: 2,
                eval_frames: 1,
            }
        );
        assert_eq!(fallback.len(), 2);
        assert!(fallback.iter().all(|frame| !frame.is_synthetic()));
    }

    #[test]
    fn test_merge_stacks_fewer_python_groups_than_eval_frames_errors() {
        // 1 Python frame group but 3 eval frames - should error
        let python_frames = vec![make_python_frame("only_func", "test.py", 10)];

        let native_frames = vec![
            make_native_frame("_PyEval_EvalFrameDefault", true),
            make_native_frame("c_callback", false),
            make_native_frame("_PyEval_EvalFrameDefault", true),
            make_native_frame("another_callback", false),
            make_native_frame("_PyEval_EvalFrameDefault", true),
            make_native_frame("main", false),
        ];
        let native_stack = complete_native_stack(native_frames);

        let result = merge_stacks(python_frames, native_stack);

        assert!(result.is_err());
        assert_eq!(
            result.unwrap_err().0,
            MergeError::TooFewPythonFrames {
                python_groups: 1,
                eval_frames: 3,
            }
        );
    }

    #[test]
    fn test_merge_stacks_zero_python_frames_multiple_eval_frames() {
        // 0 Python frames, multiple eval frames - fast path, keeps all native
        let python_frames: Vec<FrameInfo> = vec![];

        let native_frames = vec![
            make_native_frame("_PyEval_EvalFrameDefault", true),
            make_native_frame("c_func", false),
            make_native_frame("_PyEval_EvalFrameDefault", true),
            make_native_frame("main", false),
        ];
        let native_stack = complete_native_stack(native_frames);

        let hybrid = merge_stacks(python_frames, native_stack).unwrap();

        // Fast path: no Python frames, all native frames kept
        // Note: This is the fast path - it keeps ALL native frames including eval frames
        assert_eq!(native_frame_count(&hybrid), 4);
        assert_eq!(hybrid.len(), 4);
    }

    #[test]
    fn test_merge_stacks_multiple_eval_with_is_entry_boundaries() {
        // Multiple eval frames with proper is_entry boundaries
        // This simulates: C -> Python(3 frames) -> C callback -> Python(2 frames)
        let python_frames = vec![
            make_python_frame_with_entry("py_func1", "a.py", 10, true), // Entry from first eval
            make_python_frame_with_entry("py_func2", "a.py", 20, false),
            make_python_frame_with_entry("py_func3", "a.py", 30, false),
            make_python_frame_with_entry("py_callback", "b.py", 100, true), // Entry from second eval
            make_python_frame_with_entry("py_inner", "b.py", 110, false),
        ];

        let native_frames = vec![
            make_native_frame("_PyEval_EvalFrameDefault", true), // First eval
            make_native_frame("c_callback", false),
            make_native_frame("_PyEval_EvalFrameDefault", true), // Second eval
            make_native_frame("main", false),
        ];
        let native_stack = complete_native_stack(native_frames);

        let hybrid = merge_stacks(python_frames, native_stack).unwrap();

        // Expected order:
        // py_func1, py_func2, py_func3, c_callback, py_callback, py_inner, main
        assert_eq!(hybrid.len(), 7);
        assert_eq!(python_frame_count(&hybrid), 5);
        assert_eq!(native_frame_count(&hybrid), 2);

        // First group of Python frames (first eval)
        assert_eq!(frame_name(&hybrid[0]), "py_func1");
        assert_eq!(frame_name(&hybrid[1]), "py_func2");
        assert_eq!(frame_name(&hybrid[2]), "py_func3");

        // C callback
        assert_eq!(frame_name(&hybrid[3]), "c_callback");

        // Second group of Python frames (second eval)
        assert_eq!(frame_name(&hybrid[4]), "py_callback");
        assert_eq!(frame_name(&hybrid[5]), "py_inner");

        // Main
        assert_eq!(frame_name(&hybrid[6]), "main");
    }

    #[test]
    fn test_merge_stacks_filters_synthetic_native_marker() {
        // <native> synthetic frames should be filtered out
        let python_frames = vec![
            make_python_frame("real_func", "test.py", 10),
            make_python_frame("<native>", "", 0), // Synthetic marker - should be removed
            make_python_frame("another_func", "test.py", 20),
        ];

        let native_frames = vec![
            make_native_frame("_PyEval_EvalFrameDefault", true),
            make_native_frame("main", false),
        ];
        let native_stack = complete_native_stack(native_frames);

        let hybrid = merge_stacks(python_frames, native_stack).unwrap();

        // <native> should be filtered out
        assert_eq!(python_frame_count(&hybrid), 2);
        for frame in &hybrid {
            if is_python_frame(frame) {
                assert_ne!(frame_name(frame), "<native>");
            }
        }
    }

    #[test]
    fn test_merge_stacks_filters_synthetic_gc_marker() {
        // <GC> synthetic frames should be filtered out
        let python_frames = vec![
            make_python_frame("real_func", "test.py", 10),
            make_python_frame("<GC>", "", 0), // GC marker - should be removed
            make_python_frame("another_func", "test.py", 20),
        ];

        let native_frames = vec![
            make_native_frame("_PyEval_EvalFrameDefault", true),
            make_native_frame("main", false),
        ];
        let native_stack = complete_native_stack(native_frames);

        let hybrid = merge_stacks(python_frames, native_stack).unwrap();

        // <GC> should be filtered out
        assert_eq!(python_frame_count(&hybrid), 2);
        for frame in &hybrid {
            if is_python_frame(frame) {
                assert_ne!(frame_name(frame), "<GC>");
            }
        }
    }

    #[test]
    fn test_merge_stacks_only_synthetic_python_is_native_only() {
        // Synthetic markers should be ignored completely, yielding native-only stack.
        let python_frames = vec![
            make_python_frame("<native>", "", 0),
            make_python_frame("<GC>", "", 0),
        ];

        let native_frames = vec![
            make_native_frame("_PyEval_EvalFrameDefault", true),
            make_native_frame("main", false),
        ];
        let native_stack = complete_native_stack(native_frames);

        let hybrid = merge_stacks(python_frames, native_stack).unwrap();

        // Native-only fast path after synthetic filtering.
        assert_eq!(python_frame_count(&hybrid), 0);
        assert_eq!(native_frame_count(&hybrid), 2);
        assert_eq!(frame_name(&hybrid[0]), "_PyEval_EvalFrameDefault");
        assert_eq!(frame_name(&hybrid[1]), "main");
    }

    #[test]
    fn test_merge_stacks_tail_call_interpreter() {
        // Python 3.14 uses _TAIL_CALL_*.llvm.* patterns
        let python_frames = vec![
            make_python_frame("func1", "test.py", 10),
            make_python_frame("func2", "test.py", 20),
        ];

        let native_frames = vec![
            make_native_frame("_TAIL_CALL_BINARY_OP.llvm.1234567890", true),
            make_native_frame("main", false),
        ];
        let native_stack = complete_native_stack(native_frames);

        let hybrid = merge_stacks(python_frames, native_stack).unwrap();

        // Tail call frame should be replaced with Python frames
        assert_eq!(python_frame_count(&hybrid), 2);
        assert_eq!(native_frame_count(&hybrid), 1); // only main
        assert_eq!(frame_name(&hybrid[0]), "func1");
        assert_eq!(frame_name(&hybrid[1]), "func2");
        assert_eq!(frame_name(&hybrid[2]), "main");
    }

    #[test]
    fn test_merge_stacks_python_groups_without_eval_frames_error() {
        // When there are Python frames but no eval frames, should error
        let python_frames = vec![
            make_python_frame("func1", "test.py", 10),
            make_python_frame("func2", "test.py", 20),
        ];

        let native_frames = vec![
            make_native_frame("malloc", false),
            make_native_frame("some_c_func", false),
            make_native_frame("main", false),
        ];
        let native_stack = complete_native_stack(native_frames);

        let result = merge_stacks(python_frames, native_stack);

        assert!(result.is_err());
        assert_eq!(
            result.unwrap_err().0,
            MergeError::TooManyPythonFrames {
                python_groups: 1,
                eval_frames: 0,
            }
        );
    }

    #[test]
    fn test_incomplete_native_stack_without_eval_frames_keeps_both_stacks() {
        let python_frames = vec![
            make_python_frame("inner_python", "test.py", 20),
            make_python_frame("outer_python", "test.py", 10),
        ];
        let native_stack = NativeStack {
            frames: vec![make_native_frame("numba_jit_code", false)],
            stop_reason: NativeUnwindStopReason::FramehopError(
                crate::native::NativeFramehopErrorKind::FramepointerUnwindingMovedBackwards,
            ),
        };

        let hybrid = merge_stacks(python_frames, native_stack).unwrap();

        assert_eq!(
            hybrid.iter().map(frame_name).collect::<Vec<_>>(),
            [
                "numba_jit_code",
                TRUNCATED_TAIL,
                "inner_python",
                "outer_python",
            ]
        );
        let HybridFrame::Python(marker) = &hybrid[1] else {
            panic!("truncation marker should be a Python frame");
        };
        assert!(marker.is_synthetic());
    }

    #[test]
    fn test_max_frames_fallback_filters_synthetic_python_frames() {
        let python_frames = vec![
            make_python_frame("<native>", "", 0),
            make_python_frame("py_func", "test.py", 10),
            make_python_frame("<GC>", "", 0),
        ];
        let native_stack = NativeStack {
            frames: vec![make_native_frame("jit_code", false)],
            stop_reason: NativeUnwindStopReason::MaxFrames,
        };

        let hybrid = merge_stacks(python_frames, native_stack).unwrap();

        assert_eq!(
            hybrid.iter().map(frame_name).collect::<Vec<_>>(),
            ["jit_code", TRUNCATED_TAIL, "py_func"]
        );
    }

    #[test]
    fn test_incomplete_native_stack_with_an_eval_frame_still_errors() {
        let python_frames = vec![
            make_python_frame("first_group", "test.py", 10),
            make_python_frame_with_entry("second_group", "test.py", 20, true),
        ];
        let native_stack = NativeStack {
            frames: vec![make_native_frame("_PyEval_EvalFrameDefault", true)],
            stop_reason: NativeUnwindStopReason::FramehopError(
                crate::native::NativeFramehopErrorKind::DidNotAdvance,
            ),
        };

        assert_eq!(
            merge_stacks(python_frames, native_stack).unwrap_err().0,
            MergeError::TooManyPythonFrames {
                python_groups: 2,
                eval_frames: 1,
            }
        );
    }

    #[test]
    fn test_merge_stacks_eval_frame_at_different_positions() {
        // Test eval frame at start, middle, and end of native stack
        let python_frames = vec![make_python_frame("py_func", "test.py", 10)];

        // Eval at start
        let native_frames = vec![
            make_native_frame("_PyEval_EvalFrameDefault", true),
            make_native_frame("malloc", false),
            make_native_frame("main", false),
        ];
        let native_stack = complete_native_stack(native_frames);
        let hybrid = merge_stacks(python_frames, native_stack).unwrap();
        assert_eq!(frame_name(&hybrid[0]), "py_func");
        assert_eq!(frame_name(&hybrid[1]), "malloc");

        // Eval at end
        let python_frames = vec![make_python_frame("py_func", "test.py", 10)];
        let native_frames = vec![
            make_native_frame("malloc", false),
            make_native_frame("main", false),
            make_native_frame("_PyEval_EvalFrameDefault", true),
        ];
        let native_stack = complete_native_stack(native_frames);
        let hybrid = merge_stacks(python_frames, native_stack).unwrap();
        assert_eq!(frame_name(&hybrid[0]), "malloc");
        assert_eq!(frame_name(&hybrid[1]), "main");
        assert_eq!(frame_name(&hybrid[2]), "py_func");
    }

    #[test]
    fn test_merge_stacks_consecutive_eval_frames() {
        // Multiple consecutive eval frames (rare but possible)
        let python_frames = vec![
            make_python_frame("func1", "a.py", 10),
            make_python_frame_with_entry("func2", "b.py", 20, true),
        ];

        let native_frames = vec![
            make_native_frame("_PyEval_EvalFrameDefault", true),
            make_native_frame("_PyEval_EvalFrameDefault", true), // Consecutive
            make_native_frame("main", false),
        ];
        let native_stack = complete_native_stack(native_frames);

        let hybrid = merge_stacks(python_frames, native_stack).unwrap();

        // func1 goes with first eval, func2 with second eval
        assert_eq!(hybrid.len(), 3);
        assert_eq!(frame_name(&hybrid[0]), "func1");
        assert_eq!(frame_name(&hybrid[1]), "func2");
        assert_eq!(frame_name(&hybrid[2]), "main");
    }

    #[test]
    fn test_count_python_groups() {
        // Empty frames = 0 groups
        assert_eq!(count_python_groups(&[]), 0);

        // Single frame = 1 group
        let frames = vec![make_python_frame("f1", "a.py", 1)];
        assert_eq!(count_python_groups(&frames), 1);

        // Multiple frames, no is_entry = 1 group
        let frames = vec![
            make_python_frame("f1", "a.py", 1),
            make_python_frame("f2", "a.py", 2),
            make_python_frame("f3", "a.py", 3),
        ];
        assert_eq!(count_python_groups(&frames), 1);

        // Multiple frames with is_entry = multiple groups
        let frames = vec![
            make_python_frame_with_entry("f1", "a.py", 1, true),
            make_python_frame_with_entry("f2", "a.py", 2, false),
            make_python_frame_with_entry("f3", "a.py", 3, true), // New group
            make_python_frame_with_entry("f4", "a.py", 4, false),
        ];
        assert_eq!(count_python_groups(&frames), 2);

        // First frame's is_entry doesn't add extra group
        let frames = vec![
            make_python_frame_with_entry("f1", "a.py", 1, true),
            make_python_frame_with_entry("f2", "a.py", 2, true),
            make_python_frame_with_entry("f3", "a.py", 3, true),
        ];
        assert_eq!(count_python_groups(&frames), 3);

        // Synthetic markers don't count
        let frames = vec![
            make_python_frame("<native>", "", 0),
            make_python_frame(TRUNCATED_TAIL, "", 0),
            make_python_frame("f1", "a.py", 1),
        ];
        assert_eq!(count_python_groups(&frames), 1);
    }

    #[test]
    fn test_count_eval_frames() {
        // Empty stack = 0 eval frames
        let stack = complete_native_stack(Vec::new());
        assert_eq!(count_eval_frames(&stack), 0);

        // No eval frames
        let frames = vec![
            make_native_frame("malloc", false),
            make_native_frame("main", false),
        ];
        let stack = complete_native_stack(frames);
        assert_eq!(count_eval_frames(&stack), 0);

        // One eval frame
        let frames = vec![
            make_native_frame("malloc", false),
            make_native_frame("_PyEval_EvalFrameDefault", true),
            make_native_frame("main", false),
        ];
        let stack = complete_native_stack(frames);
        assert_eq!(count_eval_frames(&stack), 1);

        // Multiple eval frames
        let frames = vec![
            make_native_frame("_PyEval_EvalFrameDefault", true),
            make_native_frame("c_callback", false),
            make_native_frame("_PyEval_EvalFrameDefault", true),
            make_native_frame("main", false),
        ];
        let stack = complete_native_stack(frames);
        assert_eq!(count_eval_frames(&stack), 2);
    }
}
