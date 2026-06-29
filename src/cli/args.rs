//! Clap argument structs for each subcommand and the shared `*Args` flatten
//! groups they reuse.

use std::num::NonZeroUsize;
use std::time::Duration;

use clap::{ArgGroup, Args, ValueHint};

use super::commands;
use super::config::CaptureOptions;
use super::duration::{parse_millis_default, parse_positive_millis_default, parse_seconds_default};
use super::enums::{
    CoreLibMethod, LocalsDisplayMode, OutputFormat, ProfileMode, ReplayOutputFormat, StartupMethod,
    StatsFormat, ThreadMode,
};
use super::{
    parse_dump_source_context, parse_nonzero_usize, parse_positive_usize, parse_stack_size,
    DEFAULT_BINARY_COMPRESSION, DEFAULT_DUMP_SOURCE_CONTEXT,
};

#[derive(Args, Clone, Copy, Debug, Default)]
pub(crate) struct BaseProfileArgs {
    /// Enable native stack unwinding (hybrid Python + C stacks)
    #[arg(long, group = "native_mode", help_heading = "Stack Unwinding")]
    pub native: bool,

    /// Suspend target during sampling (more accurate, higher overhead)
    #[arg(long, help_heading = "Stack Unwinding")]
    pub blocking: bool,
}

#[derive(Args, Clone, Copy, Debug, Default)]
pub(crate) struct PythonAwareArgs {
    /// Profile as native-only (skip Python detection entirely)
    #[arg(
        long,
        conflicts_with = "native",
        group = "native_mode",
        help_heading = "Stack Unwinding"
    )]
    pub native_only: bool,

    /// Show Python runtime frames (libpython internals) in native mode
    #[arg(long, help_heading = "Stack Unwinding")]
    pub show_python_runtime: bool,

    /// Exclude GC frames from output
    #[arg(long, help_heading = "Stack Unwinding")]
    pub no_gc: bool,

    /// Disable the Python frame cache
    #[arg(long, help_heading = "Stack Unwinding")]
    pub no_cache: bool,

    /// Show raw importlib bootstrap frames (off by default).
    ///
    /// By default Chronon collapses each importlib region into a single
    /// `<import foo.bar>` synthetic frame naming the module being
    /// loaded, so flamegraphs show which import is responsible for each
    /// region of startup time. Pass this flag to see the raw
    /// `_find_and_load_unlocked` / `_gcd_import` /
    /// `_call_with_frames_removed` tower instead — useful for debugging
    /// the import machinery itself.
    #[arg(long, help_heading = "Stack Unwinding")]
    pub show_importlib: bool,
}

#[derive(Args, Clone, Copy, Debug, Default)]
pub(crate) struct NativeTuningArgs {
    /// Maximum native stack capture size in bytes (requires --native or --native-only)
    #[arg(
        long,
        requires = "native_mode",
        value_name = "BYTES",
        value_parser = parse_stack_size,
        help_heading = "Stack Unwinding"
    )]
    pub native_stack_size: Option<usize>,

    /// Maximum number of native frames to unwind before truncating (requires --native or --native-only)
    #[arg(
        long,
        requires = "native_mode",
        value_name = "FRAMES",
        value_parser = parse_positive_usize,
        help_heading = "Stack Unwinding"
    )]
    pub native_max_frames: Option<usize>,
}

#[derive(Args, Clone, Copy, Debug, Default)]
pub(crate) struct RunCaptureArgs {
    #[command(flatten)]
    pub base: BaseProfileArgs,

    #[command(flatten)]
    pub python: PythonAwareArgs,

    #[command(flatten)]
    pub tuning: NativeTuningArgs,

    /// Sample all OS threads, not just Python ones (requires --native)
    #[arg(long, requires = "native", help_heading = "Stack Unwinding")]
    pub native_all_threads: bool,

    /// Insert synthetic per-frame opcode frames into the collected stack output
    #[arg(long, help_heading = "Stack Unwinding")]
    pub opcodes: bool,
}

#[derive(Args)]
pub(crate) struct RunArgs {
    /// PID of running process to attach to
    #[arg(short = 'p', long)]
    pub(crate) pid: Option<i32>,

