use rustc_hash::{FxHashMap, FxHashSet};

use crate::collectors::pprof::frames::ProfileFrame;
use crate::collectors::pprof::units::{FrameId, Micros, Nanos};

/// How far back inter-sample bridging may reach, in sample intervals. A larger gap
/// is treated as the thread having been descheduled and is not bridged.
pub(super) const MAX_SAMPLE_GAP_INTERVALS: u64 = 4;

/// Mutable stack weights for one aligned upload window.
pub(super) struct WindowAccumulator {
    pub(super) start: Micros,
    pub(super) stacks: FxHashMap<Vec<FrameId>, Nanos>,
    pub(super) sample_count: u64,
}

impl WindowAccumulator {
    pub(super) fn new(start: Micros) -> Self {
        Self {
            start,
            stacks: FxHashMap::default(),
            sample_count: 0,
        }
    }

    pub(super) fn add(&mut self, stack: &[FrameId], weight: Nanos) {
        match self.stacks.get_mut(stack) {
            Some(total) => *total += weight,
            None => {
                self.stacks.insert(stack.to_vec(), weight);
            }
        }
    }
}

/// Self-contained data handed to the uploader queue.
pub(super) struct WindowSnapshot {
    pub(super) start: Micros,
    pub(super) duration: Micros,
    pub(super) sample_interval: Nanos,
    pub(super) frames: Vec<ProfileFrame>,
    pub(super) stacks: FxHashMap<Vec<FrameId>, Nanos>,
    pub(super) sample_count: u64,
}

/// Discards frames unused by a completed window and remaps its stacks to dense ids.
///
/// The returned window owns only the frame metadata reachable from its stacks,
/// so the upload queue does not retain the process-lifetime interner.
/// Input IDs must index `frames`. Output IDs index the returned table, ordered
/// by the original IDs so hash iteration does not change frame order.
pub(super) fn compact_window(
    frames: &[ProfileFrame],
    stacks: FxHashMap<Vec<FrameId>, Nanos>,
) -> (Vec<ProfileFrame>, FxHashMap<Vec<FrameId>, Nanos>) {
    let mut used: Vec<FrameId> = stacks
        .keys()
        .flatten()
        .copied()
        .collect::<FxHashSet<_>>()
        .into_iter()
        .collect();
    used.sort_unstable();
    let remap: FxHashMap<FrameId, FrameId> = used
        .iter()
        .enumerate()
        .map(|(compact_id, id)| (*id, FrameId(compact_id as u32)))
        .collect();
    let compact_frames = used.iter().map(|id| frames[id.index()].clone()).collect();
    let compact_stacks = stacks
        .into_iter()
        .map(|(mut stack, weight)| {
            for id in &mut stack {
                *id = remap[id];
            }
            (stack, weight)
        })
        .collect();
    (compact_frames, compact_stacks)
}

pub(super) fn sample_span_start(
    prev: Option<Micros>,
    timestamp: Micros,
    sample_interval: Micros,
) -> Micros {
    let sample_interval = Micros(sample_interval.get().max(1));
    let fallback = timestamp.saturating_sub(sample_interval);
    let Some(prev) = prev.filter(|prev| *prev < timestamp) else {
        return fallback;
    };
    if timestamp.saturating_sub(prev) > sample_interval.scale(MAX_SAMPLE_GAP_INTERVALS) {
        return fallback;
    }
    prev
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_previous_timestamp_for_regular_samples() {
        assert_eq!(
            sample_span_start(Some(Micros(10_000)), Micros(20_000), Micros(10_000)),
            Micros(10_000)
        );
    }

    #[test]
    fn bounds_stale_thread_gaps() {
        assert_eq!(
            sample_span_start(Some(Micros(10_000)), Micros(1_000_000), Micros(10_000)),
            Micros(990_000)
        );
    }
}
