//! Sample error statistics for tracking profiling failures.
//!
//! This module provides types for tracking and reporting the various
//! error conditions that can cause sample failures during profiling.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};

use chronon_native_engine::NativeFramehopErrorKind;

pub(crate) fn record_native_unwind_outcome(
    stats: &SampleErrorStats,
    collect_stats: bool,
    result: std::result::Result<&chronon_native_engine::NativeUnwindStopReason, &crate::Error>,
) {
    if !collect_stats {
        return;
    }
    let error = match result {
        Ok(reason) => sample_error_for_stop_reason(reason),
        Err(_) => Some(SampleErrorKind::NativeStackRead),
    };
    if let Some(error) = error {
        stats.record(error);
    }
}

fn sample_error_for_stop_reason(
    reason: &chronon_native_engine::NativeUnwindStopReason,
) -> Option<SampleErrorKind> {
    use chronon_native_engine::NativeUnwindStopReason;
    match reason {
        NativeUnwindStopReason::Complete => None,
        NativeUnwindStopReason::MaxFrames => Some(SampleErrorKind::NativeStackMaxFrames),
        NativeUnwindStopReason::FramehopError(kind) => Some(sample_error_for_framehop(*kind)),
    }
}

pub(crate) fn sample_error_for_framehop(kind: NativeFramehopErrorKind) -> SampleErrorKind {
    match kind {
        NativeFramehopErrorKind::CouldNotReadStack => SampleErrorKind::NativeStackTruncated,
        NativeFramehopErrorKind::DidNotAdvance => SampleErrorKind::NativeFramehopDidNotAdvance,
        NativeFramehopErrorKind::ReturnAddressIsNull => {
            SampleErrorKind::NativeFramehopReturnAddressNull
        }
        NativeFramehopErrorKind::FramepointerUnwindingMovedBackwards => {
            SampleErrorKind::NativeFramehopMovedBackwards
        }
        NativeFramehopErrorKind::IntegerOverflow => SampleErrorKind::NativeFramehopIntegerOverflow,
    }
}

