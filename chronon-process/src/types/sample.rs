//! Passive sampling flags shared across capture, unwind, replay, and output.

use bitflags::bitflags;

/// Stack sampling mode.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum ProfilingMode {
    /// Keep samples regardless of scheduler state.
    #[default]
    Wall = 0,
    /// Keep only samples marked as on CPU.
    Cpu = 1,
    /// Keep only samples from the thread that holds the GIL.
    Gil = 2,
    /// Keep every sample and preserve all recorded states.
    All = 3,
    /// Keep only samples from threads with a current exception.
    Exception = 4,
}

bitflags! {
    /// Runtime and scheduler state observed for one thread sample.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
    pub struct ThreadStatus: u32 {
        /// The thread held the Python GIL.
        const HAS_GIL = 1 << 0;
        /// The operating system reported the thread on CPU.
        const ON_CPU = 1 << 1;
        /// Runtime state could not be determined.
        const UNKNOWN = 1 << 2;
        /// The thread was waiting to acquire the GIL.
        const GIL_REQUESTED = 1 << 3;
        /// The thread had a current Python exception.
        const HAS_EXCEPTION = 1 << 4;
        /// The thread was running Python garbage collection.
        const IN_GC = 1 << 5;
    }
}

impl ThreadStatus {
    /// Test whether this sample is outside the selected profiling mode.
    #[must_use]
    pub fn should_skip(&self, mode: ProfilingMode) -> bool {
        match mode {
            ProfilingMode::Cpu => !self.contains(Self::ON_CPU),
            ProfilingMode::Gil => !self.contains(Self::HAS_GIL),
            ProfilingMode::Exception => !self.contains(Self::HAS_EXCEPTION),
            ProfilingMode::Wall | ProfilingMode::All => false,
        }
    }

    #[must_use]
    /// Rank states from idle through exception, GIL wait, CPU use, and GIL use.
    ///
    /// The first matching state wins when a sample contains several flags.
    pub fn activity_rank(&self) -> ActivityRank {
        if self.contains(Self::HAS_GIL) {
            ActivityRank::HasGil
        } else if self.contains(Self::ON_CPU) {
            ActivityRank::OnCpu
        } else if self.contains(Self::GIL_REQUESTED) {
            ActivityRank::GilRequested
        } else if self.contains(Self::HAS_EXCEPTION) {
            ActivityRank::HasException
        } else {
            ActivityRank::Idle
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
/// Activity order used to select the most active state in a group.
pub enum ActivityRank {
    /// No stronger activity flag was present.
    Idle,
    /// A Python exception was active.
    HasException,
    /// The thread requested the GIL.
    GilRequested,
    /// The thread was on CPU.
    OnCpu,
    /// The thread held the GIL.
    HasGil,
}
