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
use crate::MergeAlignmentCause;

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

#[inline]
fn is_synthetic(frame: &FrameInfo) -> bool {
    let name = frame.func_name.as_ref();
    name == "<native>" || name == "<GC>" || name == TRUNCATED_TAIL
}

/// Count Python frame groups and report whether the first frame starts at an entry boundary.
fn python_group_info(frames: &[FrameInfo]) -> (usize, bool) {
    let mut frames = frames.iter().filter(|frame| !is_synthetic(frame));
    let Some(first) = frames.next() else {
        return (0, false);
    };
    (
        1 + frames.filter(|frame| frame.is_entry).count(),
        first.is_entry,
    )
}

#[inline]
fn is_eval_frame(frame: &NativeFrame) -> bool {
    frame.symbol().is_some_and(|symbol| symbol.is_eval_frame)
}

/// Count the number of eval frames in the native stack.
fn count_eval_frames(native_stack: &NativeStack) -> usize {
    native_stack
        .frames
        .iter()
        .filter(|frame| is_eval_frame(frame))
        .count()
}

fn real_python_frames(frames: Vec<FrameInfo>) -> impl Iterator<Item = FrameInfo> {
    frames.into_iter().filter(|frame| !is_synthetic(frame))
}

fn can_skip_leaf_eval(native_stack: &NativeStack) -> bool {
    // This can happen during C-to-Python entry: the native stack has entered
    // the evaluator, but CPython has not linked the new interpreter frame into
    // tstate->current_frame yet, so the Python walk still starts at its caller.
    // The caller found exactly one extra native eval. If a complete stack starts
    // with two adjacent evals, the extra one must be the leaf: Python's frame
    // chain cannot omit a group from the middle. The second eval therefore
    // anchors the first visible Python group.
    // Safe shape: native [extra leaf eval, eval for first Python group, ...]
    // and Python [first group, ...].
    // Ambiguous shape: native [eval, C frame, eval, ...] and Python
    // [first group, ...]. Nothing proves that the first eval is extra.
    // A truncated stack is ambiguous for the same reason.
    !native_stack.is_truncated()
        && native_stack
            .frames
            .get(..2)
            .is_some_and(|frames| frames.iter().all(is_eval_frame))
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

    let (python_groups, first_python_is_entry) = python_group_info(&python_frames);

    // If all Python frames are synthetic markers, treat as native-only.
    if python_groups == 0 {
        let frames = native_stack
            .frames
            .into_iter()
            .map(HybridFrame::Native)
            .collect();
        return Ok(frames);
    }

    let eval_frames = count_eval_frames(&native_stack);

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

    let mut skip_first_eval = match eval_frames - python_groups {
        0 => false,
        1 if first_python_is_entry || can_skip_leaf_eval(&native_stack) => true,
        _ => {
            let fallback = real_python_frames(python_frames).collect();
            return Err((
                MergeError::TooFewPythonFrames {
                    python_groups,
                    eval_frames,
                },
                fallback,
            ));
        }
    };

    // Full merge: insert Python frames at each _PyEval_EvalFrameDefault
    // using is_entry boundaries to determine which Python frames belong to each eval frame
    let mut output = Vec::with_capacity(python_frames.len() + native_stack.frames.len());

    // Use a draining iterator so we can move Python frames instead of cloning
    let mut python_drain = real_python_frames(python_frames).peekable();

    for native_frame in native_stack.frames {
        if is_eval_frame(&native_frame) {
            if skip_first_eval {
                skip_first_eval = false;
                continue;
            }

            if let Some(frame) = python_drain.next() {
                output.push(HybridFrame::Python(frame));
                while let Some(frame) = python_drain.next_if(|frame| !frame.is_entry) {
                    output.push(HybridFrame::Python(frame));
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
#[path = "hybrid_tests.rs"]
mod tests;
