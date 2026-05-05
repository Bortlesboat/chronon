//! Command-line parser definitions and shared CLI helpers.
//!
//! This module defines the `chronon` CLI surface: subcommands, shared profiling
//! arguments, output-format parsing, and help styling.

pub mod collector_factory;
pub mod commands;
pub mod formatter;
pub(crate) mod merge_bundle;
#[cfg(feature = "native")]
pub mod native_unwinder;
mod opcode_names;
pub mod output;
pub mod source;
pub(crate) mod stats_output;
pub mod unwinder;

use std::num::NonZeroUsize;

use clap::builder::styling::{AnsiColor, Effects, Styles};
use clap::{Args, Parser, Subcommand, ValueEnum, ValueHint};

#[cfg(feature = "compression")]
const DEFAULT_BINARY_COMPRESSION: bool = true;
#[cfg(not(feature = "compression"))]
const DEFAULT_BINARY_COMPRESSION: bool = false;

// Keep `--help` readable enough that the structure of the CLI is obvious at a glance.
fn cli_styles() -> Styles {
    Styles::styled()
        .header(AnsiColor::Yellow.on_default() | Effects::BOLD)
        .usage(AnsiColor::Yellow.on_default() | Effects::BOLD)
        .literal(AnsiColor::Cyan.on_default() | Effects::BOLD)
        .placeholder(AnsiColor::Green.on_default())
        .valid(AnsiColor::Green.on_default() | Effects::BOLD)
        .invalid(AnsiColor::Red.on_default() | Effects::BOLD)
        .error(AnsiColor::Red.on_default() | Effects::BOLD)
}

fn parse_nonzero_usize(value: &str) -> Result<NonZeroUsize, String> {
    let parsed: usize = value
        .parse()
        .map_err(|_| format!("invalid positive integer: {value}"))?;
    NonZeroUsize::new(parsed).ok_or_else(|| "value must be at least 1".to_string())
}

fn parse_positive_usize(value: &str) -> Result<usize, String> {
    parse_nonzero_usize(value).map(NonZeroUsize::get)
}

/// 16 MiB upper bound for `--native-stack-size`.
const MAX_NATIVE_STACK_SIZE: usize = 16 * 1024 * 1024;

fn parse_stack_size(value: &str) -> Result<usize, String> {
    let parsed = parse_positive_usize(value)?;
    if parsed > MAX_NATIVE_STACK_SIZE {
        return Err(format!(
            "value must be at most {} (16 MiB)",
            MAX_NATIVE_STACK_SIZE
        ));
    }
    Ok(parsed)
}

#[derive(Parser)]
#[command(name = "chronon")]
#[command(
    about = "Sampling profiler for Python and hybrid native stacks",
    long_about = "Sampling profiler for Python and hybrid native stacks.\n\n\
        Chronon attaches to running processes or launches new ones, capturing\n\
        stack traces at configurable rates. It supports Python-only, native-only,\n\
        and hybrid Python + native stack unwinding."
)]
#[command(version, propagate_version = true, infer_subcommands = true)]
#[command(styles = cli_styles())]
#[command(subcommand_required = true, arg_required_else_help = true)]
#[command(after_help = "\
Examples:
  chronon run --pid 1234                Profile a running process
  chronon run -- python3 script.py      Launch and profile a script
  chronon run --native -- python3 app.py  Hybrid Python + native stacks
  chronon run --native-only -- ./my_app   Native-only profiling
  chronon dump --pid 1234               One-shot stack dump with source
  chronon dump --core core.1234         Analyze a Linux core file")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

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

    /// Command to run (any executable, passed through as-is)
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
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

    /// Profiling duration in seconds (0 = until exit or Ctrl-C)
    #[arg(
        short = 'd',
        long,
        default_value_t = 0,
        help_heading = "Sampling",
        value_name = "SECONDS"
    )]
    pub(crate) duration: u64,

    /// Target sample rate (e.g., 100, 1000, 10k, 100k). 0 = max speed
    #[arg(
        short = 'r',
        long,
        default_value = "100",
        help_heading = "Sampling",
        value_name = "RATE"
    )]
    pub(crate) rate: String,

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

    /// Subprocess discovery polling interval
    #[arg(long, default_value_t = chronon::children::DEFAULT_POLL_INTERVAL_MS, help_heading = "Advanced", value_name = "MS")]
    poll_interval: u64,

    /// Startup probe timeout in milliseconds.
    #[arg(long, default_value_t = commands::run::DEFAULT_STARTUP_TIMEOUT_MS,
          value_parser = clap::value_parser!(u64).range(1..),
          help_heading = "Advanced", value_name = "MS")]
    startup_timeout: u64,

    /// How to wait for the spawned target to become ready for profiling
    #[arg(long, value_enum, default_value_t = StartupMethod::TraceExec, help_heading = "Advanced", value_name = "METHOD")]
    startup_method: StartupMethod,
}

