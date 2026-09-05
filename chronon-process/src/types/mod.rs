//! Shared address and register types used by process-access APIs.

pub(crate) mod address;
pub(crate) mod frame;
pub(crate) mod native;
pub(crate) mod registers;
pub(crate) mod sample;
pub(crate) mod stack;
mod unwind_diagnostics;
