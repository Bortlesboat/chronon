//! Passive sampling flags shared across capture, unwind, replay, and output.

use bitflags::bitflags;

/// Stack sampling mode.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum ProfilingMode {
    #[default]
    Wall = 0,
    Cpu = 1,
    Gil = 2,
    All = 3,
    Exception = 4,
}

bitflags! {
    /// Runtime and scheduler state observed for one thread sample.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
    pub struct ThreadStatus: u32 {
        const HAS_GIL = 1 << 0;
        const ON_CPU = 1 << 1;
        const UNKNOWN = 1 << 2;
        const GIL_REQUESTED = 1 << 3;
        const HAS_EXCEPTION = 1 << 4;
        const IN_GC = 1 << 5;
    }
}

impl ThreadStatus {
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
pub enum ActivityRank {
    Idle,
    HasException,
    GilRequested,
    OnCpu,
    HasGil,
}
