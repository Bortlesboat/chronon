//! Python object parsing from remote memory.
//!
//! This module provides typed wrappers for reading Python objects from
//! a remote process using runtime offsets from `PyDebugOffsets`.

pub mod code;
pub mod reading;
pub mod remote;

pub use code::{make_frame_info, make_location_info, parse_linetable};
pub use reading::{read_ptr, read_py_bytes, read_py_long, read_py_str};
pub use remote::{
    RemoteBytesObject, RemoteCodeObject, RemoteGcRuntimeState, RemoteInterpreterFrame,
    RemoteThreadState, RemoteUnicodeObject,
};
