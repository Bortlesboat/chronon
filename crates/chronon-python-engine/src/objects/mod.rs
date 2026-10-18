//! Python object parsing from remote memory.
//!
//! This module provides typed wrappers for reading Python objects from
//! a remote process using runtime offsets from `PyDebugOffsets`.

mod capture;
pub mod code;
mod interpreter;
pub mod locals;
pub mod preview;
mod reading;
pub mod remote;
mod unicode;

pub use capture::{CaptureBudget, CaptureLimits, CaptureMemory};
pub use code::parse_linetable;
pub use interpreter::{
    clear_last_profiled_frames, find_main_interpreter, read_interpreters_head,
    InterpreterStateWalk, LinkedListWalkError, RemoteInterpreterState,
    RemoteInterpreterStateReadSpec, ThreadStateWalk,
};
pub use locals::{LocalRenderMode, Variable};
pub use preview::ValueKind;
pub use reading::{read_ptr, read_py_bytes_raw};
pub use unicode::read_py_unicode_raw;
