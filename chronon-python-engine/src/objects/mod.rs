//! Python object parsing from remote memory.
//!
//! This module provides typed wrappers for reading Python objects from
//! a remote process using runtime offsets from `PyDebugOffsets`.

pub mod code;
mod graph;
pub mod locals;
pub mod preview;
pub mod reading;
pub mod remote;
mod unicode;

pub use code::parse_linetable;
pub use graph::NodeKind;
pub use locals::{LocalBinding, LocalRenderMode};
pub use reading::{
    read_ptr, read_py_bytes_preview, read_py_bytes_raw, read_py_long, read_py_str_preview,
    read_py_str_raw,
};
pub use remote::{
    RemoteBytesObject, RemoteCodeObject, RemoteGcRuntimeState, RemoteInterpreterFrame,
    RemoteThreadState,
};
