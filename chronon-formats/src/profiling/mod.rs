//! Samply-style profiling data structures.
//!
//! This module provides tree-based stack storage, sample accumulation,
//! frame interning, and lazy native symbolization.

mod collector;
mod frame_table;
mod native_stack_table;
mod sample_accumulator;
mod stack_table;
mod string_table;

pub use collector::{FinalizedProfile, ProfileCollector, ProfileStats};
pub use frame_table::{FrameId, FrameTable, PythonFrameKey, StoredFrame};
pub use native_stack_table::{NativeStackId, NativeStackTable};
pub use sample_accumulator::{RawSample, SampleAccumulator, SampleKey};
pub use stack_table::{StackId, StackNode, StackTable};
pub use string_table::{StringId, StringTable};
