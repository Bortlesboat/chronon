//! Frame-related types for stack representation.

mod list;

use chronon_python_engine::FrameAddr;
use std::rc::Rc;

#[derive(Clone, Default)]
pub(crate) struct EntryFrameAddrs {
    values: Rc<[FrameAddr]>,
    start: usize,
}

impl EntryFrameAddrs {
    #[must_use]
    pub(crate) fn as_slice(&self) -> &[FrameAddr] {
        &self.values[self.start..]
    }

    pub(crate) fn drop_first(mut self) -> Option<Self> {
        if self.start == self.values.len() {
            return None;
        }
        self.start += 1;
        Some(self)
    }
}

impl From<Vec<FrameAddr>> for EntryFrameAddrs {
    fn from(values: Vec<FrameAddr>) -> Self {
        Self {
            values: values.into(),
            start: 0,
        }
    }
}

pub(crate) use chronon_python_engine::{
    FrameCacheAnchor, FrameWalkContext, StackChunkInfo, StackChunkList,
};
pub(crate) use chronon_python_engine::{FrameInfo, LocationInfo};
pub use list::{FrameList, FrameListIter, FrameRef};
