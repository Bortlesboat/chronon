//! Profiling mode and thread state types.

/// Specifies the profiling mode for stack sampling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProfilingMode {
    /// Every thread, without reading the OS scheduler state, so `ON_CPU` is
    /// never set. The mode for wall-clock profiling.
    #[default]
    Wall = 0,
    /// Only threads the OS reports as running on a core.
    Cpu = 1,
    /// Only the thread holding the GIL.
    Gil = 2,
    /// Every thread, as `Wall`, plus the scheduler state read, so samples carry
    /// `ON_CPU` as well. That bit is the only difference from `Wall`.
    All = 3,
    /// Only threads with a live exception. Needs Python 3.15: earlier versions
    /// either do not export the offsets this reads or, for a patched 3.12, give
    /// them different semantics, so they are excluded by version.
    Exception = 4,
}

/// Specifies which threads to profile during stack unwinding.
///
/// This enum replaces the confusing `(all_threads: bool, only_active_thread: bool)`
/// pattern with explicit, mutually exclusive variants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThreadSelection {
    /// Profile all threads in the process
    #[default]
    AllThreads,
    /// Profile only the main thread
    MainThread,
    /// Profile only the currently active thread (GIL holder)
    OnlyActive,
}

impl From<ProfilingMode> for ThreadSelection {
    fn from(mode: ProfilingMode) -> Self {
        match mode {
            ProfilingMode::Gil => Self::OnlyActive,
            ProfilingMode::Wall
            | ProfilingMode::Cpu
            | ProfilingMode::All
            | ProfilingMode::Exception => Self::AllThreads,
        }
    }
}
