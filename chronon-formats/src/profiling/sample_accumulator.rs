//! Sample accumulation for consecutive same-stack samples.
//!
//! Merges consecutive samples with identical (`thread_id`, `python_stack_id`, `native_stack_id`, status)
//! into a single weighted sample. This is essential for high-frequency sampling where
//! stacks often remain the same across multiple samples.

use rustc_hash::{FxBuildHasher, FxHashMap};

use super::{NativeStackId, StackId};

/// Key for sample deduplication (identifies a unique sample context).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SampleKey {
    pub thread_id: u64,
    pub python_stack_id: StackId,
    pub native_stack_id: NativeStackId,
    pub status: u8,
}

/// An accumulated sample with weight (count).
#[derive(Debug, Clone)]
pub struct RawSample {
    pub thread_id: u64,
    pub python_stack_id: StackId,
    pub native_stack_id: NativeStackId,
    pub status: u8,
    /// Number of consecutive samples with this exact stack.
    pub weight: u64,
}

/// Sample accumulator for consecutive same-stack samples.
///
/// Merges consecutive samples with identical (`thread_id`, `stack_id`, status) into
/// a single weighted sample.
pub struct SampleAccumulator {
    /// All accumulated samples.
    samples: Vec<RawSample>,
    /// Last sample key per thread (for detecting consecutive same-stack).
    /// Maps `thread_id` -> (`SampleKey`, `sample_index`)
    last_per_thread: FxHashMap<u64, (SampleKey, usize)>,
}

impl SampleAccumulator {
    /// Create a new sample accumulator with default capacity.
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(8192)
    }

    /// Create a new sample accumulator with the specified capacity.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            samples: Vec::with_capacity(capacity),
            last_per_thread: FxHashMap::with_capacity_and_hasher(64, FxBuildHasher),
        }
    }

    /// Record a sample.
    ///
    /// If this sample has the same key as the previous sample for this thread,
    /// it is merged (weight incremented). Otherwise, a new sample is created.
    ///
    /// Returns true if this was merged with previous, false if new sample created.
    #[inline]
    pub fn record(
        &mut self,
        thread_id: u64,
        python_stack_id: StackId,
        native_stack_id: NativeStackId,
        status: u8,
    ) -> bool {
        let key = SampleKey {
            thread_id,
            python_stack_id,
            native_stack_id,
            status,
        };

        if let Some((last_key, idx)) = self.last_per_thread.get(&thread_id) {
            if *last_key == key {
                self.samples[*idx].weight += 1;
                return true;
            }
        }

        let idx = self.samples.len();
        self.samples.push(RawSample {
            thread_id,
            python_stack_id,
            native_stack_id,
            status,
            weight: 1,
        });
        self.last_per_thread.insert(thread_id, (key, idx));
        false
    }

    /// Get all accumulated samples.
    #[must_use]
    pub fn samples(&self) -> &[RawSample] {
        &self.samples
    }

    /// Finalize and return all accumulated samples.
    #[must_use]
    pub fn finalize(self) -> Vec<RawSample> {
        self.samples
    }

    /// Number of unique sample entries.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.samples.len()
    }

    /// Check if no samples have been recorded.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    /// Total sample weight (sum of all weights).
    #[must_use]
    pub fn total_weight(&self) -> u64 {
        self.samples.iter().map(|s| s.weight).sum()
    }

    /// Number of unique threads.
    #[must_use]
    pub fn thread_count(&self) -> usize {
        self.last_per_thread.len()
    }

    /// Iterate over samples.
    pub fn iter(&self) -> impl Iterator<Item = &RawSample> {
        self.samples.iter()
    }
}

impl Default for SampleAccumulator {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_accumulation() {
        let mut acc = SampleAccumulator::new();

        let py_stack = StackId::new(0);
        let native_stack = NativeStackId::new(0);

        // First sample
        let merged = acc.record(1, py_stack, native_stack, 0);
        assert!(!merged);
        assert_eq!(acc.len(), 1);
        assert_eq!(acc.total_weight(), 1);

        // Same stack - should merge
        let merged = acc.record(1, py_stack, native_stack, 0);
        assert!(merged);
        assert_eq!(acc.len(), 1);
        assert_eq!(acc.total_weight(), 2);

        // Same stack - should merge again
        let merged = acc.record(1, py_stack, native_stack, 0);
        assert!(merged);
        assert_eq!(acc.len(), 1);
        assert_eq!(acc.total_weight(), 3);
    }

    #[test]
    fn test_different_stack() {
        let mut acc = SampleAccumulator::new();

        let py_stack1 = StackId::new(0);
        let py_stack2 = StackId::new(1);
        let native_stack = NativeStackId::new(0);

        // First sample
        acc.record(1, py_stack1, native_stack, 0);

        // Different Python stack - new sample
        let merged = acc.record(1, py_stack2, native_stack, 0);
        assert!(!merged);
        assert_eq!(acc.len(), 2);
    }

    #[test]
    fn test_different_thread() {
        let mut acc = SampleAccumulator::new();

        let py_stack = StackId::new(0);
        let native_stack = NativeStackId::new(0);

        // Thread 1
        acc.record(1, py_stack, native_stack, 0);

        // Thread 2 - different thread, new sample even with same stack
        let merged = acc.record(2, py_stack, native_stack, 0);
        assert!(!merged);
        assert_eq!(acc.len(), 2);
        assert_eq!(acc.thread_count(), 2);
    }

    #[test]
    fn test_different_status() {
        let mut acc = SampleAccumulator::new();

        let py_stack = StackId::new(0);
        let native_stack = NativeStackId::new(0);

        // Status 0
        acc.record(1, py_stack, native_stack, 0);

        // Status 1 - different status, new sample
        let merged = acc.record(1, py_stack, native_stack, 1);
        assert!(!merged);
        assert_eq!(acc.len(), 2);
    }

    #[test]
    fn test_alternating_stacks() {
        let mut acc = SampleAccumulator::new();

        let py_stack1 = StackId::new(0);
        let py_stack2 = StackId::new(1);
        let native_stack = NativeStackId::new(0);

        // Alternate between two stacks
        acc.record(1, py_stack1, native_stack, 0); // new
        acc.record(1, py_stack2, native_stack, 0); // new
        acc.record(1, py_stack1, native_stack, 0); // new (not consecutive with first)
        acc.record(1, py_stack1, native_stack, 0); // merge

        assert_eq!(acc.len(), 3);
        assert_eq!(acc.total_weight(), 4);
    }
}
