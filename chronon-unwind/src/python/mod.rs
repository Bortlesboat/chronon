//! Python runtime readers and stack walkers for `chronon-unwind`.
//!
//! Thread iteration, frame walking, and locals extraction for live processes
//! and core files, built on the CPython readers in `chronon-python-engine`.

pub mod locals;
pub mod objects {
    //! Python object parsing from remote memory.
    pub mod code;
}
pub mod runtime {
    //! Python runtime detection and search.

    pub use chronon_python_engine::runtime::search;
}
pub mod stack {
    //! Stack trace collection from Python threads.
    //!
    //! This module provides frame walking and thread iteration for collecting
    //! Python stack traces from remote processes.
    pub mod frames;
    pub(crate) mod prefetch;
    pub mod threads;

    pub use frames::copy_stack_chunks;
    pub use threads::{
        populate_initial_state_data, ActivityRank, CpuState, ThreadInfo, ThreadSampleContext,
        ThreadStatus, ThreadUnwindResult,
    };
}

pub use locals::{collect_thread_frame_locals, FrameLocals};
