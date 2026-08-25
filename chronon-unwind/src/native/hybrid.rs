//! Hybrid Python/native stack merging.
//!
//! Each `_PyEntryFrame` address identifies the native activation that owns one
//! Python frame group. Mapped activations and hidden unmatched runtime frames
//! are removed before symbolization.

use crate::native::{NativeFrame, RawNativeStack};
use crate::stats::SampleErrorKind;
use crate::types::FrameInfo;
use crate::MergeAlignmentCause;
use chronon_native_engine::RawNativeFrame;
use chronon_native_engine::SymbolizedNativeFrameSink;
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

struct EntryFrameMapping {
    mapped_frame_indices: Vec<usize>,
    truncated: bool,
}

struct HybridMergePlan {
    insertion_boundaries: Vec<usize>,
    truncated_tail: bool,
}

impl EntryFrameMapping {
    fn compact_native_frames(
        self,
        native_frames: &mut Vec<RawNativeFrame>,
        hide_python_runtime: bool,
    ) -> HybridMergePlan {
        let mut insertion_boundaries = self.mapped_frame_indices;
        let mut mapped_index = 0;
        let mut input_index = 0;
        let mut retained_count = 0;

        native_frames.retain(|native_frame| {
            let frame_index = input_index;
            input_index += 1;

            if insertion_boundaries.get(mapped_index).copied() == Some(frame_index) {
                insertion_boundaries[mapped_index] = retained_count;
                mapped_index += 1;
                false
            } else if hide_python_runtime && native_frame.is_python_runtime() {
                false
            } else {
                retained_count += 1;
                true
            }
        });
        debug_assert_eq!(mapped_index, insertion_boundaries.len());

        HybridMergePlan {
            insertion_boundaries,
            truncated_tail: self.truncated,
        }
    }
}

enum EntryFrameSlot {
    Mapped(usize),
    Exhausted(FrameAddr),
    Unmapped(FrameAddr),
}

struct EntryFrameSlotIter<'a> {
    native_frames: &'a [RawNativeFrame],
    entry_frame_addrs: &'a [FrameAddr],
    stack_index: usize,
    entry_index: usize,
    lower: Option<(u64, usize)>,
}

impl<'a> EntryFrameSlotIter<'a> {
    fn new(native_frames: &'a [RawNativeFrame], entry_frame_addrs: &'a [FrameAddr]) -> Self {
        let lower_index = native_frames
            .iter()
            .position(|frame| frame.stack_pointer() != 0);
        let lower = lower_index.map(|index| (native_frames[index].stack_pointer(), index));
        Self {
            native_frames,
            entry_frame_addrs,
            stack_index: lower_index.map_or(native_frames.len(), |index| index + 1),
            entry_index: 0,
            lower,
        }
    }
}

impl Iterator for EntryFrameSlotIter<'_> {
    type Item = EntryFrameSlot;

    fn next(&mut self) -> Option<Self::Item> {
        let &entry_frame_addr = self.entry_frame_addrs.get(self.entry_index)?;
        self.entry_index += 1;
        let Some((mut lower, mut lower_index)) = self.lower else {
            return Some(EntryFrameSlot::Unmapped(entry_frame_addr));
        };
        if (entry_frame_addr.as_usize() as u64) < lower {
            return Some(EntryFrameSlot::Unmapped(entry_frame_addr));
        }

        loop {
            let frame_index = self.stack_index;
            let Some(frame) = self.native_frames.get(frame_index) else {
                self.lower = None;
                return Some(EntryFrameSlot::Exhausted(entry_frame_addr));
            };
            let upper = frame.stack_pointer();
            self.stack_index += 1;
            if upper == 0 {
                continue;
            }
            if upper == lower {
                lower_index = frame_index;
                continue;
            }
            if upper <= lower {
                self.lower = Some((upper, frame_index));
                return Some(EntryFrameSlot::Unmapped(entry_frame_addr));
            }
            if (entry_frame_addr.as_usize() as u64) < upper {
                self.lower = Some((upper, frame_index));
                return Some(EntryFrameSlot::Mapped(lower_index));
            }
            lower = upper;
            lower_index = frame_index;
            self.lower = Some((lower, lower_index));
        }
    }
}

fn validate_entry_frame_mapping(
    native_stack: &RawNativeStack,
    entry_frame_addrs: &[FrameAddr],
) -> std::result::Result<EntryFrameMapping, FrameAddr> {
    let mut mapped_frame_indices = Vec::with_capacity(entry_frame_addrs.len());
    for slot in EntryFrameSlotIter::new(native_stack.frames(), entry_frame_addrs) {
        match slot {
            EntryFrameSlot::Mapped(frame_index) => {
                mapped_frame_indices.push(frame_index);
            }
            EntryFrameSlot::Exhausted(_) if native_stack.is_truncated() => {
                return Ok(EntryFrameMapping {
                    mapped_frame_indices,
                    truncated: true,
                });
            }
            EntryFrameSlot::Exhausted(address) | EntryFrameSlot::Unmapped(address) => {
                return Err(address);
            }
        }
    }

    Ok(EntryFrameMapping {
        mapped_frame_indices,
        truncated: false,
    })
}

