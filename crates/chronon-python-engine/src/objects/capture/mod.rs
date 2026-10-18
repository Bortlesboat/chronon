//! Read Python objects into owned value records within fixed limits.

mod budget;
mod builder;
mod model;
mod traits;

pub(in crate::objects) use crate::preview::ValueKind;
pub use budget::{CaptureBudget, CaptureLimits, CaptureMemory};
pub(in crate::objects) use builder::{capture, CapturePolicy};
pub(in crate::objects) use model::{ChildAddresses, ObjectInfo};
pub(in crate::objects) use traits::{ChildReader, ObjectReader};

pub(in crate::objects) use budget::{reserve_hash_entries, reserve_hash_set_entries};
