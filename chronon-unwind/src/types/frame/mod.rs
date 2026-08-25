//! Frame-related types for stack representation.

mod list;

use chronon_python_engine::FrameAddr;
use std::rc::Rc;

#[derive(Clone, Default)]
pub(crate) struct EntryFrameAddrs {
    slice: Option<EntryFrameSlice>,
}

#[derive(Clone)]
struct EntryFrameSlice {
    values: Rc<[FrameAddr]>,
    start: usize,
}

impl EntryFrameAddrs {
    #[must_use]
    pub(crate) fn as_slice(&self) -> &[FrameAddr] {
        self.slice
            .as_ref()
            .map_or(&[], |slice| &slice.values[slice.start..])
    }

    pub(crate) fn drop_first(mut self) -> Option<Self> {
        let slice = self.slice.as_mut()?;
        slice.start += 1;
        if slice.start == slice.values.len() {
            self.slice = None;
        }
        Some(self)
    }
}

impl From<Vec<FrameAddr>> for EntryFrameAddrs {
    fn from(values: Vec<FrameAddr>) -> Self {
        if values.is_empty() {
            Self::default()
        } else {
            Self {
                slice: Some(EntryFrameSlice {
                    values: values.into(),
                    start: 0,
                }),
            }
        }
    }
}

pub(crate) use chronon_python_engine::{
    FrameCacheAnchor, FrameWalkContext, StackChunkInfo, StackChunkList,
};
pub(crate) use chronon_python_engine::{FrameInfo, LocationInfo};
pub use list::{FrameList, FrameListIter, FrameRef};