pub(crate) struct PreparedHybridMerge {
    native_frames: Vec<RawNativeFrame>,
    sink: HybridMergeSink,
}

pub(crate) struct HybridMergeSink {
    python_frames: std::iter::Peekable<std::vec::IntoIter<FrameInfo>>,
    insertion_boundaries: std::iter::Peekable<std::vec::IntoIter<usize>>,
    frames: Vec<HybridFrame>,
    truncated_tail: bool,
    input_frame_count: usize,
}

impl PreparedHybridMerge {
    fn new(
        python_frames: Vec<FrameInfo>,
        native_frames: Vec<RawNativeFrame>,
        insertion_boundaries: Vec<usize>,
        truncated_tail: bool,
    ) -> Self {
        let input_frame_count = native_frames.len();
        Self {
            native_frames,
            sink: HybridMergeSink {
                python_frames: python_frames.into_iter().peekable(),
                insertion_boundaries: insertion_boundaries.into_iter().peekable(),
                frames: Vec::new(),
                truncated_tail,
                input_frame_count,
            },
        }
    }

    pub(crate) fn into_symbolization(self) -> (Vec<RawNativeFrame>, HybridMergeSink) {
        (self.native_frames, self.sink)
    }
}

impl HybridMergeSink {
    fn push_groups_at(&mut self, input_index: usize) {
        while self.insertion_boundaries.peek() == Some(&input_index) {
            self.insertion_boundaries.next();
            self.frames.push(HybridFrame::Python(
                self.python_frames
                    .next()
                    .expect("validated entry slots have matching Python groups"),
            ));
            while self
                .python_frames
                .peek()
                .is_some_and(|frame| !frame.is_entry)
            {
                self.frames.push(HybridFrame::Python(
                    self.python_frames
                        .next()
                        .expect("peeked Python frame exists"),
                ));
            }
        }
    }

    pub(crate) fn finish(mut self) -> Vec<HybridFrame> {
        self.push_groups_at(self.input_frame_count);
        debug_assert!(self.insertion_boundaries.next().is_none());
        trim_hybrid_bootstrap_suffix(&mut self.frames);

        if self.truncated_tail {
            self.frames
                .push(HybridFrame::Python(FrameInfo::synthetic(TRUNCATED_TAIL)));
        }
        self.frames
            .extend(self.python_frames.map(HybridFrame::Python));

        self.frames
    }
}

impl SymbolizedNativeFrameSink for HybridMergeSink {
    fn reserve_frames(&mut self, frame_count: usize) {
        self.frames
            .reserve(frame_count + self.python_frames.len() + usize::from(self.truncated_tail));
    }

    fn push_frame(&mut self, input_index: usize, frame: NativeFrame) {
        self.push_groups_at(input_index);
        self.frames.push(HybridFrame::Native(frame));
    }
}

fn trim_hybrid_bootstrap_suffix(frames: &mut Vec<HybridFrame>) {
    let Some(outer_bootstrap) = frames
        .iter()
        .rposition(|frame| matches!(frame, HybridFrame::Native(frame) if frame.symbol().is_some()))
    else {
        return;
    };
    if !matches!(
        &frames[outer_bootstrap],
        HybridFrame::Native(frame) if frame.is_native_bootstrap()
    ) {
        return;
    }

    if let Some(index) = frames[..outer_bootstrap]
        .iter()
        .rposition(|frame| match frame {
            HybridFrame::Python(_) => true,
            HybridFrame::Native(frame) => !frame.is_native_bootstrap(),
        })
    {
        frames.truncate(index + 1);
    }
}

pub(crate) fn prepare_stacks_by_entry_frames(
    mut python_frames: Vec<FrameInfo>,
    native_stack: RawNativeStack,
    entry_frame_addrs: &[FrameAddr],
    hide_python_runtime: bool,
) -> Result<PreparedHybridMerge, (MergeError, Vec<FrameInfo>)> {
    let mut python_groups = 0;
    python_frames.retain(|frame| {
        if is_synthetic(frame) {
            return false;
        }
        if python_groups == 0 || frame.is_entry {
            python_groups += 1;
        }
        true
    });

    if native_stack.is_empty() {
        let native_frames = native_stack.into_frames();
        return Ok(PreparedHybridMerge::new(
            python_frames,
            native_frames,
            Vec::new(),
            false,
        ));
    }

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

    let entry_mapping = match validate_entry_frame_mapping(&native_stack, entry_frame_addrs) {
        Ok(mapping) => mapping,
        Err(entry_frame_addr) => {
            tracing::trace!(
                target: "chronon::unwinder::native",
                entry_frame = entry_frame_addr.as_usize(),
                entries = ?entry_frame_addrs,
                native_frames = ?native_stack.frames(),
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
    let mut native_frames = native_stack.into_frames();
    let HybridMergePlan {
        insertion_boundaries,
        truncated_tail,
    } = entry_mapping.compact_native_frames(&mut native_frames, hide_python_runtime);

    Ok(PreparedHybridMerge::new(
        python_frames,
        native_frames,
        insertion_boundaries,
        truncated_tail,
    ))
}

#[cfg(test)]
#[path = "hybrid_tests.rs"]
mod tests;
