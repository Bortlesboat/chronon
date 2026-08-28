//! Python runtime readers and stack walkers for `chronon-unwind`.
//!
//! Thread iteration, frame walking, and locals extraction for live processes
//! and core files, built on the CPython readers in `chronon-python-engine`.

mod locals;
mod objects {
    //! Python object parsing from remote memory.
    pub(super) mod code;
}
pub(crate) mod stack {
    //! Stack trace collection from Python threads.
    //!
    //! This module provides frame walking and thread iteration for collecting
    //! Python stack traces from remote processes.
    pub(crate) mod bookmark;
    pub(crate) mod frames;
    pub(crate) mod prefetch;
    pub(crate) mod threads;

    pub use threads::{ActivityRank, ThreadInfo, ThreadStatus};
}

pub(crate) use locals::collect_thread_frame_locals;
pub use locals::FrameLocals;
