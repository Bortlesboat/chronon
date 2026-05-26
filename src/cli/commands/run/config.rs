//! Shared configuration helpers for `chronon run`.

use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use chronon_process::startup::ExecutableKind;

use crate::cli::duration::{parse_plain_decimal, split_suffix, NANOS_PER_SECOND};
use crate::cli::output::{fatal_with, warn_with, CliDiagnostic};
use crate::cli::{CaptureOptions, OutputFormat, StartupMethod};

/// Options for run command.
#[derive(Default)]
pub struct RunOptions {
    /// Shared capture options (mode, native, blocking, opcode capture, etc.).
    pub capture: CaptureOptions,
    /// Enable binary zstd compression for output files.
    pub binary_compression: bool,
    /// Skip idle threads in Gecko output.
    pub gecko_skip_idle: bool,
    /// Show full file paths instead of basenames in output.
    pub full_filenames: bool,
    /// Drop importlib bootstrap frames from collected stacks.
    pub hide_importlib: bool,
}

/// How a profiling run participates in the merged-subprocess bundle pipeline.
///
/// The variants encode the only valid combinations: a root run that owns the
/// bundle directory and will produce the final merged output, or a child
/// subprocess profiler that writes its spool into a parent's bundle directory.
/// "No bundle" is represented by the surrounding `Option`, not an extra variant
/// here, so a `BundleConfig` value always carries a real bundle directory.
pub enum BundleConfig {
    /// Root profiling run with `--merge`: assemble a final merged output by
    /// replaying every per-process spool inside `bundle_dir`.
    MergeRoot {
        bundle_dir: PathBuf,
        /// Keep every Nth logical sample per process during the final replay merge.
        downsample_stride: Option<NonZeroUsize>,
    },
    /// Child subprocess profiler writing its spool into a parent run's bundle.
    ChildSpool { bundle_dir: PathBuf },
}

impl BundleConfig {
    /// Build a merge-root bundle for the given final output path.
    #[must_use]
    pub fn merge_root(output: &str, downsample_stride: Option<NonZeroUsize>) -> Self {
        Self::MergeRoot {
            bundle_dir: crate::cli::merge_bundle::bundle_dir_for_output(output),
            downsample_stride,
        }
    }

    /// Build a child-spool bundle from an existing bundle directory.
    #[must_use]
    pub fn child_spool(bundle_dir: PathBuf) -> Self {
        Self::ChildSpool { bundle_dir }
    }

    /// The directory holding subprocess binary spools and the merge manifest.
    #[must_use]
    pub fn bundle_dir(&self) -> &Path {
        match self {
            Self::MergeRoot { bundle_dir, .. } | Self::ChildSpool { bundle_dir } => bundle_dir,
        }
    }

    /// Whether this run is the merge root (responsible for finalizing the merged output).
    #[must_use]
    pub fn is_merge_root(&self) -> bool {
        matches!(self, Self::MergeRoot { .. })
    }

    /// Whether this run is a child spool writing into a parent run's bundle directory
    /// rather than to the user-specified output path.
    #[must_use]
    pub fn is_child_spool(&self) -> bool {
        matches!(self, Self::ChildSpool { .. })
    }

    /// Per-process downsample stride applied during the final replay merge.
    #[must_use]
    pub fn merge_root_downsample(&self) -> Option<NonZeroUsize> {
        match self {
            Self::MergeRoot {
                downsample_stride, ..
            } => *downsample_stride,
            Self::ChildSpool { .. } => None,
        }
    }
}

/// Resolution of `--startup-method` and `--native-only` into the actual
/// spawn-startup behavior.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SpawnStartup {
    /// Wait via ptrace through exec, then attach a Python-aware unwinder.
    TraceExec,
    /// Wait via polling for Python readiness, then attach a Python-aware unwinder.
    Poll,
    /// Don't wait — attach a native-only unwinder by pid.
    Direct,
}

impl SpawnStartup {
    pub(super) fn from_config(config: &RunConfig) -> Self {
        if config.opts.capture.native_only {
            return Self::Direct;
        }
        match config.startup_method {
            StartupMethod::TraceExec => Self::TraceExec,
            StartupMethod::Poll => Self::Poll,
        }
    }
}

/// Full configuration for a profiling run, combining output settings with runtime options.
pub struct RunConfig {
    /// Output file path (e.g. `profile.json`).
    pub output: String,
    /// Output format (flamegraph, binary, gecko, speedscope, chrometrace, etc.).
    pub format: OutputFormat,
    /// Maximum profiling duration (zero means until exit or Ctrl-C).
    pub duration: Duration,
    /// Target sample rate per captured thread in Hz (0 = max speed).
    pub rate: u64,
    /// Control channel spec (e.g. "fifo:/tmp/chronon-ctl").
    pub control: Option<String>,
    /// Show unwinder and failed-sample statistics after profiling.
    pub show_stats: bool,
    /// Suppress progress/status output while keeping warnings/errors and summaries.
    pub quiet: bool,
    /// Track subprocesses recursively.
    pub subprocesses: bool,
    /// Subprocess discovery polling interval.
    pub poll_interval: Duration,
    /// Runtime profiling options (mode, native, blocking, etc.).
    pub opts: RunOptions,
    /// Maximum time for the startup attach/probe sequence.
    pub startup_timeout: Duration,
    /// Bundle participation: present for root `--merge` runs and child subprocess
    /// profilers, absent for plain runs.
    pub bundle: Option<BundleConfig>,
    /// User-selected startup-probe technique; resolved into [`SpawnStartup`].
    pub startup_method: StartupMethod,
}