    /// Command to run (any executable, passed through as-is).
    ///
    /// Use `--` to separate Chronon flags from the target's flags, e.g.
    /// `chronon run --native -- python -c "..."`. Without `--`, any token
    /// starting with `-` is parsed as a Chronon flag and unknown flags are
    /// rejected instead of being silently treated as the command.
    #[arg(
        trailing_var_arg = true,
        value_hint = ValueHint::CommandWithArguments
    )]
    pub(crate) command: Vec<String>,

    /// Output file path [default: profile.<ext>]
    #[arg(short = 'o', long, help_heading = "Output", value_hint = ValueHint::FilePath)]
    output: Option<String>,

    /// Output format
    #[arg(short = 'f', long, value_enum, default_value_t = OutputFormat::Flamegraph, help_heading = "Output")]
    pub(crate) format: OutputFormat,

    /// Compress binary output with zstd (--format binary only)
    #[arg(
        long,
        default_value_t = DEFAULT_BINARY_COMPRESSION,
        action = clap::ArgAction::Set,
        help_heading = "Output",
        value_name = "BOOL"
    )]
    binary_compression: bool,

    /// Profiling duration (e.g. `30`, `30s`, `1.5m`, `250ms`). 0 = until exit or Ctrl-C
    #[arg(
        short = 'd',
        long,
        default_value = "0",
        value_parser = parse_seconds_default,
        help_heading = "Sampling",
        value_name = "DURATION"
    )]
    pub(crate) duration: Duration,

    /// Target sample rate per captured thread in Hz (e.g. `100`, `10k`, `12.3k`, `100khz`). 0 or `max` = max speed
    #[arg(
        short = 'r',
        long,
        default_value = "100",
        value_parser = commands::run::parse_rate_arg,
        help_heading = "Sampling",
        value_name = "RATE"
    )]
    pub(crate) rate: u64,

    /// Profiling mode
    #[arg(long, value_enum, default_value_t = ProfileMode::Wall, help_heading = "Sampling")]
    pub(crate) mode: ProfileMode,

    #[command(flatten)]
    pub(crate) capture: RunCaptureArgs,

    /// Skip idle threads in Gecko output
    #[arg(long, help_heading = "Advanced")]
    gecko_skip_idle: bool,

    /// Show full file paths instead of basenames in output
    #[arg(long, help_heading = "Output")]
    full_filenames: bool,

    /// Control channel for runtime commands (enable/disable/snapshot/stop).
    ///
    /// Accepts a path or transport spec:
    ///   --control fifo:/tmp/chronon-ctl   (named pipe, default transport)
    ///   --control unix:/tmp/chronon.sock   (Unix domain socket, request/response)
    ///   --control /tmp/chronon-ctl         (defaults to fifo)
    ///
    /// FIFO send:  echo snapshot > /tmp/chronon-ctl
    /// Unix send:  printf 'snapshot\n' | socat - UNIX-CONNECT:/tmp/chronon.sock
    /// Unix reply: ok snapshot /path/to/profile.001.svg
    #[arg(long, help_heading = "Advanced", value_name = "SPEC")]
    control: Option<String>,

    /// Print unwinder and failed-sample statistics after profiling
    #[arg(long, help_heading = "Advanced")]
    show_stats: bool,

    /// Format for `--show-stats` output
    #[arg(
        long,
        value_enum,
        default_value_t = StatsFormat::Text,
        help_heading = "Advanced",
        value_name = "FORMAT"
    )]
    stats_format: StatsFormat,

    /// Suppress progress and status output; keep warnings/errors and the final summary
    #[arg(short = 'q', long, help_heading = "Advanced")]
    quiet: bool,

    /// Track subprocesses recursively (one output per child).
    ///
    /// By default only Python children are tracked; combine with
    /// --native-only to track all subprocesses.
    #[arg(long, help_heading = "Advanced")]
    pub(crate) subprocesses: bool,

    /// Merge subprocess profiles into one final output.
    #[arg(long, requires = "subprocesses", help_heading = "Advanced")]
    merge: bool,

    /// Keep every Nth logical sample per process during merged replay.
    #[arg(
        long,
        requires = "merge",
        value_name = "N",
        value_parser = parse_nonzero_usize,
        help_heading = "Advanced"
    )]
    merge_downsample: Option<NonZeroUsize>,

    /// Subprocess discovery polling interval (e.g. `500ms`, `1s`, `100`)
    #[arg(
        long,
        default_value = "500ms",
        value_parser = parse_millis_default,
        help_heading = "Advanced",
        value_name = "DURATION"
    )]
    poll_interval: Duration,

    /// Startup probe timeout (e.g. `500ms`, `2s`, `500`)
    #[arg(
        long,
        default_value = "500ms",
        value_parser = parse_positive_millis_default,
        help_heading = "Advanced",
        value_name = "DURATION"
    )]
    startup_timeout: Duration,

    /// How to wait for the spawned target to become ready for profiling
    #[arg(long, value_enum, default_value_t = StartupMethod::TraceExec, help_heading = "Advanced", value_name = "METHOD")]
    startup_method: StartupMethod,
}

