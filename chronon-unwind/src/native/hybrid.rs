//! Hybrid Python/native stack merging.
//!
//! The address of a skipped interpreter frame identifies the native activation
//! for a Python frame group. Mapped activations and hidden unmatched runtime
//! frames are removed before symbolization.

use crate::native::{NativeFrame, RawNativeStack};
use crate::types::frame::EntryFrameState;
use crate::types::FrameInfo;
use crate::MergeAlignmentCause;
use chronon_native_engine::RawNativeFrame;
use chronon_native_engine::SymbolizedNativeFrameSink;
use chronon_python_engine::FrameAddr;

const TRUNCATED_TAIL: &str = "<truncated tail>";

pub use chronon_process::HybridFrame;

fn into_python_frame(mut frame: FrameInfo) -> HybridFrame {
    frame.entry_frame = EntryFrameState::NONE;
    HybridFrame::Python(frame)
}

pub(crate) fn clear_entry_frames(frames: &mut [FrameInfo]) {
    for frame in frames {
        frame.entry_frame = EntryFrameState::NONE;
    }
}

fn trim_native_bootstrap_suffix(frames: &mut Vec<HybridFrame>) {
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

    if let Some(index) = frames[..outer_bootstrap].iter().rposition(
        |frame| !matches!(frame, HybridFrame::Native(frame) if frame.is_native_bootstrap()),
    ) {
        frames.truncate(index + 1);
    }
}

/// Native frame indices selected by Python entry addresses.
struct EntryFrameMapping {
    mapped_frame_indices: Vec<usize>,
    truncated: bool,
}

/// Python insertion boundaries after mapped native activations are removed.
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
        // Removing mapped activations changes later insertion indices. Rewrite
        // each boundary to the number of native frames retained before it.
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

/// Result of mapping one Python entry address to a native activation.
enum EntryFrameSlot {
    /// The value is the selected native frame index.
    Mapped(usize),
    /// Native frames ended before this address.
    Exhausted(FrameAddr),
    /// The address did not fit an increasing native stack-pointer range.
    Unmapped(FrameAddr),
}

/// Maps ordered entry addresses across ordered native stack-pointer ranges.
struct EntryFrameSlotIter<'a, I> {
    native_frames: &'a [RawNativeFrame],
    entry_addresses: I,
    stack_index: usize,
    lower: Option<(u64, usize)>,
}

impl<'a, I> EntryFrameSlotIter<'a, I> {
    fn new(native_frames: &'a [RawNativeFrame], entry_addresses: I) -> Self {
        let lower_index = native_frames
            .iter()
            .position(|frame| frame.stack_pointer() != 0);
        let lower = lower_index.map(|index| (native_frames[index].stack_pointer(), index));
        Self {
            native_frames,
            entry_addresses,
            stack_index: lower_index.map_or(native_frames.len(), |index| index + 1),
            lower,
        }
    }
}

