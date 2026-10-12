//! Stack identity and exact sample counts for local pprof capture.
//!
//! Local counts determine sampled time because the capture interval is fixed.

use std::hash::BuildHasher;

use hashbrown::HashTable;
use rustc_hash::FxBuildHasher;

use super::units::FrameId;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
/// Index scoped to the [`StackTable`] that created it.
pub(in crate::collectors) struct StackId(usize);

struct StackSlot {
    frames: Box<[FrameId]>,
    count: u64,
    /// Cached hash used when the index grows.
    hash: u64,
}

/// Content-keyed stack table for one local pprof capture.
///
/// Slots are never removed, keeping [`StackId`] valid for the table's lifetime.
pub(crate) struct StackTable {
    index: HashTable<usize>,
    slots: Vec<StackSlot>,
}

impl StackTable {
    pub(super) fn new() -> Self {
        Self {
            index: HashTable::new(),
            slots: Vec::new(),
        }
    }

    pub(super) fn intern(&mut self, frames: &[FrameId]) -> StackId {
        let hash = FxBuildHasher.hash_one(frames);
        if let Some(&slot) = self
            .index
            .find(hash, |&slot| self.slots[slot].frames.as_ref() == frames)
        {
            return StackId(slot);
        }

        let slot = self.slots.len();
        self.slots.push(StackSlot {
            frames: frames.into(),
            count: 0,
            hash,
        });
        let slots = &self.slots;
        self.index
            .insert_unique(hash, slot, |&slot| slots[slot].hash);
        StackId(slot)
    }

    /// Counts saturate at `u64::MAX`; encoding clamps to pprof's signed range.
    pub(super) fn record(&mut self, stack: StackId, count: u64) {
        let slot = &mut self.slots[stack.0];
        slot.count = slot.count.saturating_add(count);
    }

    pub(super) fn iter(&self) -> impl ExactSizeIterator<Item = (&[FrameId], u64)> {
        self.slots
            .iter()
            .map(|slot| (slot.frames.as_ref(), slot.count))
    }
}
