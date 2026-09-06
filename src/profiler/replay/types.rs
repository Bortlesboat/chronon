use chronon_unwind::HybridFrame;
use std::num::NonZeroUsize;

use crate::profiler::collector::CollectorOptions;

#[derive(Default)]
pub(crate) struct MergeReplayOptions {
    pub(crate) downsample_stride: Option<NonZeroUsize>,
    pub(crate) collector: CollectorOptions,
}

pub(crate) type FrameTable = Box<[HybridFrame]>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct IdentityGroup(pub(crate) usize);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct OutputPid(pub(crate) i32);
