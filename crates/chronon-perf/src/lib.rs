#![cfg(target_os = "linux")]

//! Stackpulse-backed perf recording for `chronon run --perf`.

use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

pub use stackpulse::record::{
    max_sample_rate, RecordingSummary as PerfSummary, SampleErrorKind, SampleErrorStats,
    UnwindFallbackKind, UnwindFallbackStats, MAX_SAMPLE_USER_STACK,
};

pub type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

/// Environment variable that asks supported Python runtimes to write perf maps.
pub const PYTHON_PERF_SUPPORT_ENV: &str = "PYTHONPERFSUPPORT";

#[derive(Debug, thiserror::Error)]
#[error("couldn't start `{program}`")]
pub struct PerfCommandError {
    program: String,
    source: Box<dyn Error + Send + Sync>,
}

impl PerfCommandError {
    #[must_use]
    pub fn new(program: impl Into<String>, source: Box<dyn Error + Send + Sync>) -> Self {
        Self {
            program: program.into(),
            source,
        }
    }

    #[must_use]
    pub fn program(&self) -> &str {
        &self.program
    }
}

#[derive(Debug, thiserror::Error)]
#[error("couldn't write `{output}`")]
pub struct PerfOutputError {
    output: String,
    source: Box<dyn Error + Send + Sync>,
}

impl PerfOutputError {
    #[must_use]
    pub fn new(output: impl Into<String>, source: Box<dyn Error + Send + Sync>) -> Self {
        Self {
            output: output.into(),
            source,
        }
    }

    #[must_use]
    pub fn output(&self) -> &str {
        &self.output
    }
}

#[derive(Debug, thiserror::Error)]
#[error("perf replay interrupted by user")]
/// Replay stopped after a second user interrupt.
pub struct PerfReplayCancelled;

/// Return the conventional path for a process's Python perf map.
#[must_use]
pub fn python_perf_map_path(pid: i32) -> PathBuf {
    PathBuf::from(format!("/tmp/perf-{pid}.map"))
}

/// Callback for progress snapshots emitted during capture and replay.
pub type PerfProgressCallback = Arc<dyn Fn(PerfProgressSnapshot) + Send + Sync + 'static>;
/// Invoked once, right after attach, when kernel stacks were requested but
/// the recorder's permission fallback had to disable them.
pub type KernelUnavailableCallback = Arc<dyn Fn() + Send + Sync + 'static>;

/// Recording metadata available when the output collector is constructed.
#[derive(Clone, Copy, Debug)]
pub struct PerfCollectorContext {
    /// Root process of the recorded process tree.
    pub root_pid: i32,
    /// Recording start time on the Unix timeline, in microseconds.
    pub start_timestamp_us: u64,
    /// Requested interval between samples, in microseconds.
    pub sample_interval_us: u64,
}

#[derive(Clone)]
/// Settings for one attach or spawn recording.
pub struct PerfRunOptions {
    /// Path or endpoint handled by the output collector.
    pub output: String,
    /// Maximum capture time. Zero records until the process exits or the user stops it.
    pub duration: Duration,
    /// Requested samples per second. Zero uses the kernel limit.
    pub rate: u64,
    /// Include kernel frames when permissions allow it.
    pub include_kernel: bool,
    /// Keep recording descendants after their parent exits.
    pub inherit_child_processes: bool,
    /// Native stack capture size in bytes. `None` defaults to
    /// [`MAX_SAMPLE_USER_STACK`], the largest sample stack the kernel
    /// accepts.
    pub native_stack_size: Option<u32>,
    /// Called when the recorder must drop requested kernel stacks.
    pub kernel_unavailable: Option<KernelUnavailableCallback>,
    /// Called periodically during recording and finalization.
    pub progress: Option<PerfProgressCallback>,
}

/// A point-in-time view of perf capture progress.
#[derive(Clone, Debug)]
pub struct PerfProgressSnapshot {
    /// Current recording phase.
    pub phase: PerfProgressPhase,
    pub summary: PerfSummary,
    /// Seconds since recording started.
    pub elapsed_secs: f64,
    /// Processes that still have active perf events.
    pub active_processes: usize,
}

/// Work currently performed by `chronon run --perf`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PerfProgressPhase {
    /// Capturing samples from the target.
    Recording,
    /// Draining captured samples and finishing the output collectors.
    Finalizing,
}

/// Counts produced while replaying a perf recording.
#[derive(Clone, Debug, Default)]
pub struct PerfReplaySummary {
    /// Highest sample count reported by the configured output collectors.
    pub output_samples: u64,
    /// Samples written locally, or zero when no local collector is configured.
    pub local_output_samples: u64,
    /// Samples discarded because their stack contained no usable frames.
    pub filtered_stack_samples: u64,
}

/// Count samples that could not become profile entries.
///
/// This excludes stack samples that replay filtered after decoding. Those are
/// reported by [`PerfReplaySummary::filtered_stack_samples`].
#[must_use]
pub fn dropped_sample_count(summary: &PerfSummary) -> u64 {
    summary.missing_pid_samples
        + summary.missing_tid_samples
        + summary.idle_tid_samples
        + summary.missing_timestamp_samples
        + summary.empty_stack_samples
}

/// Exit information for a spawned recording target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PerfExitStatus {
    /// Normal process exit code, when the process called `exit` or returned.
    pub code: Option<i32>,
    /// Signal that terminated the process, when applicable.
    pub signal: Option<i32>,
}

impl PerfExitStatus {
    /// Convert the status to the shell convention of `128 + signal`.
    #[must_use]
    pub fn exit_code(self) -> Option<i32> {
        self.code.or_else(|| self.signal.map(|signal| 128 + signal))
    }
}

/// Final counters and target status from one perf recording.
#[derive(Clone, Debug)]
pub struct PerfRunOutcome {
    pub summary: PerfSummary,
    /// Recording time before finalization.
    pub elapsed_secs: f64,
    /// Spawned target status. Attach recordings do not own the target.
    pub exit_status: Option<PerfExitStatus>,
    /// Counters produced while converting the spool to output formats.
    pub replay: PerfReplaySummary,
    /// Sample rate selected after applying the kernel limit.
    pub effective_rate: u32,
}

mod linux;

pub use linux::{
    perf_event_paranoid, preflight_spawn_command, run_attach, run_spawn_with_target,
    thread_group_id,
};

#[cfg(test)]
mod tests {
    use super::PerfExitStatus;

    #[test]
    fn perf_exit_status_prefers_exit_code_over_signal() {
        assert_eq!(
            PerfExitStatus {
                code: Some(7),
                signal: Some(9)
            }
            .exit_code(),
            Some(7)
        );
    }

    #[test]
    fn perf_exit_status_maps_signal_to_shell_code() {
        assert_eq!(
            PerfExitStatus {
                code: None,
                signal: Some(15)
            }
            .exit_code(),
            Some(143)
        );
    }
}