/// Threshold above which we warn about overhead (100 kHz)
const HIGH_RATE_THRESHOLD: u64 = 100_000;

/// Get the profiling mode, using `ProfilingMode::All` for Gecko format to capture thread status.
pub(super) fn get_profiling_mode(
    format: &OutputFormat,
    opts: &RunOptions,
) -> chronon::ProfilingMode {
    opts.capture.profiling_mode_for_output(*format)
}

/// Create unwinder configuration with standard settings.
pub(super) fn create_unwinder_config(
    mode: chronon::ProfilingMode,
    opts: &RunOptions,
) -> chronon::UnwinderConfig {
    opts.capture.to_unwinder_config(mode)
}

/// Warn users about high overhead configurations
pub(super) fn warn_high_overhead_config(target_rate: u64, opts: &RunOptions) {
    let Some((flags, overhead_pct, safe_rate)) = high_overhead_warning(target_rate, opts) else {
        return;
    };

    warn_with(
        CliDiagnostic::warning(
            "This profiling configuration may cause substantial slowdown in the target process.",
        )
        .detail(format!(
            "{flags} at {} can impose roughly {overhead_pct}% overhead.",
            if target_rate == 0 {
                "maximum".to_string()
            } else {
                format_rate(target_rate)
            }
        ))
        .fix(format!(
            "Reduce the rate to `-r {safe_rate}` or lower if you need less disruption."
        )),
    );
}

fn high_overhead_warning(
    target_rate: u64,
    opts: &RunOptions,
) -> Option<(String, u32, &'static str)> {
    let is_high_rate = target_rate == 0 || target_rate > HIGH_RATE_THRESHOLD;

    if !is_high_rate {
        return None;
    }

    let native_flag = if opts.capture.native_only {
        "--native-only"
    } else {
        "--native"
    };
    let native_enabled = opts.capture.native_enabled();

    let (flags, overhead_pct, safe_rate) = if native_enabled && opts.capture.blocking {
        (format!("`{native_flag} --blocking`"), 75, "50k")
    } else if opts.capture.blocking {
        ("`--blocking`".to_string(), 90, "100k")
    } else if native_enabled {
        (format!("`{native_flag}`"), 75, "100k")
    } else {
        return None;
    };

    Some((flags, overhead_pct, safe_rate))
}

/// Resolve a command name to its full path using `$PATH`.
///
/// If the name already contains a path separator, it is returned as-is
/// (assuming it's an absolute or relative path). Otherwise, `$PATH` is
/// searched for a matching executable.
pub(super) fn resolve_executable(name: &str) -> Option<std::path::PathBuf> {
    let path = Path::new(name);
    if path.components().count() > 1 {
        return if path.exists() {
            Some(path.to_path_buf())
        } else {
            None
        };
    }

    let path_var = std::env::var_os("PATH")?;
    std::env::split_paths(&path_var)
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
}

/// Validate that `--native-only` is not combined with a Python-only profiling mode.
///
/// # Errors
///
/// Returns an error message if `--native-only` is used with a mode that
/// requires Python (e.g. GIL, exception).
fn validate_native_only_mode(opts: &RunOptions) -> Result<(), String> {
    opts.capture.validate_native_only()
}

/// Validate `--native-only` mode and abort with a diagnostic on conflict.
pub(super) fn ensure_native_only_mode_valid(opts: &RunOptions) {
    if let Err(err) = validate_native_only_mode(opts) {
        fatal_with(
            CliDiagnostic::error(
                "`--native-only` cannot be combined with the requested profiling mode.",
            )
            .cause(err)
            .fix("Use `--mode wall` or `--mode cpu` with `--native-only`, or point Chronon at a Python process."),
        );
    }
}

/// Classify the executable at `path` using platform-specific markers.
#[cfg(target_os = "linux")]
pub(super) fn classify_executable(path: &Path) -> ExecutableKind {
    chronon_process::startup::linux::classify_executable_path(path)
}

/// Classify the executable at `path` using platform-specific markers.
#[cfg(target_os = "macos")]
pub(super) fn classify_executable(path: &Path) -> ExecutableKind {
    chronon_process::startup::macos::classify_executable_path(path)
}

/// Sample rate parser for CLI input.
///
/// Accepted values:
/// - `0` or `max` for unthrottled sampling
/// - numeric Hz values like `1000`, `500hz`
/// - `k`/`khz` suffixes like `10k`, `10khz`, `12.3k`
/// - `m` suffix like `1m`, `1.5m`
///
/// Fractional values are allowed with any suffix and rounded down to the
/// nearest whole Hz.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SampleRate(u64);

