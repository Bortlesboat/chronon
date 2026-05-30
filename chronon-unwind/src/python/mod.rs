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
    pub(crate) mod prefetch;
    pub mod threads;

    pub use frames::{clear_last_profiled_frames, copy_stack_chunks};
    pub use threads::{
        populate_initial_state_data, ActivityRank, CpuState, ThreadInfo, ThreadSampleContext,
        ThreadStatus, ThreadUnwindResult,
    };
}

pub use locals::{collect_thread_frame_locals, FrameLocals};
