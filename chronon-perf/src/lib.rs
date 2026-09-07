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

#[must_use]
pub fn python_perf_map_path(pid: i32) -> PathBuf {
    PathBuf::from(format!("/tmp/perf-{pid}.map"))
}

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
pub struct PerfRunOptions {
    pub output: String,
    pub duration: Duration,
    pub rate: u64,
    pub include_kernel: bool,
    pub inherit_child_processes: bool,
    /// Native stack capture size in bytes. `None` defaults to
    /// [`MAX_SAMPLE_USER_STACK`], the largest sample stack the kernel
    /// accepts.
    pub native_stack_size: Option<u32>,
    pub kernel_unavailable: Option<KernelUnavailableCallback>,
    pub progress: Option<PerfProgressCallback>,
}

#[derive(Clone, Debug)]
pub struct PerfProgressSnapshot {
    pub phase: PerfProgressPhase,
    pub summary: PerfSummary,
    pub elapsed_secs: f64,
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

#[must_use]
pub fn dropped_sample_count(summary: &PerfSummary) -> u64 {
    summary.missing_pid_samples
        + summary.missing_tid_samples
        + summary.idle_tid_samples
        + summary.missing_timestamp_samples
        + summary.empty_stack_samples
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PerfExitStatus {
    pub code: Option<i32>,
    pub signal: Option<i32>,
}

impl PerfExitStatus {
    #[must_use]
    pub fn exit_code(self) -> Option<i32> {
        self.code.or_else(|| self.signal.map(|signal| 128 + signal))
    }
}

#[derive(Clone, Debug)]
pub struct PerfRunOutcome {
    pub summary: PerfSummary,
    pub elapsed_secs: f64,
    pub exit_status: Option<PerfExitStatus>,
    pub replay: PerfReplaySummary,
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