#[derive(Args)]
// A dump target can be given as `--pid`, a bare positional PID, or `--core`.
// The `target` group lets `--subprocesses` (requires = "target") accept either
// PID form, and keeps the positional from being combined with `--pid`/`--core`.
#[command(group = ArgGroup::new("target").args(["pid", "pid_positional", "core"]))]
pub(crate) struct DumpArgs {
    /// Process ID to dump (mutually exclusive with --core)
    #[arg(short = 'p', long, conflicts_with = "core")]
    pub(crate) pid: Option<i32>,

    /// Process ID to dump, given positionally (e.g. `chronon dump 1234`).
    ///
    /// Equivalent to `--pid`; provided so a bare PID can be passed without a
    /// flag. The `target` group makes it mutually exclusive with `--pid` and
    /// `--core`.
    #[arg(value_name = "PID")]
    pub(crate) pid_positional: Option<i32>,

    /// Core file to analyze (mutually exclusive with --pid)
    #[arg(short = 'c', long, conflicts_with = "pid", value_hint = ValueHint::FilePath)]
    pub(crate) core: Option<std::path::PathBuf>,

    /// Method for discovering shared libraries in core files
    #[arg(long, value_enum, default_value_t = CoreLibMethod::Auto)]
    lib_method: CoreLibMethod,

    /// Hide source code lines
    #[arg(long, help_heading = "Display")]
    pub(crate) no_source: bool,

    /// Source lines to show before and after the active line
    #[arg(
        long,
        default_value_t = DEFAULT_DUMP_SOURCE_CONTEXT,
        value_parser = parse_dump_source_context,
        help_heading = "Display",
        value_name = "LINES"
    )]
    pub(crate) source_context: usize,

    /// Show function locals/arguments and top-level module globals
    #[arg(
        long,
        value_enum,
        num_args = 0..=1,
        require_equals = true,
        // Clap requires a literal for the default missing value.
        default_missing_value = "normal",
        help_heading = "Display",
        value_name = "MODE"
    )]
    pub(crate) locals: Option<LocalsDisplayMode>,

    /// Show bytecode opcodes for Python frames
    #[arg(long, help_heading = "Display")]
    pub(crate) opcodes: bool,

    #[command(flatten)]
    pub(crate) base: BaseProfileArgs,

    #[command(flatten)]
    pub(crate) python: PythonAwareArgs,

    #[command(flatten)]
    tuning: NativeTuningArgs,

    /// Sample all OS threads, not just Python ones (requires --native or --native-only)
    #[arg(long, requires = "native_mode", help_heading = "Stack Unwinding")]
    native_all_threads: bool,

    /// Also dump every descendant process (one stack dump per process).
    ///
    /// By default only Python descendants are dumped; combine with
    /// --native or --native-only to include non-Python processes. In the
    /// default mode the --pid target may itself be non-Python: it is
    /// treated as the tree root, warned about, and skipped while its
    /// descendants are swept. With --native or --native-only the root
    /// is dumped natively like any other non-Python process.
    #[arg(
        long,
        requires = "target",
        conflicts_with = "core",
        help_heading = "Advanced"
    )]
    pub(crate) subprocesses: bool,
}

#[derive(Args)]
pub(crate) struct ReplayArgs {
    /// Path(s) to binary profile files or directories to search
    #[arg(required = true, value_hint = ValueHint::AnyPath)]
    pub(crate) inputs: Vec<String>,

    /// Output format (default: flamegraph)
    #[arg(short = 'f', long, value_enum)]
    pub(crate) format: Option<ReplayOutputFormat>,

    /// Output file path (default depends on format)
    #[arg(short = 'o', long)]
    pub(crate) output: Option<String>,

    /// Insert synthetic per-frame opcode frames into the replayed output
    #[arg(long)]
    pub(crate) opcodes: bool,

    /// Merge multiple binary spools into one replayed output.
    #[arg(long, requires = "format")]
    pub(crate) merge: bool,