/// User-facing startup-probe technique for spawned targets.
///
/// `--native-only` overrides this and skips startup probing entirely.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum StartupMethod {
    /// Trace exec transitions to attach at the earliest Python-ready point.
    TraceExec,
    /// Poll the target for Python readiness without intercepting exec.
    Poll,
}

#[derive(Args)]
pub(crate) struct DumpArgs {
    /// Process ID to dump (mutually exclusive with --core)
    #[arg(short = 'p', long, conflicts_with = "core")]
    pub(crate) pid: Option<i32>,

    /// Core file to analyze (mutually exclusive with --pid)
    #[arg(short = 'c', long, conflicts_with = "pid", value_hint = ValueHint::FilePath)]
    pub(crate) core: Option<std::path::PathBuf>,

    /// Method for discovering shared libraries in core files
    #[arg(long, value_enum, default_value_t = CoreLibMethod::Auto)]
    lib_method: CoreLibMethod,

    /// Hide source code lines
    #[arg(long, help_heading = "Display")]
    pub(crate) no_source: bool,

    /// Show local variables for each Python frame
    #[arg(long, help_heading = "Display")]
    pub(crate) locals: bool,

    #[command(flatten)]
    pub(crate) base: BaseProfileArgs,

    #[command(flatten)]
    pub(crate) python: PythonAwareArgs,

    #[command(flatten)]
    tuning: NativeTuningArgs,

    /// Sample all OS threads, not just Python ones (requires --native or --native-only)
    #[arg(long, requires = "native_mode", help_heading = "Stack Unwinding")]
    native_all_threads: bool,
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
    output: Option<String>,

    /// Insert synthetic per-frame opcode frames into the replayed output
    #[arg(long)]
    opcodes: bool,

    /// Merge multiple binary spools into one replayed output.
    #[arg(long, requires = "format")]
    merge: bool,

    /// Keep every Nth logical sample per process during merged replay.
    #[arg(long, requires = "merge", value_name = "N", value_parser = parse_nonzero_usize)]
    merge_downsample: Option<NonZeroUsize>,

    /// Show full file paths instead of basenames in output
    #[arg(long)]
    full_filenames: bool,
}

#[derive(Args)]
pub(crate) struct BenchmarkArgs {
    /// Process ID to benchmark
    pid: i32,

    /// Benchmark duration
    #[arg(short, long, default_value_t = 10, value_name = "SECONDS")]
    duration: u64,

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

#[derive(Subcommand)]
pub enum Commands {
    /// Profile a process and generate one of Chronon's output formats
    ///
    /// Either attach to a running process with --pid, or run a new process:
    ///   chronon run --pid 1234                    # Attach to PID
    ///   chronon run -- python3 script.py          # Run a Python script
    ///   chronon run -- python3 -m mymodule        # Run a Python module
    ///   chronon run -- /usr/bin/myapp arg1 arg2   # Run any native binary
    #[command(
        verbatim_doc_comment,
        visible_alias = "r",
        after_help = "\
Examples:
  chronon run --pid 1234 -o out.svg       Attach and write flamegraph
  chronon run -d 30 -- python3 app.py     Profile for 30 seconds
  chronon run -r 10k --native -- ./app    10kHz hybrid profiling
  chronon run --opcodes -f stackcollapse -- python3 app.py
  chronon run -f gecko -- python3 app.py  Firefox Profiler format
  chronon run --subprocesses -- gunicorn  Track child workers"
    )]
    Run(RunArgs),

    /// One-shot stack dump with source context
    #[command(
        visible_alias = "d",
        after_help = "\
Examples:
  chronon dump --pid 1234                 Dump all threads
  chronon dump --pid 1234 --locals        Dump stack frames with local variables
  chronon dump --native --pid 1234        Include native frames
  chronon dump --native --native-all-threads --pid 1234
                                         Include native-only OS threads too
  chronon dump --native-only --pid 1234   Native-only stack dump (samply-style)
  chronon dump --core core.1234           Analyze a Linux core file
  chronon dump --core core --no-source    Frames only, no source"
    )]
    Dump(DumpArgs),

    /// Replay a binary profile into different output formats
    ///
    /// Read a `.bin` or `.chronon` profile and convert it to flamegraph SVG,
    /// speedscope JSON, or Firefox Profiler JSON as if the session were still
    /// live.
    ///
    /// Examples:
    ///   chronon replay profile.bin                              # flamegraph SVG
    ///   chronon replay profile.bin -f speedscope -o out.json    # speedscope JSON
    ///   chronon replay profile.bin -f stackcollapse --opcodes   # synthetic opcode frames
    #[command(verbatim_doc_comment)]
    Replay(ReplayArgs),

    /// Measure raw sampling throughput
    #[command(
        hide = true,
        visible_alias = "b",
        after_help = "\
Examples:
  chronon benchmark 1234                  Benchmark for 10s (default)
  chronon benchmark 1234 -d 60            Benchmark for 60 seconds
  chronon benchmark 1234 --native         Benchmark with native unwinding
  chronon benchmark 1234 --show-stats     Show detailed error breakdown"
    )]
    Benchmark(BenchmarkArgs),
}

