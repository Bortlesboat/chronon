//! Hybrid Python/native stack merging.
//!
//! Each `_PyEntryFrame` address identifies the native activation that owns one
//! Python frame group. Symbols only control which runtime frames are displayed.

use crate::native::{NativeFrame, NativeStack};
use crate::stats::SampleErrorKind;
use crate::types::FrameInfo;
use crate::MergeAlignmentCause;
use chronon_python_engine::FrameAddr;

const TRUNCATED_TAIL: &str = "<truncated tail>";

#[derive(Debug, PartialEq, thiserror::Error)]
pub(crate) enum MergeError {
    #[error("too many Python frame groups ({python_groups}) for entry frames ({entry_frames})")]
    TooManyPythonGroups {
        python_groups: usize,
        entry_frames: usize,
    },
    #[error("too few Python frame groups ({python_groups}) for entry frames ({entry_frames})")]
    TooFewPythonGroups {
        python_groups: usize,
        entry_frames: usize,
    },
    #[error("entry frame 0x{address:x} is outside the captured native stack")]
    UnmappedEntryFrame { address: usize },
}

impl MergeError {
    pub(crate) fn error_kind(&self) -> SampleErrorKind {
        match self {
            Self::TooManyPythonGroups { .. } => SampleErrorKind::MergeTooManyPythonGroups,
            Self::TooFewPythonGroups { .. } => SampleErrorKind::MergeTooFewPythonGroups,
            Self::UnmappedEntryFrame { .. } => SampleErrorKind::MergeUnmappedEntryFrame,
        }
    }
}

impl From<MergeError> for MergeAlignmentCause {
    fn from(error: MergeError) -> Self {
        match error {
            MergeError::TooManyPythonGroups {
                python_groups,
                entry_frames,
            } => Self::TooManyPythonGroups {
                python_groups,
                entry_frames,
            },
            MergeError::TooFewPythonGroups {
                python_groups,
                entry_frames,
            } => Self::TooFewPythonGroups {
                python_groups,
                entry_frames,
            },
            MergeError::UnmappedEntryFrame { address } => Self::UnmappedEntryFrame { address },
        }
    }
}

#[derive(Debug, Clone)]
pub enum HybridFrame {
    Python(FrameInfo),
    Native(NativeFrame),
}

#[inline]
fn is_synthetic(frame: &FrameInfo) -> bool {
    matches!(
        frame.func_name.as_ref(),
        "<native>" | "<GC>" | TRUNCATED_TAIL
    )
}

fn python_group_count(frames: &[FrameInfo]) -> usize {
    usize::from(!frames.is_empty()) + frames.iter().skip(1).filter(|frame| frame.is_entry).count()
}

enum EntryFrameSlots {
    Complete(Vec<u64>),
    Truncated(Vec<u64>),
}

fn entry_frame_stack_pointers(
    native_stack: &NativeStack,
    entry_frame_addrs: &[FrameAddr],
) -> std::result::Result<EntryFrameSlots, FrameAddr> {
    let mut pointers = native_stack
        .stack_pointers()
        .iter()
        .copied()
        .filter(|pointer| *pointer != 0);
    let Some(mut lower) = pointers.next() else {
        return Err(entry_frame_addrs[0]);
    };

    let mut slots = Vec::with_capacity(entry_frame_addrs.len());
    for &entry_frame_addr in entry_frame_addrs {
        let address = entry_frame_addr.as_usize() as u64;
        if address < lower {
            return Err(entry_frame_addr);
        }

        loop {
            let Some(upper) = pointers.find(|pointer| *pointer != lower) else {
                return if native_stack.is_truncated() {
                    Ok(EntryFrameSlots::Truncated(slots))
                } else {
                    Err(entry_frame_addr)
                };
            };
            if upper <= lower {
                return Err(entry_frame_addr);
            }
            if address < upper {
                slots.push(lower);
                lower = upper;
                break;
            }
            lower = upper;
        }
    }

    Ok(EntryFrameSlots::Complete(slots))
}

#[inline]
fn hide_runtime_frame(frame: &NativeFrame, hide_python_runtime: bool) -> bool {
    hide_python_runtime
        && frame.is_python_runtime
        && frame.symbol().is_none_or(|symbol| symbol.should_ignore)
}

