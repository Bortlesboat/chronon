use chronon_unwind::HybridFrame;
use std::num::NonZeroUsize;

use crate::profiler::collector::CollectorOptions;

#[derive(Default)]
/// Collector and downsampling settings for a merged replay.
pub struct MergeReplayOptions {
    /// Keep one sample from each run of this many samples per output process.
    pub downsample_stride: Option<NonZeroUsize>,
    /// Filters and labels applied by the output collector.
    pub collector: CollectorOptions,
}

/// Materialized frames indexed by the binary profile's frame references.
pub type FrameTable = Box<[HybridFrame]>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
/// Namespace shared by spools from the same capture bundle.
pub struct IdentityGroup(pub usize);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
/// Process ID after any collision-avoiding merge remapping.
pub struct OutputPid(pub i32);