#[derive(Clone, Copy, ValueEnum)]
pub enum ThreadMode {
    /// Profile all threads
    All,
    /// Profile only the main thread
    Main,
    /// Profile only the active Python thread (GIL holder)
    Active,
}

impl ThreadMode {
    #[must_use]
    pub fn thread_selection(self) -> chronon::ThreadSelection {
        match self {
            ThreadMode::All => chronon::ThreadSelection::AllThreads,
            ThreadMode::Main => chronon::ThreadSelection::MainThread,
            ThreadMode::Active => chronon::ThreadSelection::OnlyActive,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum ProfileMode {
    /// All threads, no CPU status check (fastest)
    Wall,
    /// Only threads on CPU
    Cpu,
    /// Only threads holding GIL
    Gil,
    /// All threads with full status
    All,
    /// Only threads with active exceptions (requires Python 3.15+)
    Exception,
}

#[derive(Clone, ValueEnum, Default)]
pub enum CoreLibMethod {
    /// Try rendezvous first, fall back to `NT_FILE`
    #[default]
    Auto,
    /// Use rendezvous structure (`r_debug` via `DT_DEBUG`)
    Rendezvous,
    /// Use `NT_FILE` note
    NtFile,
}

#[derive(Clone, Copy, ValueEnum, Default)]
pub enum OutputFormat {
    /// Flamegraph SVG output
    #[default]
    Flamegraph,
    /// Binary profile format (for post-processing)
    Binary,
    /// Firefox Profiler JSON format (<https://profiler.firefox.com/>)
    Gecko,
    /// Speedscope JSON format (<https://www.speedscope.app/>)
    Speedscope,
    /// Chrome Trace Event JSON format (<https://ui.perfetto.dev/>)
    Chrometrace,
    /// Collapsed/folded stack format (for FlameGraph tools)
    Stackcollapse,
}

impl OutputFormat {
    /// Returns the default output filename for this format.
    pub fn default_filename(&self) -> &'static str {
        match self {
            OutputFormat::Flamegraph => "profile.svg",
            OutputFormat::Binary => "profile.bin",
            OutputFormat::Gecko => "profile.gecko.json",
            OutputFormat::Speedscope => "profile.speedscope.json",
            OutputFormat::Chrometrace => "profile.chrometrace.json",
            OutputFormat::Stackcollapse => "profile.folded",
        }
    }

    /// Returns the CLI value name used with `--format`.
    pub fn cli_name(&self) -> &'static str {
        match self {
            OutputFormat::Flamegraph => "flamegraph",
            OutputFormat::Binary => "binary",
            OutputFormat::Gecko => "gecko",
            OutputFormat::Speedscope => "speedscope",
            OutputFormat::Chrometrace => "chrometrace",
            OutputFormat::Stackcollapse => "stackcollapse",
        }
    }

    /// Returns a human-readable description of the format.
    pub fn label(&self) -> &'static str {
        match self {
            OutputFormat::Flamegraph => "flamegraph SVG",
            OutputFormat::Binary => "binary profile",
            OutputFormat::Gecko => "Firefox Profiler JSON",
            OutputFormat::Speedscope => "speedscope JSON",
            OutputFormat::Chrometrace => "Chrome Trace Event JSON (Perfetto)",
            OutputFormat::Stackcollapse => "collapsed stacks",
        }
    }

