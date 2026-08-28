//! Frame-related types for stack representation.

mod list;

pub(crate) use chronon_python_engine::{EntryFrameState, FrameInfo};
pub(crate) use chronon_python_engine::{StackChunkInfo, StackChunkList};
pub use list::{FrameList, FrameListIter, FrameRef};
