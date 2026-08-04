//! Shared configuration helpers for `chronon run`.

use std::fmt;
use std::num::{NonZeroU64, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use crate::cli::duration::{
    parse_scaled_decimal, split_suffix, ScaledDecimalError, NANOS_PER_SECOND,
};
use crate::cli::output::{fatal_with, warn_with, CliDiagnostic};
use crate::cli::{
    CaptureOptions, LabelFromEnv, OutputFormat, ProfileLabel, StartupMethod, StatsFormat,
};
use crate::pyroscope::PyroscopeOptions;

/// Options for run command.
pub(in crate::cli) struct RunOptions {
    /// Shared capture options (mode, native, blocking, opcode capture, etc.).
    pub(in crate::cli) capture: CaptureOptions,
    /// Explicit binary compression selection, or `None` for the default.
    pub(in crate::cli) binary_compression: Option<bool>,
    /// Skip idle threads in Gecko output.
    pub(in crate::cli) gecko_skip_idle: bool,
    /// Show full file paths instead of basenames in output.
    pub(in crate::cli) full_filenames: bool,
    /// Invocation-level `KEY=VALUE` labels to stash in the profile.
    pub(in crate::cli) labels: Vec<ProfileLabel>,
    /// `(label name, target env var)` pairs resolved from the target's
    /// environment at capture time and added as labels.
    pub(in crate::cli) labels_from_env: Vec<LabelFromEnv>,
    pub(in crate::cli) pyroscope: PyroscopeOptions,
}

impl RunOptions {
    #[must_use]
    pub(in crate::cli) fn binary_compression_enabled(&self) -> bool {
        self.binary_compression.unwrap_or(true)
    }

    #[cfg(test)]
    fn for_test() -> Self {
        Self {
            capture: CaptureOptions::default(),
            binary_compression: None,
            gecko_skip_idle: false,
            full_filenames: false,
            labels: Vec::new(),
            labels_from_env: Vec::new(),
            pyroscope: PyroscopeOptions::default(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(in crate::cli) enum RunFormatOptionError {
    #[error("`--binary-compression` requires `--format binary`, not `--format {format}`")]
    BinaryCompression { format: &'static str },
    #[error("`--gecko-skip-idle` requires `--format gecko`, not `--format {format}`")]
    GeckoSkipIdle { format: &'static str },
}

/// How a profiling run participates in the merged-subprocess bundle pipeline.
///
/// The variants encode the only valid combinations: a root run that owns the
/// bundle directory and will produce the final merged output, or a child
/// subprocess profiler that writes its spool into a parent's bundle directory.
/// "No bundle" is represented by the surrounding `Option`, not an extra variant
/// here, so a `BundleConfig` value always carries a real bundle directory.
pub(in crate::cli) enum BundleConfig {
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
    pub(in crate::cli) fn merge_root(
        output: &str,
        downsample_stride: Option<NonZeroUsize>,
    ) -> Self {
        Self::MergeRoot {
            bundle_dir: crate::cli::merge_bundle::bundle_dir_for_output(output),
            downsample_stride,
        }
    }

    /// Build a child-spool bundle from an existing bundle directory.
    #[must_use]
    pub(in crate::cli) fn child_spool(bundle_dir: PathBuf) -> Self {
        Self::ChildSpool { bundle_dir }
    }

    /// The directory holding subprocess binary spools and the merge manifest.
    #[must_use]
    pub(super) fn bundle_dir(&self) -> &Path {
        match self {
            Self::MergeRoot { bundle_dir, .. } | Self::ChildSpool { bundle_dir } => bundle_dir,
        }
    }

    /// Whether this run is the merge root (responsible for finalizing the merged output).
    #[must_use]
    pub(super) fn is_merge_root(&self) -> bool {
        matches!(self, Self::MergeRoot { .. })
    }

    /// Whether this run is a child spool writing into a parent run's bundle directory
    /// rather than to the user-specified output path.
    #[must_use]
    pub(super) fn is_child_spool(&self) -> bool {
        matches!(self, Self::ChildSpool { .. })
    }

    /// Per-process downsample stride applied during the final replay merge.
    #[must_use]
    pub(super) fn merge_root_downsample(&self) -> Option<NonZeroUsize> {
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
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum SpawnStartup {
    /// Observe exec transitions, then attach a Python-aware unwinder.
    TraceExec,
    /// Wait via polling for Python readiness, then attach a Python-aware unwinder.
    Poll,
    /// Don't wait — attach a native-only unwinder by pid.
    Direct,
}

impl SpawnStartup {
    pub(super) fn from_config(config: &RunConfig) -> Self {
        if config.opts.capture.native_only() {
            return Self::Direct;
        }
        match config.startup_method {
            StartupMethod::TraceExec => Self::TraceExec,
            StartupMethod::Poll => Self::Poll,
        }
    }
}

/// Full configuration for a profiling run, combining output settings with runtime options.
pub(crate) struct RunConfig {
    /// Output file path (e.g. `profile.json`).
    pub(in crate::cli) output: String,
    /// Requested output formats. Multiple formats use a multiplex collector.
    pub(in crate::cli) formats: Vec<OutputFormat>,
    /// Maximum profiling duration, or `None` to run until exit or Ctrl-C.
    pub(in crate::cli) duration: Option<Duration>,
    /// Target sample rate per captured thread.
    pub(in crate::cli) rate: SampleRate,
    /// Control channel spec (e.g. "fifo:/tmp/chronon-ctl").
    pub(in crate::cli) control: Option<String>,
    /// Show unwinder and failed-sample statistics after profiling, in the
    /// selected format.
    pub(in crate::cli) stats_format: Option<StatsFormat>,
    /// Suppress progress/status output while keeping warnings/errors and summaries.
    pub(in crate::cli) quiet: bool,
    /// Track subprocesses recursively.
    pub(in crate::cli) subprocesses: bool,
    /// Subprocess discovery polling interval.
    pub(in crate::cli) poll_interval: Duration,
    /// Runtime profiling options (mode, native, blocking, etc.).
    pub(in crate::cli) opts: RunOptions,
    /// Maximum time for the startup attach/probe sequence.
    pub(in crate::cli) startup_timeout: Duration,
    /// Bundle participation: present for root `--merge` runs and child subprocess
    /// profilers, absent for plain runs.
    pub(in crate::cli) bundle: Option<BundleConfig>,
    /// User-selected startup-probe technique; resolved into [`SpawnStartup`].
    pub(in crate::cli) startup_method: StartupMethod,
}

impl RunConfig {
    /// The local format, or Pyroscope when no local output was requested.
    #[must_use]
    pub(super) fn primary_format(&self) -> OutputFormat {
        OutputFormat::primary(&self.formats)
    }

    #[must_use]
    pub(in crate::cli) fn has_format(&self, format: OutputFormat) -> bool {
        self.formats.contains(&format)
    }

    #[must_use]
    pub(in crate::cli) fn unwinder_config(
        &self,
        mode: chronon::ProfilingMode,
    ) -> chronon::UnwinderConfig {
        let mut config = self.opts.capture.to_unwinder_config(mode);
        config.collect_stats = self.stats_format.is_some();
        config
    }

    pub(in crate::cli) fn validate_format_options(&self) -> Result<(), RunFormatOptionError> {
        if self.opts.binary_compression.is_some() && !self.has_format(OutputFormat::Binary) {
            return Err(RunFormatOptionError::BinaryCompression {
                format: self.primary_format().cli_name(),
            });
        }
        if self.opts.gecko_skip_idle && !self.has_format(OutputFormat::Gecko) {
            return Err(RunFormatOptionError::GeckoSkipIdle {
                format: self.primary_format().cli_name(),
            });
        }
        Ok(())
    }
}

/// Threshold above which we warn about overhead (100 kHz)
const HIGH_RATE_THRESHOLD: u64 = 100_000;

/// Warn users about high overhead configurations
pub(super) fn warn_high_overhead_config(target_rate: SampleRate, opts: &RunOptions) {
    let Some((flags, overhead_pct, safe_rate)) = high_overhead_warning(target_rate, opts) else {
        return;
    };

    warn_with(
        CliDiagnostic::warning(
            "This profiling configuration may cause substantial slowdown in the target process.",
        )
        .detail(format!(
            "{flags} at {target_rate} can impose roughly {overhead_pct}% overhead."
        ))
        .fix(format!(
            "Reduce the rate to `-r {safe_rate}` or lower if you need less disruption."
        )),
    );
}

fn high_overhead_warning(
    target_rate: SampleRate,
    opts: &RunOptions,
) -> Option<(String, u32, &'static str)> {
    let is_high_rate = match target_rate {
        SampleRate::Unlimited => true,
        SampleRate::PerSecond(rate) => rate.get() > HIGH_RATE_THRESHOLD,
    };

    if !is_high_rate {
        return None;
    }

    let native_flag = if opts.capture.native_only() {
        "--native-only"
    } else {
        "--native"
    };
    let native_enabled = opts.capture.native_enabled();

    let (flags, overhead_pct, safe_rate) = if native_enabled && opts.capture.blocking() {
        (format!("`{native_flag} --blocking`"), 75, "50k")
    } else if opts.capture.blocking() {
        ("`--blocking`".to_string(), 90, "100k")
    } else if native_enabled {
        (format!("`{native_flag}`"), 75, "100k")
    } else {
        return None;
    };

    Some((flags, overhead_pct, safe_rate))
}

/// Validate that `--native-only` is not combined with a Python-only profiling mode.
///
/// # Errors
///
/// Returns an error message if `--native-only` is used with a mode that
/// requires Python (e.g. GIL, exception).
pub(super) fn ensure_native_only_mode_valid(opts: &RunOptions) {
    if let Err(err) = opts.capture.validate_native_only() {
        fatal_with(
            CliDiagnostic::error(
                "`--native-only` cannot be combined with the requested profiling mode.",
            )
            .cause(err.to_string())
            .fix("Use `--mode wall` or `--mode cpu` with `--native-only`, or point Chronon at a Python process."),
        );
    }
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
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum SampleRate {
    Unlimited,
    PerSecond(NonZeroU64),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum SampleRateParseError {
    #[error("invalid sample rate: '{input}'")]
    Invalid { input: String },
    #[error("sample rate too large: '{input}'")]
    TooLarge { input: String },
    #[error("sample rate must be at least 1 Hz or `max`")]
    BelowMinimum,
}

impl SampleRate {
    #[inline]
    pub(crate) fn per_second(self) -> Option<NonZeroU64> {
        match self {
            Self::Unlimited => None,
            Self::PerSecond(rate) => Some(rate),
        }
    }

    #[inline]
    pub(crate) fn cli_value(self) -> String {
        self.per_second()
            .map_or_else(|| "max".to_string(), |rate| rate.to_string())
    }
}

impl fmt::Display for SampleRate {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unlimited => formatter.write_str("maximum"),
            Self::PerSecond(rate) => formatter.write_str(&format_rate(rate.get())),
        }
    }
}

impl FromStr for SampleRate {
    type Err = SampleRateParseError;

    fn from_str(rate_str: &str) -> Result<Self, Self::Err> {
        let trimmed = rate_str.trim();
        if trimmed.is_empty() || trimmed == "0" || trimmed.eq_ignore_ascii_case("max") {
            return Ok(Self::Unlimited);
        }

        // Longest suffix first — `khz` must beat `hz` and `k`.
        const SUFFIXES: &[(&[u8], u64)] = &[
            (b"khz", 1_000),
            (b"hz", 1),
            (b"k", 1_000),
            (b"m", 1_000_000),
        ];
        let invalid = || SampleRateParseError::Invalid {
            input: rate_str.to_string(),
        };
        let (num_part, multiplier) = split_suffix(trimmed, SUFFIXES).unwrap_or((trimmed, 1u64));

        let scaled = parse_scaled_decimal(num_part, multiplier).map_err(|error| match error {
            ScaledDecimalError::Invalid => invalid(),
            ScaledDecimalError::Overflow => SampleRateParseError::TooLarge {
                input: rate_str.to_string(),
            },
        })?;
        NonZeroU64::new(scaled)
            .map(Self::PerSecond)
            .ok_or(SampleRateParseError::BelowMinimum)
    }
}

/// clap `value_parser` for sample-rate strings.
pub(crate) fn parse_rate_arg(rate_str: &str) -> Result<SampleRate, SampleRateParseError> {
    SampleRate::from_str(rate_str)
}

/// Calculate the sample interval from the target per-thread rate.
///
/// One sampling pass captures every eligible thread, so this interval is not
/// divided by the live thread count. `--rate 100` means each captured thread is
/// sampled at 100 Hz when the profiler can keep up.
pub(super) fn calculate_sample_interval(target_per_thread_rate: SampleRate) -> Option<Duration> {
    target_per_thread_rate
        .per_second()
        .map(|rate| Duration::from_nanos((NANOS_PER_SECOND / rate.get()).max(1)))
}

/// Format rate with appropriate unit (Hz, kHz, MHz)
fn format_rate(rate: u64) -> String {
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

    use clap::Parser;

    use super::{
        high_overhead_warning, parse_rate_arg, RunOptions, SampleRate, SampleRateParseError,
        SpawnStartup,
    };
    use crate::cli::{Cli, Commands};

    fn parsed_hz(value: &str) -> Option<u64> {
        parse_rate_arg(value)
            .ok()
            .and_then(SampleRate::per_second)
            .map(std::num::NonZeroU64::get)
    }

    fn run_options() -> RunOptions {
        RunOptions::for_test()
    }

    fn resolved_spawn_startup(run_args: &[&str]) -> SpawnStartup {
        let argv = std::iter::once("chronon")
            .chain(std::iter::once("run"))
            .chain(run_args.iter().copied())
            .chain(["--", "python"]);
        let cli = Cli::try_parse_from(argv).expect("run arguments should parse");
        let Commands::Run(args) = cli.command else {
            panic!("expected run command");
        };
        SpawnStartup::from_config(&args.resolve().config)
    }

    #[test]
    fn spawn_startup_resolution_honors_method_and_native_only_precedence() {
        assert_eq!(resolved_spawn_startup(&[]), SpawnStartup::TraceExec);
        assert_eq!(
            resolved_spawn_startup(&["--native"]),
            SpawnStartup::TraceExec
        );
        assert_eq!(
            resolved_spawn_startup(&["--startup-method", "poll"]),
            SpawnStartup::Poll
        );
        assert_eq!(
            resolved_spawn_startup(&["--native", "--startup-method", "poll"]),
            SpawnStartup::Poll
        );
        assert_eq!(
            resolved_spawn_startup(&["--native-only"]),
            SpawnStartup::Direct
        );
        assert_eq!(
            resolved_spawn_startup(&["--native-only", "--startup-method", "poll"]),
            SpawnStartup::Direct
        );
    }

    #[test]
    fn run_options_enable_binary_compression_by_default() {
        assert!(RunOptions::for_test().binary_compression_enabled());
    }

    #[test]
    fn parse_rate_khz_suffix_works() {
        assert_eq!(parsed_hz("10khz"), Some(10_000));
        assert_eq!(parsed_hz("1kHz"), Some(1_000));
    }

    #[test]
    fn parse_rate_hz_suffix_works() {
        assert_eq!(parsed_hz("100hz"), Some(100));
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
        assert_eq!(parsed_hz("12.3k"), Some(12_300));
        assert_eq!(parsed_hz("12.3khz"), Some(12_300));
        assert_eq!(parsed_hz("1.5m"), Some(1_500_000));
        assert_eq!(parsed_hz("0.5khz"), Some(500));
        assert_eq!(parsed_hz("100.0"), Some(100));
        assert_eq!(parsed_hz("100.7hz"), Some(100));
    }

    #[test]
    fn parse_rate_preserves_u64_boundary() {
        assert_eq!(parsed_hz("18446744073709551615"), Some(u64::MAX));
        assert!(parse_rate_arg("18446744073709551616").is_err());
    }

    #[test]
    fn parse_rate_arg_returns_typed_error() {
        let Err(err) = parse_rate_arg("bogus") else {
            panic!("invalid rate was accepted");
        };
        assert!(matches!(err, SampleRateParseError::Invalid { .. }));
    }

    #[test]
    fn calculate_sample_interval_clamps_extreme_rates_to_one_nanosecond() {
        let Ok(rate) = parse_rate_arg("1000000001") else {
            panic!("valid rate was rejected");
        };
        assert_eq!(
            super::calculate_sample_interval(rate),
            Some(Duration::from_nanos(1))
        );
    }

    #[test]
    fn native_only_uses_native_overhead_warning_bucket() {
        let mut opts = run_options();
        opts.capture.enable_native_only();

        let Ok(rate) = parse_rate_arg("200000") else {
            panic!("valid rate was rejected");
        };
        let Some(warning) = high_overhead_warning(rate, &opts) else {
            panic!("expected warning");
        };

        assert_eq!(warning.0, "`--native-only`");
        assert_eq!(warning.1, 75);
        assert_eq!(warning.2, "100k");
    }
}
