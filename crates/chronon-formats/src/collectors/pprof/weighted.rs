//! Stack weights grouped by the active span, including unlabelled samples.

use chronon_model::TraceContext;
use rustc_hash::FxHashMap;
#[cfg(feature = "pyroscope")]
use rustc_hash::FxHashSet;

#[cfg(feature = "pyroscope")]
use super::frames::ProfileFrame;
use super::units::{FrameId, Nanos};

pub(super) type StackWeights = FxHashMap<Vec<FrameId>, Nanos>;

/// Each span owns a separate stack aggregate. Unlabelled samples need no span entry.
#[derive(Default)]
pub(crate) struct WeightedStacks {
    pub(super) unlabelled: StackWeights,
    pub(super) by_span: FxHashMap<TraceContext, StackWeights>,
}

impl WeightedStacks {
    pub(crate) fn add(&mut self, stack: &[FrameId], span: Option<TraceContext>, weight: Nanos) {
        let stacks = match span {
            None => &mut self.unlabelled,
            Some(span) => self.by_span.entry(span).or_default(),
        };
        match stacks.get_mut(stack) {
            Some(total) => *total += weight,
            None => {
                stacks.insert(stack.to_vec(), weight);
            }
        }
    }

    #[cfg(feature = "pyroscope")]
    pub(crate) fn is_empty(&self) -> bool {
        self.unlabelled.is_empty() && self.by_span.is_empty()
    }

    #[cfg(all(feature = "pyroscope", test))]
    pub(crate) fn weights(&self) -> impl Iterator<Item = Nanos> + '_ {
        self.unlabelled
            .values()
            .chain(self.by_span.values().flat_map(StackWeights::values))
            .copied()
    }

    #[cfg(feature = "pyroscope")]
    pub(crate) fn weights_mut(&mut self) -> impl Iterator<Item = &mut Nanos> {
        self.unlabelled
            .values_mut()
            .chain(self.by_span.values_mut().flat_map(StackWeights::values_mut))
    }

    /// Retain only referenced frames and remap every span to the same dense IDs.
    /// Input IDs index `frames`; output IDs index the returned table in original ID order.
    #[cfg(feature = "pyroscope")]
    pub(crate) fn compact(mut self, frames: &[ProfileFrame]) -> (Vec<ProfileFrame>, Self) {
        let mut used: Vec<FrameId> = self
            .unlabelled
            .keys()
            .chain(self.by_span.values().flat_map(StackWeights::keys))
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
        for stacks in self
            .by_span
            .values_mut()
            .chain(std::iter::once(&mut self.unlabelled))
        {
            *stacks = std::mem::take(stacks)
                .into_iter()
                .map(|(mut stack, weight)| {
                    for id in &mut stack {
                        *id = remap[id];
                    }
                    (stack, weight)
                })
                .collect();
        }
        (compact_frames, self)
    }
}

#[cfg(all(feature = "pyroscope", test))]
mod tests {
    use super::*;

    #[test]
    fn compaction_preserves_span_groups_and_weights() {
        let frames: Vec<_> = ["unused", "caller", "unused", "leaf"]
            .into_iter()
            .map(|name| ProfileFrame {
                name: name.into(),
                file: "app.py".into(),
                line: 1,
                start_line: 0,
            })
            .collect();
        let span = TraceContext {
            trace_id: [1; 16],
            span_id: [2; 8],
        };
        let mut stacks = WeightedStacks::default();
        stacks.add(&[FrameId(3), FrameId(1)], None, Nanos(7));
        stacks.add(&[FrameId(3), FrameId(1)], Some(span), Nanos(11));
        stacks.add(&[FrameId(3), FrameId(1)], Some(span), Nanos(13));

        let (frames, stacks) = stacks.compact(&frames);

        assert_eq!(
            frames.iter().map(|frame| &*frame.name).collect::<Vec<_>>(),
            ["caller", "leaf"]
        );
        let remapped = [FrameId(1), FrameId(0)];
        assert_eq!(stacks.unlabelled[remapped.as_slice()], Nanos(7));
        assert_eq!(stacks.by_span[&span][remapped.as_slice()], Nanos(24));
        assert_eq!(stacks.weights().sum::<Nanos>(), Nanos(31));
    }
}