    /// Returns the URL of an interactive viewer for this format, if any.
    #[must_use]
    pub fn viewer_url(self) -> Option<&'static str> {
        match self {
            OutputFormat::Speedscope => {
                Some("https://www.speedscope.app/")
            }
            OutputFormat::Gecko => Some("https://profiler.firefox.com/"),
            OutputFormat::Chrometrace => Some("https://ui.perfetto.dev/"),
            OutputFormat::Flamegraph | OutputFormat::Binary | OutputFormat::Stackcollapse => None,
        }
    }

    /// Whether this format can be produced by replaying a merged bundle.
    #[must_use]
    pub fn supports_merge(self) -> bool {
        matches!(self, Self::Gecko | Self::Speedscope | Self::Chrometrace)
    }
}

#[derive(Clone, Copy, ValueEnum, Default)]
pub enum ReplayOutputFormat {
    /// Flamegraph SVG output
    #[default]
    Flamegraph,
    /// Firefox Profiler JSON format (<https://profiler.firefox.com/>)
    Gecko,
    /// Speedscope JSON format (<https://www.speedscope.app/>)
    Speedscope,
    /// Chrome Trace Event JSON format (<https://ui.perfetto.dev/>)
    Chrometrace,
    /// Collapsed/folded stack format (for FlameGraph tools)
    Stackcollapse,
}

impl ReplayOutputFormat {
    #[must_use]
    pub fn as_output_format(self) -> OutputFormat {
        match self {
            Self::Flamegraph => OutputFormat::Flamegraph,
            Self::Gecko => OutputFormat::Gecko,
            Self::Speedscope => OutputFormat::Speedscope,
            Self::Chrometrace => OutputFormat::Chrometrace,
            Self::Stackcollapse => OutputFormat::Stackcollapse,
        }
    }

    #[must_use]
    pub fn supports_merge(self) -> bool {
        matches!(self, Self::Gecko | Self::Speedscope | Self::Chrometrace)
    }
}

/// Python version with named fields for clarity.
#[derive(Clone, Copy, Debug, Default)]
pub struct PythonVersion {
    pub major: u8,
    pub minor: u8,
    pub micro: u8,
}

impl PythonVersion {
    pub fn as_tuple(self) -> (u8, u8, u8) {
        (self.major, self.minor, self.micro)
    }
}

impl From<(u8, u8, u8)> for PythonVersion {
    fn from((major, minor, micro): (u8, u8, u8)) -> Self {
        Self {
            major,
            minor,
            micro,
        }
    }
}

/// Shared capture options reused across CLI commands and subprocess replay.
#[derive(Debug, Clone, Copy)]
pub struct CaptureOptions {
    pub mode: ProfileMode,
    pub native: bool,
    pub native_only: bool,
    pub native_stack_size: Option<usize>,
    pub native_max_frames: Option<usize>,
    pub show_python_runtime: bool,
    pub no_gc: bool,
    pub blocking: bool,
    pub native_all_threads: bool,
    pub opcodes: bool,
    pub cache_frames: bool,
    pub locals: bool,
    pub collect_stats: bool,
}

impl Default for CaptureOptions {
    fn default() -> Self {
        Self {
            mode: ProfileMode::Wall,
            native: false,
            native_only: false,
            native_stack_size: None,
            native_max_frames: None,
            show_python_runtime: false,
            no_gc: false,
            blocking: false,
            native_all_threads: false,
            opcodes: false,
            cache_frames: true,
            locals: false,
            collect_stats: false,
        }
    }
}

impl CaptureOptions {
    #[must_use]
    pub(crate) fn native_enabled(self) -> bool {
        self.native || self.native_only
    }

    #[must_use]
    pub(crate) fn for_run(mode: ProfileMode, args: RunCaptureArgs, collect_stats: bool) -> Self {
        Self {
            mode,
            native: args.base.native,
            native_only: args.python.native_only,
            native_stack_size: args.tuning.native_stack_size,
            native_max_frames: args.tuning.native_max_frames,
            show_python_runtime: args.python.show_python_runtime,
            no_gc: args.python.no_gc,
            blocking: args.base.blocking,
            native_all_threads: args.native_all_threads,
            opcodes: args.opcodes,
            cache_frames: !args.python.no_cache,
            locals: false,
            collect_stats,
        }
    }

