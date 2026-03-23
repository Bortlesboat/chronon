use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use colored::Colorize;

use crate::cli::{OutputFormat, ProfileMode};
use chronon::UnwinderConfig;

/// Options for run command.
pub struct RunOptions {
    /// Wall / CPU / GIL / exception profiling mode.
    pub mode: ProfileMode,
    /// Enable binary (gzip) compression for output files.
    pub binary_compression: bool,
    /// Fine-grained profiling feature flags (native, blocking, etc.).
    pub profiling: crate::cli::ProfilingFlags,
    /// Collect Python bytecode opcodes alongside stack frames.
    pub opcodes: bool,
    /// Skip idle threads in Gecko output.
    pub gecko_skip_idle: bool,
}

/// Full configuration for a profiling run, combining output settings with runtime options.
pub struct RunConfig {
    /// Output file path (e.g. `profile.json`).
    pub output: String,
    /// Output format (Gecko JSON, Speedscope, raw, etc.).
    pub format: OutputFormat,
    /// Maximum profiling duration in seconds (0 = unlimited).
    pub duration: u64,
    /// Sample rate as provided on the CLI (e.g. `"10k"`, `"1m"`, `"100"`).
    pub rate_str: String,
    /// Control channel spec (e.g. "fifo:/tmp/chronon-ctl").
    pub control: Option<String>,
    /// Show detailed error statistics after profiling.
    pub show_stats: bool,
    /// Track subprocesses recursively.
    pub subprocesses: bool,
    /// Subprocess discovery polling interval in milliseconds.
    pub poll_interval_ms: u64,
    /// Runtime profiling options (mode, native, blocking, etc.).
    pub opts: RunOptions,
    /// Maximum time (in milliseconds) for the startup attach/probe sequence.
    pub startup_timeout_ms: u64,
}

/// Nanoseconds per second for rate calculations.
const NANOS_PER_SECOND: u64 = 1_000_000_000;

/// Threshold above which we warn about overhead (100 kHz)
const HIGH_RATE_THRESHOLD: u64 = 100_000;

/// Get the profiling mode, using `ProfilingMode::All` for Gecko format to capture thread status.
pub(super) fn get_profiling_mode(
    format: &OutputFormat,
    opts: &RunOptions,
) -> chronon::ProfilingMode {
    match format {
        OutputFormat::Gecko => chronon::ProfilingMode::All,
        _ => opts.mode.to_profiling_mode(),
    }
}

/// Create unwinder configuration with standard settings.
pub(super) fn create_unwinder_config(
    mode: chronon::ProfilingMode,
    opts: &RunOptions,
) -> UnwinderConfig {
    use chronon::{DebugConfig, NativeUnwindConfig, ProfilingConfig, PythonUnwindConfig};

    UnwinderConfig {
        profiling: ProfilingConfig {
            mode,
            blocking: opts.profiling.blocking,
            skip_non_matching_threads: !matches!(mode, chronon::ProfilingMode::All),
            ..Default::default()
        },
        native: NativeUnwindConfig {
            enabled: opts.profiling.native,
            include_native_threads: opts.profiling.native_all_threads,
            ..Default::default()
        },
        python: PythonUnwindConfig {
            gc: !opts.profiling.no_gc,
            opcodes: opts.opcodes,
            cache_frames: true,
            ..Default::default()
        },
        debug: DebugConfig {
            collect_stats: true,
            ..Default::default()
        },
    }
}