    /// Keep every Nth logical sample per process during merged replay.
    #[arg(long, requires = "merge", value_name = "N", value_parser = parse_nonzero_usize)]
    pub(crate) merge_downsample: Option<NonZeroUsize>,

    /// Show full file paths instead of basenames in output
    #[arg(long)]
    pub(crate) full_filenames: bool,

    /// Drop importlib bootstrap frames from the replayed output.
    ///
    /// Useful when the binary was captured with `--show-importlib` and
    /// you want the bootstrap noise stripped at replay time. Under the
    /// default capture, the bootstrap frames are already gone and this
    /// flag is a no-op.
    #[arg(long)]
    pub(crate) hide_importlib: bool,
}

#[derive(Args)]
pub(crate) struct BenchmarkArgs {
    /// Process ID to benchmark
    pid: i32,

    /// Benchmark duration (e.g. `10`, `10s`, `1.5m`, `500ms`)
    #[arg(
        short,
        long,
        default_value = "10s",
        value_parser = parse_seconds_default,
        value_name = "DURATION"
    )]
    duration: Duration,

    /// Thread selection mode
    #[arg(long, value_enum, default_value_t = ThreadMode::All)]
    threads: ThreadMode,

    /// Disable frame caching
    #[arg(long)]
    no_cache: bool,

    #[command(flatten)]
    base: BaseProfileArgs,

    /// Print detailed error statistics after benchmarking
    #[arg(long, help_heading = "Debug")]
    show_stats: bool,
}

impl RunArgs {
    pub(crate) fn into_parts(self) -> (Option<i32>, Vec<String>, commands::run::RunConfig) {
        let output = self
            .output
            .unwrap_or_else(|| self.format.default_filename().to_string());
        let stats_format = (self.show_stats && !self.quiet).then_some(self.stats_format);
        let bundle = if self.merge {
            Some(commands::run::BundleConfig::merge_root(
                &output,
                self.merge_downsample,
            ))
        } else if crate::cli::output::internal_subprocess_profiler_active() {
            // Only honor the env var inside an actual child profiler invocation,
            // so a stale CHRONON_MERGE_BUNDLE_DIR leaked from a prior run can't
            // silently route a plain `chronon run` into the bundle pipeline.
            std::env::var_os(crate::cli::output::MERGE_BUNDLE_DIR_ENV)
                .map(|raw| commands::run::BundleConfig::child_spool(std::path::PathBuf::from(raw)))
        } else {
            None
        };
        let capture = CaptureOptions::for_run(self.mode, self.capture, stats_format.is_some());
        let config = commands::run::RunConfig {
            output,
            format: self.format,
            duration: self.duration,
            rate: self.rate,
            control: self.control,
            stats_format,
            quiet: self.quiet,
            subprocesses: self.subprocesses,
            poll_interval: self.poll_interval,
            opts: commands::run::RunOptions {
                capture,
                binary_compression: self.binary_compression,
                gecko_skip_idle: self.gecko_skip_idle,
                full_filenames: self.full_filenames,
            },
            startup_timeout: self.startup_timeout,
            bundle,
            startup_method: self.startup_method,
        };
        (self.pid, self.command, config)
    }
}

impl DumpArgs {
    pub(crate) fn into_parts(
        self,
    ) -> (
        Option<i32>,
        Option<std::path::PathBuf>,
        CoreLibMethod,
        commands::dump::DumpOptions,
    ) {
        let opts = commands::dump::DumpOptions {
            display: commands::dump::DumpDisplayOptions {
                no_source: self.no_source,
                source_context: self.source_context,
                locals: self.locals.is_some(),
                opcodes: self.opcodes,
            },
            capture: CaptureOptions::for_dump(
                self.base,
                self.python,
                self.tuning,
                self.native_all_threads,
                self.locals.map(LocalsDisplayMode::render_mode),
                self.opcodes,
            ),
            subprocesses: self.subprocesses,
        };
        // At most one PID form is set (the `target` group enforces it).
        let pid = self.pid.or(self.pid_positional);
        (pid, self.core, self.lib_method, opts)
    }
}

impl BenchmarkArgs {
    pub(crate) fn into_parts(
        self,
    ) -> (
        i32,
        Duration,
        ThreadMode,
        commands::benchmark::BenchmarkOptions,
    ) {
        let opts = commands::benchmark::BenchmarkOptions {
            capture: CaptureOptions::for_benchmark(self.base, !self.no_cache, self.show_stats),
            show_stats: self.show_stats,
        };
        (self.pid, self.duration, self.threads, opts)
    }
}