/// Declare [`SampleErrorKind`] together with everything reports need from it, so
/// a new kind cannot be added without a category, a description, and a slot in
/// `ALL`.
macro_rules! sample_error_kinds {
    ($($category:literal { $($(#[$meta:meta])* $variant:ident = $discriminant:literal => $description:literal,)* })*) => {
        /// Categories of sample failures for statistics tracking.
        ///
        /// Each variant represents a distinct failure reason that can occur
        /// during stack sampling. These are designed to be distinguishable
        /// for debugging and optimization purposes.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        #[repr(u8)]
        pub enum SampleErrorKind {
            $($($(#[$meta])* $variant = $discriminant,)*)*
        }

        impl SampleErrorKind {
            /// All variants for iteration, in declaration order so display stays
            /// grouped by category.
            pub const ALL: &'static [SampleErrorKind] = &[$($(SampleErrorKind::$variant,)*)*];

            /// Category name for grouping in display.
            #[must_use]
            pub const fn category(self) -> &'static str {
                match self {
                    $($(Self::$variant)|* => $category,)*
                }
            }

            /// Short human-readable description.
            #[must_use]
            pub const fn description(self) -> &'static str {
                match self {
                    $($(Self::$variant => $description,)*)*
                }
            }
        }
    };
}

sample_error_kinds! {
    // Discriminants are grouped in tens by category so a new kind slots in next
    // to its siblings without renumbering.
    "Stack Chunks" {
        /// Stack chunk size is 0 or exceeds 64MB limit
        StackChunkInvalidSize = 0 => "Invalid chunk size",
        /// Failed to read stack chunk from remote memory
        StackChunkReadFailure = 1 => "Chunk read failure",
        /// Stack chunk list cycle detected (corrupted remote memory)
        StackChunkCycle = 2 => "Chunk list cycle",
        /// Too many stack chunks (possible corrupted chunk list)
        StackChunkTooMany = 3 => "Too many chunks",
    }

    "Frame Parsing" {
        /// Unknown frame owner type
        FrameUnknownOwner = 10 => "Unknown frame owner",
        /// Initial frame was owned by a frame object (e.g. sys._getframe() keeping it alive)
        FrameInitialFrameObjectOwned = 13 => "Initial frame: held by frame object (sys._getframe)",
        /// Failed to read an interpreter frame from remote memory
        FrameReadFailure = 14 => "Frame read failure",
    }

    "Frame Chain" {
        /// Too many frames in chain (>1024, possible infinite loop)
        FrameChainTooMany = 20 => "Too many frames",
        /// Broken frame chain (expected vs actual address mismatch)
        FrameChainBroken = 21 => "Broken chain",
        /// Incomplete walk (didn't reach base frame)
        FrameChainIncomplete = 22 => "Incomplete walk",
        /// Bookmarked frames returned during the stack read.
        FrameStackChanged = 23 => "Frames returned during read",
    }

    "Code Objects" {
        /// Failed to read code object from remote memory
        CodeObjectReadFailure = 30 => "Read failure",
        /// NULL TLBC pointer (free-threaded Python)
        CodeObjectTlbcNull = 31 => "NULL TLBC pointer",
        /// Invalid TLBC array size
        CodeObjectTlbcInvalidSize = 32 => "Invalid TLBC size",
    }

    "Thread State" {
        /// Failed to read thread state from remote memory
        ThreadStateReadFailure = 40 => "Read failure",
        /// A sleeping thread woke during a stack read.
        ThreadRanDuringRead = 41 => "Thread woke during read",
    }

    "Native Unwinding" {
        /// Failed to capture thread registers
        NativeRegisterCapture = 50 => "Register capture failed",
        /// Failed to read native stack memory
        NativeStackRead = 51 => "Stack read failed",
        /// Native stack copy was too small and unwind was truncated
        NativeStackTruncated = 52 => "Stack copy too small (truncated unwind)",
        /// Framehop error: unwinding did not advance frame/stack pointer
        NativeFramehopDidNotAdvance = 53 => "Framehop: did not advance",
        /// Framehop error: return address became NULL
        NativeFramehopReturnAddressNull = 54 => "Framehop: return address is NULL",
        /// Framehop error: frame pointer unwinding moved backwards
        NativeFramehopMovedBackwards = 55 => "Framehop: frame pointer moved backwards",
        /// Framehop error: integer overflow during unwind calculations
        NativeFramehopIntegerOverflow = 56 => "Framehop: integer overflow",
        /// Native unwind stopped at the configured frame limit
        NativeStackMaxFrames = 57 => "Frame limit reached (truncated unwind)",
        /// Failed to capture a stopped native thread's registers or stack.
        NativeThreadCapture = 58 => "Thread capture failed",
    }

    "Stack Merging" {
        /// A Python frame group lacked an entry-frame address
        MergeMissingEntryFrame = 60 => "Python group missing entry-frame address",
        /// An entry frame address did not fit a captured native activation
        MergeUnmappedEntryFrame = 62 => "Entry frame outside captured native stack",
    }

    "Thread List" {
        /// Thread list cycle detected (corrupted remote memory)
        ThreadListCycle = 70 => "Cycle detected",
        /// Too many threads (>4096, possible corrupted thread list)
        ThreadListTooMany = 71 => "Too many threads",
    }
}

/// Counters are indexed by discriminant, so the arrays have to span the largest
/// one rather than just the number of variants.
const ERROR_KIND_COUNT: usize = {
    let mut highest = 0;
    let mut index = 0;
    while index < SampleErrorKind::ALL.len() {
        let discriminant = SampleErrorKind::ALL[index] as usize;
        if discriminant > highest {
            highest = discriminant;
        }
        index += 1;
    }
    highest + 1
};

impl fmt::Display for SampleErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.description())
    }
}

/// Atomic counters for sample error statistics.
///
/// Uses a fixed-size array indexed by [`SampleErrorKind`] discriminant
/// for O(1) access with no allocations. Thread-safe via atomic operations.
/// Counters use relaxed atomic ordering.
///
/// Each accessor is an independent snapshot. Concurrent updates can make a
/// total differ from counts read immediately before or after it.
pub struct SampleErrorStats {
    counts: [AtomicU64; ERROR_KIND_COUNT],
}

impl SampleErrorStats {
    /// Record an error occurrence. O(1), zero-allocation.
    #[inline]
    pub fn record(&self, kind: SampleErrorKind) {
        self.record_count(kind, 1);
    }

    #[inline]
    pub(crate) fn record_count(&self, kind: SampleErrorKind, count: u64) {
        self.counts[kind as usize].fetch_add(count, Ordering::Relaxed);
    }

    /// Get count for a specific error kind.
    #[inline]
    pub fn get(&self, kind: SampleErrorKind) -> u64 {
        self.counts[kind as usize].load(Ordering::Relaxed)
    }

    /// Add every count to `target` and reset this instance.
    pub(crate) fn drain_into(&mut self, target: &SampleErrorStats) {
        for (count, target) in self.counts.iter_mut().zip(&target.counts) {
            let value = std::mem::take(count.get_mut());
            if value != 0 {
                target.fetch_add(value, Ordering::Relaxed);
            }
        }
    }

    /// Reset every count to zero.
    pub(crate) fn clear(&mut self) {
        for count in &mut self.counts {
            *count.get_mut() = 0;
        }
    }

    /// Total errors across all categories.
    pub fn total(&self) -> u64 {
        self.counts.iter().map(|c| c.load(Ordering::Relaxed)).sum()
    }

    /// Iterate over all non-zero error counts.
    pub fn iter_nonzero(&self) -> impl Iterator<Item = (SampleErrorKind, u64)> + '_ {
        SampleErrorKind::ALL.iter().filter_map(|&kind| {
            let count = self.get(kind);
            if count > 0 {
                Some((kind, count))
            } else {
                None
            }
        })
    }
}

impl Default for SampleErrorStats {
    fn default() -> Self {
        Self {
            counts: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_category_grouping() {
        // Verify that related errors share categories
        assert_eq!(
            SampleErrorKind::StackChunkInvalidSize.category(),
            SampleErrorKind::StackChunkReadFailure.category()
        );
        assert_eq!(
            SampleErrorKind::StackChunkCycle.category(),
            SampleErrorKind::StackChunkInvalidSize.category()
        );
        assert_eq!(
            SampleErrorKind::StackChunkTooMany.category(),
            SampleErrorKind::StackChunkInvalidSize.category()
        );
        assert_eq!(
            SampleErrorKind::FrameChainTooMany.category(),
            SampleErrorKind::FrameChainIncomplete.category()
        );
        assert_eq!(
            SampleErrorKind::NativeRegisterCapture.category(),
            SampleErrorKind::NativeStackRead.category()
        );
    }

    // SampleErrorStats basic operations
    #[test]
    fn test_new_stats_are_zero() {
        let stats = SampleErrorStats::default();
        for kind in SampleErrorKind::ALL {
            assert_eq!(stats.get(*kind), 0, "{kind:?} should start at 0");
        }
        assert_eq!(stats.total(), 0);
    }

    #[test]
    fn test_record_and_get() {
        let stats = SampleErrorStats::default();

        stats.record(SampleErrorKind::FrameChainIncomplete);
        assert_eq!(stats.get(SampleErrorKind::FrameChainIncomplete), 1);

        stats.record(SampleErrorKind::FrameChainIncomplete);
        assert_eq!(stats.get(SampleErrorKind::FrameChainIncomplete), 2);

        stats.record(SampleErrorKind::StackChunkReadFailure);
        assert_eq!(stats.get(SampleErrorKind::StackChunkReadFailure), 1);
        assert_eq!(stats.get(SampleErrorKind::FrameUnknownOwner), 0);
        assert_eq!(stats.total(), 3);
    }

    #[test]
    fn test_drain_into_moves_counts_and_resets() {
        let mut pending = SampleErrorStats::default();
        let total = SampleErrorStats::default();
        total.record(SampleErrorKind::FrameChainIncomplete);

        pending.record(SampleErrorKind::FrameChainIncomplete);
        pending.record(SampleErrorKind::FrameReadFailure);
        pending.drain_into(&total);

        assert_eq!(total.get(SampleErrorKind::FrameChainIncomplete), 2);
        assert_eq!(total.get(SampleErrorKind::FrameReadFailure), 1);
        assert_eq!(pending.total(), 0);
    }

    #[test]
    fn test_clear_resets_counts() {
        let mut stats = SampleErrorStats::default();
        stats.record(SampleErrorKind::CodeObjectReadFailure);
        stats.clear();
        assert_eq!(stats.total(), 0);
    }

    #[test]
    fn test_iter_nonzero_empty() {
        let stats = SampleErrorStats::default();
        assert!(stats.iter_nonzero().next().is_none());
    }

    #[test]
    fn test_iter_nonzero() {
        let stats = SampleErrorStats::default();
        stats.record(SampleErrorKind::FrameChainBroken);
        stats.record(SampleErrorKind::FrameChainBroken);
        stats.record(SampleErrorKind::MergeMissingEntryFrame);

        let nonzero: Vec<_> = stats.iter_nonzero().collect();
        assert_eq!(nonzero.len(), 2);

        assert!(nonzero.contains(&(SampleErrorKind::FrameChainBroken, 2)));
        assert!(nonzero.contains(&(SampleErrorKind::MergeMissingEntryFrame, 1)));
    }

    #[test]
    fn test_iter_nonzero_preserves_order() {
        let stats = SampleErrorStats::default();
        // Record in reverse order
        stats.record(SampleErrorKind::MergeMissingEntryFrame);
        stats.record(SampleErrorKind::StackChunkInvalidSize);

        let nonzero: Vec<_> = stats.iter_nonzero().collect();

        // Should be in ALL order, not recording order
        assert_eq!(nonzero[0].0, SampleErrorKind::StackChunkInvalidSize);
        assert_eq!(nonzero[1].0, SampleErrorKind::MergeMissingEntryFrame);
    }

    // Thread safety (basic verification)
    #[test]
    fn test_concurrent_recording() {
        use std::sync::Arc;
        use std::thread;

        let stats = Arc::new(SampleErrorStats::default());
        let num_threads: u64 = 4;
        let records_per_thread: u64 = 1000;

        let handles: Vec<_> = (0..num_threads)
            .map(|_| {
                let stats = Arc::clone(&stats);
                thread::spawn(move || {
                    for _ in 0..records_per_thread {
                        stats.record(SampleErrorKind::FrameChainIncomplete);
                    }
                })
            })
            .collect();

        for handle in handles {
            handle.join().unwrap();
        }

        assert_eq!(
            stats.get(SampleErrorKind::FrameChainIncomplete),
            num_threads * records_per_thread
        );
    }
}