    #[must_use]
    pub(crate) fn for_dump(
        base: BaseProfileArgs,
        python: PythonAwareArgs,
        tuning: NativeTuningArgs,
        native_all_threads: bool,
        locals: bool,
    ) -> Self {
        Self {
            mode: ProfileMode::All,
            native: base.native,
            native_only: python.native_only,
            native_stack_size: tuning.native_stack_size,
            native_max_frames: tuning.native_max_frames,
            show_python_runtime: python.show_python_runtime,
            no_gc: python.no_gc,
            blocking: base.blocking,
            native_all_threads,
            opcodes: true,
            cache_frames: !python.no_cache,
            locals,
            collect_stats: false,
        }
    }

    #[must_use]
    pub(crate) fn for_benchmark(
        base: BaseProfileArgs,
        cache_frames: bool,
        collect_stats: bool,
    ) -> Self {
        Self {
            mode: ProfileMode::Wall,
            native: base.native,
            blocking: base.blocking,
            cache_frames,
            collect_stats,
            ..Self::default()
        }
    }

    #[must_use]
    pub(crate) fn to_profiling_mode(self) -> chronon::ProfilingMode {
        self.mode.to_profiling_mode()
    }

    #[must_use]
    pub(crate) fn thread_selection(self) -> chronon::ThreadSelection {
        self.mode.thread_selection()
    }

    #[must_use]
    pub(crate) fn profiling_mode_for_output(self, format: OutputFormat) -> chronon::ProfilingMode {
        match format {
            OutputFormat::Gecko => chronon::ProfilingMode::All,
            _ => self.to_profiling_mode(),
        }
    }

    #[must_use]
    pub(crate) fn to_unwinder_config(
        self,
        mode: chronon::ProfilingMode,
    ) -> chronon::UnwinderConfig {
        use chronon::{DebugConfig, NativeUnwindConfig, ProfilingConfig, PythonUnwindConfig};

        let mut native = NativeUnwindConfig {
            enabled: self.native_enabled(),
            include_native_threads: self.native_all_threads,
            ..Default::default()
        };
        if let Some(stack_size) = self.native_stack_size {
            native.stack_size = stack_size;
        }
        if let Some(max_frames) = self.native_max_frames {
            native.max_frames = max_frames;
        }

        chronon::UnwinderConfig {
            profiling: ProfilingConfig {
                mode,
                blocking: self.blocking,
                skip_non_matching_threads: !matches!(mode, chronon::ProfilingMode::All),
                ..Default::default()
            },
            native,
            python: PythonUnwindConfig {
                gc: !self.no_gc,
                opcodes: self.opcodes,
                cache_frames: self.cache_frames,
                locals: self.locals,
            },
            debug: DebugConfig {
                collect_stats: self.collect_stats,
                ..Default::default()
            },
        }
    }

    pub(crate) fn validate_native_only(self) -> Result<(), String> {
        if self.native_only && self.mode.requires_python() {
            return Err(format!(
                "--native-only cannot be used with --mode {}. \
                 GIL and exception modes require a Python process.",
                self.mode.name()
            ));
        }
        Ok(())
    }

    pub(crate) fn append_run_flags(self, cmd: &mut std::process::Command) {
        cmd.arg("--mode").arg(self.mode.name());

        if self.native_only {
            cmd.arg("--native-only");
        } else if self.native {
            cmd.arg("--native");
        }

        if self.native_all_threads {
            cmd.arg("--native-all-threads");
        }
        if self.show_python_runtime {
            cmd.arg("--show-python-runtime");
        }
        if self.no_gc {
            cmd.arg("--no-gc");
        }
        if !self.cache_frames {
            cmd.arg("--no-cache");
        }
        if self.blocking {
            cmd.arg("--blocking");
        }
        if let Some(stack_size) = self.native_stack_size {
            cmd.arg("--native-stack-size").arg(stack_size.to_string());
        }
        if let Some(max_frames) = self.native_max_frames {
            cmd.arg("--native-max-frames").arg(max_frames.to_string());
        }
        if self.opcodes {
            cmd.arg("--opcodes");
        }
    }
}

impl ProfileMode {
    pub fn to_profiling_mode(self) -> chronon::ProfilingMode {
        match self {
            ProfileMode::Wall => chronon::ProfilingMode::Wall,
            ProfileMode::Cpu => chronon::ProfilingMode::Cpu,
            ProfileMode::Gil => chronon::ProfilingMode::Gil,
            ProfileMode::All => chronon::ProfilingMode::All,
            ProfileMode::Exception => chronon::ProfilingMode::Exception,
        }
    }

