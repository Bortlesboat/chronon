//! Profiling mode and thread state types.

/// Specifies the profiling mode for stack sampling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProfilingMode {
    #[default]
    Wall = 0,
    Cpu = 1,
    Gil = 2,
    All = 3,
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
