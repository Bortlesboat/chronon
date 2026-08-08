#![cfg(target_os = "linux")]

//! Stackpulse-backed perf recording for `chronon run --perf`.

use std::error::Error;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chronon_formats::collectors::CaptureMetadata;

pub use stackpulse::{
    max_sample_rate, ErrorStatsFormatter, PerfSummary, SampleErrorKind, SampleErrorStats,
    MAX_SAMPLE_USER_STACK,
};

pub type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

pub const PYTHON_PERF_SUPPORT_ENV: &str = "PYTHONPERFSUPPORT";

#[derive(Debug)]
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

impl fmt::Display for PerfCommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "couldn't start `{}`", self.program)
    }
}

impl Error for PerfCommandError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(self.source.as_ref())
    }
}

#[derive(Debug)]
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

impl fmt::Display for PerfOutputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "couldn't write `{}`", self.output)
    }
}

impl Error for PerfOutputError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(self.source.as_ref())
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PerfOutputFormat {
    Flamegraph,
    Binary,
    Gecko,
    Speedscope,
    Chrometrace,
    Stackcollapse,
}

pub type PerfProgressCallback = Arc<dyn Fn(PerfProgressSnapshot) + Send + Sync + 'static>;
pub type PerfReplayProgressCallback =
    Arc<dyn Fn(PerfReplayProgressSnapshot) + Send + Sync + 'static>;
/// Invoked once, right after attach, when kernel stacks were requested but
/// the recorder's permission fallback had to disable them.
pub type KernelUnavailableCallback = Arc<dyn Fn() + Send + Sync + 'static>;

#[derive(Clone)]
pub struct PerfRunOptions {
    pub output: String,
    pub format: PerfOutputFormat,
    pub duration: Duration,
    pub rate: u64,
    pub binary_compression: bool,
    pub gecko_skip_idle: bool,
    pub full_filenames: bool,
    pub show_python_runtime: bool,
    pub hide_importlib: bool,
    pub python_version: (u8, u8, u8),
    /// Self-describing context persisted by metadata-capable output formats.
    pub capture_metadata: CaptureMetadata,
    pub include_kernel: bool,
    pub inherit_child_processes: bool,
    /// Native stack capture size in bytes. `None` defaults to
    /// [`MAX_SAMPLE_USER_STACK`], the largest sample stack the kernel
    /// accepts.
    pub native_stack_size: Option<u32>,
    pub kernel_unavailable: Option<KernelUnavailableCallback>,
    pub progress: Option<PerfProgressCallback>,
    pub replay_progress: Option<PerfReplayProgressCallback>,
}

#[derive(Clone, Debug)]
pub struct PerfProgressSnapshot {
    pub summary: PerfSummary,
    pub elapsed_secs: f64,
    pub active_processes: usize,
}

#[derive(Clone, Debug)]
pub struct PerfReplayProgressSnapshot {
    pub processed_samples: u64,
    pub total_samples: u64,
    pub output_samples: u64,
    pub filtered_stack_samples: u64,
    pub finished: bool,
}

#[derive(Clone, Debug, Default)]
pub struct PerfReplaySummary {
    pub output_samples: u64,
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
    perf_event_paranoid, preflight_spawn_command, run_attach, run_attach_with_target, run_spawn,
    run_spawn_with_target, thread_group_id,
};

/// Sidecar path for the raw perf spool.
///
/// The recorder's pid is part of the name so two concurrent runs writing to the
/// same `--output` do not truncate each other's spool. Without it both runs
/// fail while decoding a spool the other one clobbered.
#[must_use]
fn stackpulse_spool_path(output: &str) -> PathBuf {
    chronon_formats::collectors::sidecar_path(
        Path::new(output),
        &spool_name_tail(std::process::id()),
    )
}

/// The `<pid>.stackpulse` tail [`stackpulse_spool_path`] appends.
#[must_use]
fn spool_name_tail(pid: u32) -> String {
    format!("{pid}.stackpulse")
}

/// Inverse of [`spool_name_tail`]: the owning pid of a spool name tail.
#[must_use]
fn spool_owner_pid(tail: &str) -> Option<u32> {
    tail.strip_suffix(".stackpulse")?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::{stackpulse_spool_path, PerfExitStatus};

    #[test]
    fn stackpulse_spool_path_uses_sidecar_suffix() {
        let pid = std::process::id();
        assert_eq!(
            stackpulse_spool_path("profile.gecko.json").to_string_lossy(),
            format!("profile.gecko.json.{pid}.stackpulse")
        );
        assert_eq!(
            stackpulse_spool_path("profile").to_string_lossy(),
            format!("profile.{pid}.stackpulse")
        );
    }

    #[test]
    fn spool_name_tail_round_trips_through_owner_pid() {
        // The reaper parses what `stackpulse_spool_path` writes; keep them paired.
        assert_eq!(
            super::spool_owner_pid(&super::spool_name_tail(4321)),
            Some(4321)
        );
    }

    #[test]
    fn spool_owner_pid_rejects_foreign_names() {
        assert_eq!(super::spool_owner_pid("4321.stackpulse.bak"), None);
        assert_eq!(super::spool_owner_pid("svg.4321.stackpulse"), None);
        assert_eq!(super::spool_owner_pid("notapid.stackpulse"), None);
    }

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