    #[must_use]
    pub fn thread_selection(self) -> chronon::ThreadSelection {
        match self {
            ProfileMode::Gil => chronon::ThreadSelection::OnlyActive,
            ProfileMode::Wall | ProfileMode::Cpu | ProfileMode::All | ProfileMode::Exception => {
                chronon::ThreadSelection::AllThreads
            }
        }
    }

    /// Returns true if this mode requires Python 3.15+ for exception detection.
    pub fn requires_exception_detection(&self) -> bool {
        matches!(self, ProfileMode::Exception)
    }

    /// Returns true if this mode requires a Python process.
    ///
    /// GIL and Exception modes are Python-specific concepts that have no
    /// meaning for native-only profiling.
    pub fn requires_python(&self) -> bool {
        matches!(self, ProfileMode::Gil | ProfileMode::Exception)
    }

    /// Returns the CLI name of this mode for use in error messages.
    #[inline]
    pub fn name(&self) -> &'static str {
        match self {
            ProfileMode::Wall => "wall",
            ProfileMode::Cpu => "cpu",
            ProfileMode::Gil => "gil",
            ProfileMode::All => "all",
            ProfileMode::Exception => "exception",
        }
    }
}

impl RunArgs {
    pub(crate) fn into_parts(self) -> (Option<i32>, Vec<String>, commands::run::RunConfig) {
        let output = self
            .output
            .unwrap_or_else(|| self.format.default_filename().to_string());
        let show_stats = self.show_stats && !self.quiet;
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
        let capture = CaptureOptions::for_run(self.mode, self.capture, show_stats);
        let config = commands::run::RunConfig {
            output,
            format: self.format,
            duration: self.duration,
            rate_str: self.rate,
            control: self.control,
            show_stats,
            quiet: self.quiet,
            subprocesses: self.subprocesses,
            poll_interval_ms: self.poll_interval,
            opts: commands::run::RunOptions {
                capture,
                binary_compression: self.binary_compression,
                gecko_skip_idle: self.gecko_skip_idle,
                full_filenames: self.full_filenames,
            },
            startup_timeout_ms: self.startup_timeout,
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
                locals: self.locals,
            },
            capture: CaptureOptions::for_dump(
                self.base,
                self.python,
                self.tuning,
                self.native_all_threads,
                self.locals,
            ),
        };
        (self.pid, self.core, self.lib_method, opts)
    }
}

impl BenchmarkArgs {
    pub(crate) fn into_parts(
        self,
    ) -> (i32, u64, ThreadMode, commands::benchmark::BenchmarkOptions) {
        let opts = commands::benchmark::BenchmarkOptions {
            capture: CaptureOptions::for_benchmark(self.base, !self.no_cache, self.show_stats),
            show_stats: self.show_stats,
        };
        (self.pid, self.duration, self.threads, opts)
    }
}

#[cfg(test)]
mod tests {
    use chronon::ThreadSelection;
    use clap::{error::ErrorKind, Parser};

    use super::{CaptureOptions, Cli, Commands, ProfileMode, StartupMethod};

    #[test]
    fn native_only_marks_native_unwinding_enabled() {
        let config = CaptureOptions {
            mode: ProfileMode::Wall,
            native_only: true,
            ..Default::default()
        }
        .to_unwinder_config(chronon::ProfilingMode::Wall);

        assert!(config.native.enabled);
    }

    #[test]
    fn native_tuning_maps_to_native_unwind_config() {
        let config = CaptureOptions {
            mode: ProfileMode::Wall,
            native: true,
            native_stack_size: Some(65_536),
            native_max_frames: Some(2_048),
            ..Default::default()
        }
        .to_unwinder_config(chronon::ProfilingMode::Wall);

        assert_eq!(config.native.stack_size, 65_536);
        assert_eq!(config.native.max_frames, 2_048);
    }

    #[test]
    fn gil_mode_uses_only_active_thread_selection() {
        assert_eq!(
            ProfileMode::Gil.thread_selection(),
            ThreadSelection::OnlyActive
        );
        assert_eq!(
            ProfileMode::Wall.thread_selection(),
            ThreadSelection::AllThreads
        );
        assert_eq!(
            ProfileMode::Cpu.thread_selection(),
            ThreadSelection::AllThreads
        );
        assert_eq!(
            ProfileMode::All.thread_selection(),
            ThreadSelection::AllThreads
        );
        assert_eq!(
            ProfileMode::Exception.thread_selection(),
            ThreadSelection::AllThreads
        );
    }