impl SampleRate {
    #[inline]
    fn hz(self) -> u64 {
        self.0
    }
}

impl FromStr for SampleRate {
    type Err = String;

    fn from_str(rate_str: &str) -> Result<Self, Self::Err> {
        let trimmed = rate_str.trim();
        if trimmed.is_empty() || trimmed == "0" || trimmed.eq_ignore_ascii_case("max") {
            return Ok(Self(0));
        }

        // Longest suffix first — `khz` must beat `hz` and `k`.
        const SUFFIXES: &[(&[u8], u64)] = &[
            (b"khz", 1_000),
            (b"hz", 1),
            (b"k", 1_000),
            (b"m", 1_000_000),
        ];
        let invalid = || format!("Invalid sample rate: '{rate_str}'");
        let (num_part, multiplier) = split_suffix(trimmed, SUFFIXES).unwrap_or((trimmed, 1u64));

        let value = parse_plain_decimal(num_part).ok_or_else(invalid)?;
        let scaled = value * multiplier as f64;
        if scaled > u64::MAX as f64 {
            return Err(format!("Sample rate too large: '{rate_str}'"));
        }
        Ok(Self(scaled as u64))
    }
}

/// clap `value_parser`: parse a sample-rate string, appending a fix hint on
/// failure so users get the same guidance the old hand-written `CliDiagnostic`
/// provided.
pub(crate) fn parse_rate_arg(rate_str: &str) -> Result<u64, String> {
    SampleRate::from_str(rate_str)
        .map(SampleRate::hz)
        .map_err(|err| format!("{err} (try `100`, `1000`, `10k`, `12.3k`, `100khz`, or `max`)"))
}

/// Calculate the sample interval from the target per-thread rate.
///
/// One sampling pass captures every eligible thread, so this interval is not
/// divided by the live thread count. `--rate 100` means each captured thread is
/// sampled at 100 Hz when the profiler can keep up.
pub(super) fn calculate_sample_interval(target_per_thread_rate: u64) -> Option<Duration> {
    NANOS_PER_SECOND
        .checked_div(target_per_thread_rate)
        .map(|nanos| Duration::from_nanos(nanos.max(1)))
}

/// Format rate with appropriate unit (Hz, kHz, MHz)
pub(super) fn format_rate(rate: u64) -> String {
    if rate >= 1_000_000 {
        format!("{:.1}MHz", rate as f64 / 1_000_000.0)
    } else if rate >= 1000 {
        format!("{:.1}kHz", rate as f64 / 1000.0)
    } else {
        format!("{rate}Hz")
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{high_overhead_warning, parse_rate_arg, RunOptions};

    fn run_options() -> RunOptions {
        RunOptions::default()
    }

    #[test]
    fn parse_rate_khz_suffix_works() {
        assert_eq!(parse_rate_arg("10khz"), Ok(10_000));
        assert_eq!(parse_rate_arg("1kHz"), Ok(1_000));
    }

    #[test]
    fn parse_rate_hz_suffix_works() {
        assert_eq!(parse_rate_arg("100hz"), Ok(100));
    }

    #[test]
    fn parse_rate_invalid_input_errors() {
        assert!(parse_rate_arg("1O0").is_err());
        assert!(parse_rate_arg("khz").is_err());
        assert!(parse_rate_arg("inf").is_err());
        assert!(parse_rate_arg("nankhz").is_err());
        assert!(parse_rate_arg("-5").is_err());
        assert!(parse_rate_arg("1e3").is_err());
    }

    #[test]
    fn parse_rate_accepts_fractional_values() {
        assert_eq!(parse_rate_arg("12.3k"), Ok(12_300));
        assert_eq!(parse_rate_arg("12.3khz"), Ok(12_300));
        assert_eq!(parse_rate_arg("1.5m"), Ok(1_500_000));
        assert_eq!(parse_rate_arg("0.5khz"), Ok(500));
        assert_eq!(parse_rate_arg("100.0"), Ok(100));
        assert_eq!(parse_rate_arg("100.7hz"), Ok(100));
    }

    #[test]
    fn parse_rate_arg_error_includes_fix_hint() {
        let err = parse_rate_arg("bogus").unwrap_err();
        assert!(err.contains("Invalid sample rate"), "got: {err}");
        assert!(err.contains("100khz"), "got: {err}");
    }

    #[test]
    fn calculate_sample_interval_clamps_extreme_rates_to_one_nanosecond() {
        assert_eq!(
            super::calculate_sample_interval(1_000_000_001),
            Some(Duration::from_nanos(1))
        );
    }

    #[test]
    fn native_only_uses_native_overhead_warning_bucket() {
        let mut opts = run_options();
        opts.capture.native_only = true;

        let warning = high_overhead_warning(200_000, &opts).expect("expected warning");

        assert_eq!(warning.0, "`--native-only`");
        assert_eq!(warning.1, 75);
        assert_eq!(warning.2, "100k");
    }
}