/// Warn users about high overhead configurations
pub(super) fn warn_high_overhead_config(target_rate: u64, opts: &RunOptions) {
    let is_high_rate = target_rate == 0 || target_rate > HIGH_RATE_THRESHOLD;

    if !is_high_rate {
        return;
    }

    let rate_desc = if target_rate == 0 {
        "maximum".to_string()
    } else {
        format_rate(target_rate)
    };

    if opts.profiling.native && opts.profiling.blocking {
        eprintln!(
            "{} Using --native --blocking at {} sample rate may cause ~75% slowdown on target process.",
            "Warning:".yellow().bold(),
            rate_desc
        );
        eprintln!("         Consider using -r 50k or lower to reduce overhead.\n");
    } else if opts.profiling.blocking {
        eprintln!(
            "{} Using --blocking at {} sample rate may cause ~90% slowdown on target process.",
            "Warning:".yellow().bold(),
            rate_desc
        );
        eprintln!("         Consider using -r 100k or lower to reduce overhead.\n");
    } else if opts.profiling.native {
        eprintln!(
            "{} Using --native at {} sample rate may cause ~75% slowdown on target process.",
            "Warning:".yellow().bold(),
            rate_desc
        );
        eprintln!("         Consider using -r 100k or lower to reduce overhead.\n");
    }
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

/// Decide whether to use ptrace-based startup tracing for a spawned target.
///
/// Traced startup is used for every spawned run except `--native-only`, which
/// skips Python probing entirely.
pub(super) fn should_use_traced_spawn_startup(opts: &RunOptions) -> bool {
    !opts.profiling.native_only
}

/// Validate that `--native-only` is not combined with a Python-only profiling mode.
///
/// # Errors
///
/// Returns an error message if `--native-only` is used with a mode that
/// requires Python (e.g. GIL, exception).
pub(super) fn validate_native_only_mode(opts: &RunOptions) -> Result<(), String> {
    if opts.profiling.native_only && opts.mode.requires_python() {
        return Err(format!(
            "--native-only cannot be used with --mode {}. \
             GIL and exception modes require a Python process.",
            opts.mode.name()
        ));
    }

    Ok(())
}

/// Check whether the executable at `path` looks like a Python binary by
/// inspecting platform-specific markers (ELF symbols on Linux, Mach-O on macOS).
#[cfg(target_os = "linux")]
pub(super) fn binary_has_python_marker(path: &Path) -> bool {
    chronon_process::startup::linux::file_is_python_binary(path)
}

/// Check whether the executable at `path` looks like a Python binary by
/// inspecting platform-specific markers (ELF symbols on Linux, Mach-O on macOS).
#[cfg(target_os = "macos")]
pub(super) fn binary_has_python_marker(path: &Path) -> bool {
    chronon_process::startup::macos::file_is_python_binary(path)
}

/// Sample rate parser for CLI input.
///
/// Accepted values:
/// - `0` or `max` for unthrottled sampling
/// - numeric Hz values like `1000`, `500hz`
/// - `k`/`khz` suffixes like `10k`, `10khz`
/// - `m` suffix like `1m`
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
        let rate_str = rate_str.trim().to_lowercase();
        if rate_str == "0" || rate_str == "max" || rate_str.is_empty() {
            return Ok(Self(0));
        }

        let (num_part, multiplier) = if rate_str.ends_with("khz") {
            (&rate_str[..rate_str.len() - 3], 1000u64)
        } else if rate_str.ends_with("hz") {
            (&rate_str[..rate_str.len() - 2], 1u64)
        } else if rate_str.ends_with('k') {
            (&rate_str[..rate_str.len() - 1], 1000u64)
        } else if rate_str.ends_with('m') {
            (&rate_str[..rate_str.len() - 1], 1_000_000u64)
        } else {
            (rate_str.as_str(), 1u64)
        };

        if num_part.is_empty() {
            return Err(format!("Invalid sample rate: '{rate_str}'"));
        }

        let value = num_part
            .parse::<u64>()
            .map_err(|_| format!("Invalid sample rate: '{rate_str}'"))?;
        value
            .checked_mul(multiplier)
            .map(Self)
            .ok_or_else(|| format!("Sample rate too large: '{rate_str}'"))
    }
}

/// Parse rate string like "100", "1k", "10k", "100k", "1m"
pub(super) fn parse_rate(rate_str: &str) -> Result<u64, String> {
    SampleRate::from_str(rate_str).map(SampleRate::hz)
}

/// Calculate the sample interval from the target rate.
pub(super) fn calculate_sample_interval(target_rate: u64) -> Option<Duration> {
    if target_rate > 0 {
        Some(Duration::from_nanos(NANOS_PER_SECOND / target_rate))
    } else {
        None
    }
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
    use super::{parse_rate, should_use_traced_spawn_startup, RunOptions};
    use crate::cli::{ProfileMode, ProfilingFlags};

    fn run_options() -> RunOptions {
        RunOptions {
            mode: ProfileMode::Wall,
            binary_compression: false,
            profiling: ProfilingFlags::default(),
            opcodes: false,
            gecko_skip_idle: false,
        }
    }

    #[test]
    fn parse_rate_khz_suffix_works() {
        assert_eq!(parse_rate("10khz"), Ok(10_000));
        assert_eq!(parse_rate("1kHz"), Ok(1_000));
    }

    #[test]
    fn parse_rate_hz_suffix_works() {
        assert_eq!(parse_rate("100hz"), Ok(100));
    }

    #[test]
    fn parse_rate_invalid_input_errors() {
        assert!(parse_rate("1O0").is_err());
        assert!(parse_rate("khz").is_err());
    }

    #[test]
    fn traced_spawn_startup_is_enabled_by_default() {
        let opts = run_options();
        assert!(should_use_traced_spawn_startup(&opts));
    }

    #[test]
    fn traced_spawn_startup_remains_enabled_for_native_mode() {
        let mut opts = run_options();
        opts.profiling.native = true;
        assert!(should_use_traced_spawn_startup(&opts));
    }

    #[test]
    fn traced_spawn_startup_is_disabled_for_native_only() {
        let mut opts = run_options();
        opts.profiling.native_only = true;
        assert!(!should_use_traced_spawn_startup(&opts));
    }
}