    #[test]
    fn append_run_flags_propagates_native_tuning() {
        let capture = CaptureOptions {
            mode: ProfileMode::Wall,
            native: true,
            native_stack_size: Some(32_768),
            native_max_frames: Some(4_096),
            ..Default::default()
        };
        let mut cmd = std::process::Command::new("chronon");

        capture.append_run_flags(&mut cmd);

        let args: Vec<_> = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();

        assert!(args
            .windows(2)
            .any(|pair| pair == ["--native-stack-size", "32768"]));
        assert!(args
            .windows(2)
            .any(|pair| pair == ["--native-max-frames", "4096"]));
    }

    #[test]
    fn append_run_flags_propagates_no_cache() {
        let capture = CaptureOptions {
            mode: ProfileMode::Wall,
            cache_frames: false,
            ..Default::default()
        };
        let mut cmd = std::process::Command::new("chronon");

        capture.append_run_flags(&mut cmd);

        let args: Vec<_> = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();

        assert!(args.iter().any(|arg| arg == "--no-cache"));
    }

    #[test]
    fn run_cli_accepts_native_tuning_with_native_mode() {
        let cli = Cli::try_parse_from([
            "chronon",
            "run",
            "--pid",
            "1234",
            "--native-only",
            "--native-stack-size",
            "65536",
            "--native-max-frames",
            "4096",
        ])
        .expect("run CLI should accept native tuning in native mode");

        let Commands::Run(args) = cli.command else {
            panic!("expected run command");
        };
        let (_, _, config) = args.into_parts();

        assert_eq!(config.opts.capture.native_stack_size, Some(65_536));
        assert_eq!(config.opts.capture.native_max_frames, Some(4_096));
        assert!(config.opts.capture.native_only);
    }

    #[test]
    fn run_cli_quiet_disables_show_stats_in_parts() {
        let cli =
            Cli::try_parse_from(["chronon", "run", "--pid", "1234", "--show-stats", "--quiet"])
                .expect("run CLI should accept --quiet with --show-stats");

        let Commands::Run(args) = cli.command else {
            panic!("expected run command");
        };
        let (_, _, config) = args.into_parts();

        assert!(config.quiet);
        assert!(!config.show_stats);
        assert!(!config.opts.capture.collect_stats);
    }

    #[test]
    fn run_cli_accepts_no_cache() {
        let cli = Cli::try_parse_from(["chronon", "run", "--pid", "1234", "--no-cache"])
            .expect("run CLI should accept --no-cache");

        let Commands::Run(args) = cli.command else {
            panic!("expected run command");
        };
        let (_, _, config) = args.into_parts();

        assert!(!config.opts.capture.cache_frames);
        assert!(
            !config
                .opts
                .capture
                .to_unwinder_config(chronon::ProfilingMode::Wall)
                .python
                .cache_frames
        );
    }

    #[test]
    fn run_cli_accepts_poll_startup_method() {
        let cli =
            Cli::try_parse_from(["chronon", "run", "--startup-method", "poll", "--", "python"])
                .expect("run CLI should accept --startup-method poll");

        let Commands::Run(args) = cli.command else {
            panic!("expected run command");
        };
        let (_, _, config) = args.into_parts();

        assert_eq!(config.startup_method, StartupMethod::Poll);
    }

    #[test]
    fn dump_cli_accepts_native_tuning_with_native_mode() {
        let cli = Cli::try_parse_from([
            "chronon",
            "dump",
            "--pid",
            "1234",
            "--native",
            "--native-stack-size",
            "131072",
            "--native-max-frames",
            "2048",
        ])
        .expect("dump CLI should accept native tuning in native mode");

        let Commands::Dump(args) = cli.command else {
            panic!("expected dump command");
        };
        let (_, _, _, opts) = args.into_parts();

        assert_eq!(opts.capture.native_stack_size, Some(131_072));
        assert_eq!(opts.capture.native_max_frames, Some(2_048));
        assert!(opts.capture.native);
    }

    #[test]
    fn dump_cli_accepts_no_cache() {
        let cli = Cli::try_parse_from(["chronon", "dump", "--pid", "1234", "--no-cache"])
            .expect("dump CLI should accept --no-cache");

        let Commands::Dump(args) = cli.command else {
            panic!("expected dump command");
        };
        let (_, _, _, opts) = args.into_parts();

        assert!(!opts.capture.cache_frames);
        assert!(
            !opts
                .capture
                .to_unwinder_config(chronon::ProfilingMode::All)
                .python
                .cache_frames
        );
    }