impl<I: Iterator<Item = FrameAddr>> Iterator for EntryFrameSlotIter<'_, I> {
    type Item = EntryFrameSlot;

    fn next(&mut self) -> Option<Self::Item> {
        let entry_frame_addr = self.entry_addresses.next()?;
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
            // Symbolized inline frames can repeat a stack pointer. A zero value
            // has no usable activation range. Decreasing values are invalid.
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
    python_frames: &[FrameInfo],
) -> std::result::Result<EntryFrameMapping, FrameAddr> {
    let entry_addresses = python_frames
        .iter()
        .filter_map(|frame| frame.entry_frame.address())
        .map(|address| FrameAddr::new(address.as_usize()));
    let mut mapped_frame_indices = Vec::new();
    for slot in EntryFrameSlotIter::new(native_stack.frames(), entry_addresses) {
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

pub(crate) struct HybridMergeSink {
    python_frames: std::iter::Peekable<std::vec::IntoIter<FrameInfo>>,
    insertion_boundaries: std::iter::Peekable<std::vec::IntoIter<usize>>,
    frames: Vec<HybridFrame>,
    truncated_tail: bool,
    input_frame_count: usize,
}

fn prepared_merge(
    python_frames: Vec<FrameInfo>,
    native_frames: Vec<RawNativeFrame>,
    insertion_boundaries: Vec<usize>,
    truncated_tail: bool,
) -> (Vec<RawNativeFrame>, HybridMergeSink) {
    let input_frame_count = native_frames.len();
    let sink = HybridMergeSink {
        python_frames: python_frames.into_iter().peekable(),
        insertion_boundaries: insertion_boundaries.into_iter().peekable(),
        frames: Vec::new(),
        truncated_tail,
        input_frame_count,
    };
    (native_frames, sink)
}

impl HybridMergeSink {
    fn push_groups_at(&mut self, input_index: usize) {
        // Symbolization can expand one raw frame into several output frames.
        // Insert by raw input index so expansion does not move the boundary.
        while self.insertion_boundaries.peek() == Some(&input_index) {
            self.insertion_boundaries.next();
            loop {
                let frame = self
                    .python_frames
                    .next()
                    .expect("validated entry slots have matching Python groups");
                let starts_group = frame.entry_frame.address().is_some();
                self.frames.push(into_python_frame(frame));
                if starts_group {
                    break;
                }
            }
            let final_group = !self.truncated_tail && self.insertion_boundaries.peek().is_none();
            while self.python_frames.peek().is_some_and(|frame| {
                frame.entry_frame == EntryFrameState::NONE && (final_group || !frame.is_synthetic())
            }) {
                self.frames.push(into_python_frame(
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
        trim_native_bootstrap_suffix(&mut self.frames);

        if self.truncated_tail {
            self.frames
                .push(HybridFrame::Python(FrameInfo::synthetic(TRUNCATED_TAIL)));
        }
        self.frames
            .extend(self.python_frames.map(into_python_frame));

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

/// Map Python groups to native activations and build a streaming merge sink.
pub(crate) fn prepare_hybrid_merge(
    mut python_frames: Vec<FrameInfo>,
    native_stack: RawNativeStack,
    hide_python_runtime: bool,
) -> Result<(Vec<RawNativeFrame>, HybridMergeSink), (MergeAlignmentCause, Vec<FrameInfo>)> {
    // Native unwinding represents the runtime activation that owns the GC
    // marker, so the Python-only synthetic marker is not merged.
    python_frames.retain(|frame| !(frame.is_synthetic() && frame.is_func("<GC>")));

    if native_stack.is_empty() {
        let native_frames = native_stack.into_frames();
        return Ok(prepared_merge(
            python_frames,
            native_frames,
            Vec::new(),
            false,
        ));
    }

    let first_real_frame = python_frames.iter().find(|frame| !frame.is_synthetic());
    let incomplete_metadata = python_frames
        .iter()
        .any(|frame| frame.entry_frame.is_pending())
        || first_real_frame.is_some_and(|frame| frame.entry_frame == EntryFrameState::NONE);
    if incomplete_metadata {
        tracing::trace!(
            target: "chronon::unwinder::native",
            "Python group is missing entry-frame metadata"
        );
        return Err((MergeAlignmentCause::MissingEntryFrame, python_frames));
    }

    let entry_mapping = match validate_entry_frame_mapping(&native_stack, &python_frames) {
        Ok(mapping) => mapping,
        Err(entry_frame_addr) => {
            tracing::trace!(
                target: "chronon::unwinder::native",
                entry_frame = entry_frame_addr.as_usize(),
                native_frames = ?native_stack.frames(),
                "entry frame is outside the captured native stack"
            );
            return Err((
                MergeAlignmentCause::UnmappedEntryFrame {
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

    Ok(prepared_merge(
        python_frames,
        native_frames,
        insertion_boundaries,
        truncated_tail,
    ))
}

#[cfg(test)]
#[path = "hybrid_tests.rs"]
mod tests;
