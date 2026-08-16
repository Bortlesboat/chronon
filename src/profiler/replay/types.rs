use std::num::NonZeroUsize;
use std::rc::Rc;

use chronon_unwind::FrameInfo;

use crate::profiler::collector::ReplayOptions;

#[derive(Default)]
pub(crate) struct MergeReplayOptions {
    pub(crate) downsample_stride: Option<NonZeroUsize>,
    pub(crate) collector: ReplayOptions,
}

pub(crate) type FrameTable = Box<[ReplayFrame]>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct IdentityGroup(pub(crate) usize);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct OutputPid(pub(crate) i32);

#[derive(Clone)]
pub(crate) enum ReplayFrame {
    Python(FrameInfo),
    Native(ReplayNativeFrame),
}

#[derive(Clone)]
pub(crate) struct ReplayNativeFrame {
    pub(crate) func_name: Rc<str>,
    pub(crate) file_or_module: Rc<str>,
    pub(crate) line: Option<u32>,
    pub(crate) column: Option<u32>,
    pub(crate) kind: chronon_unwind::NativeFrameKind,
}