    #[test]
    fn dump_cli_accepts_native_all_threads_with_native_mode() {
        let cli = Cli::try_parse_from([
            "chronon",
            "dump",
            "--pid",
            "1234",
            "--native",
            "--native-all-threads",
        ])
        .expect("dump CLI should accept --native-all-threads in native mode");

        let Commands::Dump(args) = cli.command else {
            panic!("expected dump command");
        };
        let (_, _, _, opts) = args.into_parts();

        assert!(opts.capture.native);
        assert!(opts.capture.native_all_threads);
    }

    #[test]
    fn dump_cli_accepts_native_all_threads_with_native_only_mode() {
        let cli = Cli::try_parse_from([
            "chronon",
            "dump",
            "--pid",
            "1234",
            "--native-only",
            "--native-all-threads",
        ])
        .expect("dump CLI should accept --native-all-threads in native-only mode");

        let Commands::Dump(args) = cli.command else {
            panic!("expected dump command");
        };
        let (_, _, _, opts) = args.into_parts();

        assert!(opts.capture.native_only);
        assert!(opts.capture.native_all_threads);
    }

    #[test]
    fn run_cli_rejects_native_tuning_without_native_mode() {
        let err = match Cli::try_parse_from([
            "chronon",
            "run",
            "--pid",
            "1234",
            "--native-stack-size",
            "65536",
        ]) {
            Ok(_) => panic!("run CLI should reject native tuning without native mode"),
            Err(err) => err,
        };

        assert_eq!(err.kind(), ErrorKind::MissingRequiredArgument);
    }

    #[test]
    fn dump_cli_rejects_native_tuning_without_native_mode() {
        let err = match Cli::try_parse_from([
            "chronon",
            "dump",
            "--pid",
            "1234",
            "--native-max-frames",
            "4096",
        ]) {
            Ok(_) => panic!("dump CLI should reject native tuning without native mode"),
            Err(err) => err,
        };

        assert_eq!(err.kind(), ErrorKind::MissingRequiredArgument);
    }

    #[test]
    fn dump_cli_rejects_native_all_threads_without_native_mode() {
        let err =
            match Cli::try_parse_from(["chronon", "dump", "--pid", "1234", "--native-all-threads"])
            {
                Ok(_) => panic!("dump CLI should reject --native-all-threads without native mode"),
                Err(err) => err,
            };

        assert_eq!(err.kind(), ErrorKind::MissingRequiredArgument);
    }

    #[test]
    fn run_cli_rejects_zero_native_stack_size() {
        let err = match Cli::try_parse_from([
            "chronon",
            "run",
            "--pid",
            "1234",
            "--native",
            "--native-stack-size",
            "0",
        ]) {
            Ok(_) => panic!("run CLI should reject zero native stack size"),
            Err(err) => err,
        };

        assert_eq!(err.kind(), ErrorKind::ValueValidation);
        assert!(err.to_string().contains("value must be at least 1"));
    }

    #[test]
    fn run_cli_rejects_native_stack_size_above_16_mib() {
        let err = match Cli::try_parse_from([
            "chronon",
            "run",
            "--pid",
            "1234",
            "--native",
            "--native-stack-size",
            "16777217", // 16 MiB + 1
        ]) {
            Ok(_) => panic!("run CLI should reject stack size above 16 MiB"),
            Err(err) => err,
        };

        assert_eq!(err.kind(), ErrorKind::ValueValidation);
        assert!(err.to_string().contains("16 MiB"));
    }

    #[test]
    fn run_cli_accepts_exact_16_mib_stack_size() {
        // 16 MiB exactly should be accepted
        let result = Cli::try_parse_from([
            "chronon",
            "run",
            "--pid",
            "1234",
            "--native",
            "--native-stack-size",
            "16777216", // exactly 16 MiB
        ]);
        assert!(result.is_ok());
    }

    #[test]
    fn dump_cli_rejects_zero_native_max_frames() {
        let err = match Cli::try_parse_from([
            "chronon",
            "dump",
            "--pid",
            "1234",
            "--native-only",
            "--native-max-frames",
            "0",
        ]) {
            Ok(_) => panic!("dump CLI should reject zero native max frames"),
            Err(err) => err,
        };

        assert_eq!(err.kind(), ErrorKind::ValueValidation);
        assert!(err.to_string().contains("value must be at least 1"));
    }
}
