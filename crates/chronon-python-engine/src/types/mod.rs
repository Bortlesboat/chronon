//! Python-specific type definitions.

pub(crate) mod address;
pub(super) mod frame;
pub(crate) mod tlbc;

pub(crate) use address::{checked_remote_add, checked_remote_offset, checked_remote_sub};
