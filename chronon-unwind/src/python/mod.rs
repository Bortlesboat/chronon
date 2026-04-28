//! Python runtime readers and stack walkers for `chronon-unwind`.
//!
//! This module re-exports the low-level CPython readers from
//! `chronon-python-engine` and layers on thread iteration, frame walking, and
//! locals extraction for live processes and core files.

pub mod buffer {
    pub use chronon_python_engine::buffer::*;
}
pub mod locals;
pub mod objects {
    //! Python object parsing from remote memory.
    pub mod code;
    pub mod reading;

    pub mod remote {
        pub use chronon_python_engine::objects::remote::*;
    }

    pub use chronon_python_engine::objects::code::{
        make_frame_info, make_location_info, parse_linetable,
    };
    pub use chronon_python_engine::objects::reading::{
        read_ptr, read_py_bytes, read_py_long, read_py_str,
    };
    pub use chronon_python_engine::objects::remote::{
        RemoteBytesObject, RemoteCodeObject, RemoteGcRuntimeState, RemoteInterpreterFrame,
        RemoteThreadState, RemoteUnicodeObject,
    };
    pub use code::parse_code_object;
}
pub mod runtime {
    //! Python runtime detection and search.

    pub mod version {
        pub use chronon_python_engine::runtime::version::*;
    }

    pub use chronon_python_engine::runtime::search;
    pub use chronon_python_engine::runtime::search::get_py_runtime_address;
    pub use chronon_python_engine::runtime::version::PythonRuntime;
}
pub mod stack {
    //! Stack trace collection from Python threads.
    //!
    //! This module provides frame walking and thread iteration for collecting
    //! Python stack traces from remote processes.
    pub mod frames;
    pub mod threads;

    pub use frames::{clear_last_profiled_frames, copy_stack_chunks, FrameWalker};
    pub use threads::{
        populate_initial_state_data, unwind_frames_only, unwind_stack_for_thread, ActivityRank,
        CpuState, ThreadInfo, ThreadSampleContext, ThreadStatus, ThreadUnwindResult,
    };
}

pub use chronon_python_engine::buffer::{
    get_member_address, get_member_i32, get_member_i64, get_member_i8, get_member_isize,
    get_member_u32, get_member_u64, get_member_usize, BufferReadable,
};
pub use chronon_python_engine::objects::remote::{
    RemoteBytesObject, RemoteCodeObject, RemoteGcRuntimeState, RemoteInterpreterFrame,
    RemoteThreadState, RemoteUnicodeObject,
};
pub use chronon_python_engine::offsets::{
    debug_offsets_size_for_version, parse_debug_offsets, parse_debug_offsets_312, PyDebugOffsets,
    PyDebugOffsetsHeader,
};
pub use locals::{collect_thread_frame_locals, FrameLocals};
pub use objects::{parse_code_object, read_py_bytes, read_py_str};
pub use runtime::{get_py_runtime_address, PythonRuntime};
pub use stack::{
    clear_last_profiled_frames, copy_stack_chunks, populate_initial_state_data, unwind_frames_only,
    unwind_stack_for_thread, ActivityRank, CpuState, FrameWalker, ThreadInfo, ThreadSampleContext,
    ThreadStatus, ThreadUnwindResult,
};
