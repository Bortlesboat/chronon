use crate::collectors::pprof::frames::ProfileFrame;
use crate::collectors::pprof::units::{Micros, Nanos};
use crate::collectors::pprof::weighted::WeightedStacks;

/// How far back inter-sample bridging may reach, in sample intervals. A larger gap
/// is treated as the thread having been descheduled and is not bridged.
pub(super) const MAX_SAMPLE_GAP_INTERVALS: u64 = 4;

/// Mutable stack weights for one aligned upload window.
pub(super) struct WindowAccumulator {
    pub(super) start: Micros,
    pub(super) stacks: WeightedStacks,
    pub(super) sample_count: u64,
}

impl WindowAccumulator {
    pub(super) fn new(start: Micros) -> Self {
        Self {
            start,
            stacks: WeightedStacks::default(),
            sample_count: 0,
        }
    }

    /// Transfer a completed window to the uploader with only its referenced frames.
    pub(super) fn into_snapshot(
        self,
        frames: &[ProfileFrame],
        duration: Micros,
        sample_interval: Nanos,
    ) -> WindowSnapshot {
        let (frames, stacks) = self.stacks.compact(frames);
        WindowSnapshot {
            start: self.start,
            duration,
            sample_interval,
            frames,
            stacks,
            sample_count: self.sample_count,
        }
    }
}

/// Self-contained data handed to the uploader queue.
pub(super) struct WindowSnapshot {
    pub(super) start: Micros,
    pub(super) duration: Micros,
    pub(super) sample_interval: Nanos,
    pub(super) frames: Vec<ProfileFrame>,
    pub(super) stacks: WeightedStacks,
    pub(super) sample_count: u64,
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