pub(crate) fn merge_stacks_by_entry_frames(
    mut python_frames: Vec<FrameInfo>,
    native_stack: NativeStack,
    entry_frame_addrs: &[FrameAddr],
    hide_python_runtime: bool,
) -> Result<MergeSuccess, (MergeError, Vec<FrameInfo>)> {
    python_frames.retain(|frame| !is_synthetic(frame));

    if native_stack.is_empty() {
        return Ok(MergeSuccess::new(
            python_frames.into_iter().map(HybridFrame::Python).collect(),
        ));
    }

    if python_frames.is_empty() {
        let frames = native_stack
            .into_frames()
            .into_iter()
            .filter(|frame| !hide_runtime_frame(frame, hide_python_runtime))
            .map(HybridFrame::Native)
            .collect();
        return Ok(MergeSuccess::new(frames));
    }

    let python_groups = python_group_count(&python_frames);
    if python_groups != entry_frame_addrs.len() {
        tracing::trace!(
            target: "chronon::unwinder::native",
            python_groups,
            entry_frames = entry_frame_addrs.len(),
            entries = ?entry_frame_addrs,
            "Python group and entry-frame counts differ"
        );
        let error = if python_groups > entry_frame_addrs.len() {
            MergeError::TooManyPythonGroups {
                python_groups,
                entry_frames: entry_frame_addrs.len(),
            }
        } else {
            MergeError::TooFewPythonGroups {
                python_groups,
                entry_frames: entry_frame_addrs.len(),
            }
        };
        return Err((error, python_frames));
    }

    let entry_slots = match entry_frame_stack_pointers(&native_stack, entry_frame_addrs) {
        Ok(slots) => slots,
        Err(entry_frame_addr) => {
            tracing::trace!(
                target: "chronon::unwinder::native",
                entry_frame = entry_frame_addr.as_usize(),
                entries = ?entry_frame_addrs,
                stack_pointers = ?native_stack.stack_pointers(),
                "entry frame is outside the captured native stack"
            );
            return Err((
                MergeError::UnmappedEntryFrame {
                    address: entry_frame_addr.as_usize(),
                },
                python_frames,
            ));
        }
    };
    let (slot_stack_pointers, truncated_tail) = match entry_slots {
        EntryFrameSlots::Complete(slots) => (slots, false),
        EntryFrameSlots::Truncated(slots) => (slots, true),
    };

    let output_capacity =
        native_stack.frames().len() + python_frames.len() + usize::from(truncated_tail);
    let (native_frames, native_stack_pointers) = native_stack.into_frames_with_stack_pointers();
    let mut python_frames = python_frames.into_iter().peekable();
    let mut slots = slot_stack_pointers.into_iter().peekable();
    let mut output = Vec::with_capacity(output_capacity);
    let mut replaced_stack_pointer = None;

    for (native_frame, stack_pointer) in native_frames.into_iter().zip(native_stack_pointers) {
        if replaced_stack_pointer == Some(stack_pointer) {
            continue;
        }
        replaced_stack_pointer = None;

        if slots.peek() == Some(&stack_pointer) {
            output.push(HybridFrame::Python(
                python_frames
                    .next()
                    .expect("validated entry slots have matching Python groups"),
            ));
            while python_frames.peek().is_some_and(|frame| !frame.is_entry) {
                output.push(HybridFrame::Python(
                    python_frames.next().expect("peeked Python frame exists"),
                ));
            }
            slots.next();
            replaced_stack_pointer = Some(stack_pointer);
        } else if !hide_runtime_frame(&native_frame, hide_python_runtime) {
            output.push(HybridFrame::Native(native_frame));
        }
    }

    if truncated_tail {
        output.push(HybridFrame::Python(FrameInfo::synthetic(TRUNCATED_TAIL)));
        output.extend(python_frames.map(HybridFrame::Python));
    } else {
        debug_assert!(python_frames.next().is_none());
    }
    debug_assert!(slots.next().is_none());

    Ok(MergeSuccess::new(output))
}

#[derive(Debug)]
pub(crate) struct MergeSuccess {
    frames: Vec<HybridFrame>,
}

impl MergeSuccess {
    fn new(frames: Vec<HybridFrame>) -> Self {
        Self { frames }
    }

    pub(crate) fn into_frames(self) -> Vec<HybridFrame> {
        self.frames
    }
}

#[cfg(test)]
#[path = "hybrid_tests.rs"]
mod tests;
