//! Passive sampling flags shared across capture, unwind, replay, and output.

use bitflags::bitflags;

/// Coarse thread execution state as reported by the OS scheduler.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CpuState {
    /// Thread is on a run queue or actively executing on a core.
    Running,
    /// Thread is sleeping, stopped, or otherwise not runnable.
    Idle,
    /// State could not be determined, for example an unreadable `/proc` entry.
    /// A core file lands here too, since its per-thread notes carry no scheduler
    /// state and its pid does not resolve under `/proc`.
    Unknown,
}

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

impl ProfilingMode {
    /// Test whether samples in this mode need the scheduler state of each thread.
    ///
    /// Reading it costs a system call per thread, so only modes that filter on
    /// it (`Cpu`) or report it (`All`) ask for it.
    #[must_use]
    pub const fn needs_cpu_state(self) -> bool {
        matches!(self, Self::Cpu | Self::All)
    }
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
    /// Convert a scheduler state into the flags reported for `mode`.
    ///
    /// `Unknown` sets [`Self::UNKNOWN`] only in `Cpu` mode, where it decides
    /// filtering. In other modes an unreadable state carries no information.
    #[must_use]
    pub fn from_cpu_state(state: CpuState, mode: ProfilingMode) -> Self {
        match state {
            CpuState::Running => Self::ON_CPU,
            CpuState::Unknown if mode == ProfilingMode::Cpu => Self::UNKNOWN,
            CpuState::Idle | CpuState::Unknown => Self::empty(),
        }
    }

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

/// OpenTelemetry span that a thread published as active when it was sampled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TraceContext {
    /// W3C trace ID bytes.
    pub trace_id: [u8; 16],
    /// W3C span ID bytes.
    pub span_id: [u8; 8],
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODES: [ProfilingMode; 5] = [
        ProfilingMode::Wall,
        ProfilingMode::Cpu,
        ProfilingMode::Gil,
        ProfilingMode::All,
        ProfilingMode::Exception,
    ];

    #[test]
    fn only_cpu_and_all_modes_need_cpu_state() {
        for mode in MODES {
            assert_eq!(
                mode.needs_cpu_state(),
                matches!(mode, ProfilingMode::Cpu | ProfilingMode::All),
                "{mode:?}"
            );
        }
    }

    #[test]
    fn cpu_state_maps_to_status_flags() {
        for mode in MODES {
            assert_eq!(
                ThreadStatus::from_cpu_state(CpuState::Running, mode),
                ThreadStatus::ON_CPU
            );
            assert_eq!(
                ThreadStatus::from_cpu_state(CpuState::Idle, mode),
                ThreadStatus::empty()
            );
        }
    }

    #[test]
    fn unknown_cpu_state_is_flagged_only_in_cpu_mode() {
        for mode in MODES {
            let expected = if mode == ProfilingMode::Cpu {
                ThreadStatus::UNKNOWN
            } else {
                ThreadStatus::empty()
            };
            assert_eq!(
                ThreadStatus::from_cpu_state(CpuState::Unknown, mode),
                expected,
                "{mode:?}"
            );
        }
    }
}
