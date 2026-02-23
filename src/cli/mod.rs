//! CLI module for chronon-rs commands.
//!
//! Provides a unified interface for all CLI commands with shared utilities.

pub mod commands;
pub mod formatter;
#[cfg(feature = "native")]
pub mod native_unwinder;
pub mod output;
pub mod source;
pub mod unwinder;

use clap::{Parser, Subcommand, ValueEnum};

#[cfg(feature = "compression")]
const DEFAULT_BINARY_COMPRESSION: bool = true;
#[cfg(not(feature = "compression"))]
const DEFAULT_BINARY_COMPRESSION: bool = false;

#[derive(Parser)]
#[command(name = "chronon")]
#[command(about = "A remote Python profiler", long_about = None)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Profile a process and generate a flamegraph
    ///
    /// Either attach to a running process with --pid, or run a new process:
    ///   chronon run --pid 1234                    # Attach to PID
    ///   chronon run -- python3 script.py          # Run a Python script
    ///   chronon run -- python3 -m mymodule        # Run a Python module
    ///   chronon run -- /usr/bin/myapp arg1 arg2   # Run any native binary
    #[command(verbatim_doc_comment)]
    Run {
        /// PID of running process to attach to
        #[arg(short = 'p', long)]
        pid: Option<i32>,

        /// Command to run (any executable, passed through as-is)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,

        /// Output file path (default depends on format: profile.svg, profile.bin, etc.)
        #[arg(short = 'o', long)]
        output: Option<String>,

        /// Output format
        #[arg(short = 'f', long, value_enum, default_value_t = OutputFormat::Flamegraph)]
        format: OutputFormat,

        /// Compress binary output with zstd (`--format binary` only).
        ///
        /// Set to `false` to write uncompressed sample payloads.
        #[arg(
            long,
            default_value_t = DEFAULT_BINARY_COMPRESSION,
            action = clap::ArgAction::Set
        )]
        binary_compression: bool,

        /// Profiling duration in seconds (0 = until process exits or Ctrl-C)
        #[arg(short = 'd', long, default_value_t = 0)]
        duration: u64,

        /// Target sample rate (e.g., 100, 1000, 10k, 100k). 0 = max speed
        #[arg(short = 'r', long, default_value = "1000")]
        rate: String,

        /// Profiling mode
        #[arg(long, value_enum, default_value_t = ProfileMode::Wall)]
        mode: ProfileMode,

        /// Enable native stack unwinding (hybrid Python + C stacks)
        #[arg(long)]
        native: bool,

        /// Profile as native-only (skip Python detection entirely)
        #[arg(long, conflicts_with = "native")]
        native_only: bool,

        /// Show Python runtime frames (libpython/python binary internals) in native mode.
        /// By default these are hidden to reduce noise.
        #[arg(long)]
        show_python_runtime: bool,

        /// Exclude GC frames
        #[arg(long)]
        no_gc: bool,

        /// Enable blocking mode (suspend target during sampling)
        #[arg(long)]
        blocking: bool,

        /// Skip idle threads in Gecko output (threads not holding GIL and not on CPU)
        #[arg(long)]
        gecko_skip_idle: bool,

        /// Show detailed failed-sample statistics after profiling (including failed merges)
        #[arg(long)]
        show_stats: bool,

        /// Track subprocesses recursively, producing one output file per subprocess.
        ///
        /// Each discovered child process spawns a new chronon profiler.
        /// By default only Python subprocesses are tracked; pass --native-only
        /// to track all subprocesses regardless of runtime.
        #[arg(long)]
        subprocesses: bool,

        /// Subprocess discovery polling interval in milliseconds.
        ///
        /// Controls how frequently new child processes are discovered when
        /// --subprocesses is enabled. Lower values detect subprocesses faster
        /// but add slightly more overhead.
        #[arg(long, default_value_t = chronon::children::DEFAULT_POLL_INTERVAL_MS)]
        poll_interval: u64,

        /// Emit a Perfetto-compatible self-trace of chronon's sampling phases to PATH
        #[arg(long, value_name = "PATH")]
        #[cfg(feature = "self-trace")]
        self_trace: Option<String>,
    },

    /// Single-shot stack dump with source code
    Dump {
        /// Process ID to dump (mutually exclusive with --core)
        #[arg(short = 'p', long, conflicts_with = "core")]
        pid: Option<i32>,

        /// Core file to analyze (mutually exclusive with --pid)
        #[arg(short = 'c', long, conflicts_with = "pid")]
        core: Option<std::path::PathBuf>,

        /// Method for discovering shared libraries in core files
        #[arg(long, value_enum, default_value_t = CoreLibMethod::Auto)]
        lib_method: CoreLibMethod,

        /// Don't show source code lines
        #[arg(long)]
        no_source: bool,

        /// Enable native stack unwinding (hybrid Python + C stacks)
        #[arg(long)]
        native: bool,

        /// Show Python runtime frames (libpython/python binary internals) in native mode.
        /// By default these are hidden to reduce noise.
        #[arg(long)]
        show_python_runtime: bool,

        /// Exclude GC frames
        #[arg(long)]
        no_gc: bool,

        /// Enable blocking mode (suspend target during sampling)
        #[arg(long)]
        blocking: bool,
    },

    /// Benchmark sampling performance
    Benchmark {
        /// Process ID to benchmark
        pid: i32,

        /// Benchmark duration in seconds
        #[arg(short, long, default_value_t = 10)]
        duration: u64,

        /// Thread mode
        #[arg(long, value_enum, default_value_t = ThreadMode::All)]
        threads: ThreadMode,

        /// Disable frame caching
        #[arg(long)]
        no_cache: bool,

        /// Enable native stack unwinding (hybrid Python + C stacks)
        #[arg(long)]
        native: bool,

        /// Enable blocking mode (suspend target during sampling)
        #[arg(long)]
        blocking: bool,

        /// Show detailed failed-sample statistics after benchmarking
        #[arg(long)]
        show_stats: bool,

        /// Emit a Perfetto-compatible self-trace of chronon's sampling phases to PATH
        #[arg(long, value_name = "PATH")]
        #[cfg(feature = "self-trace")]
        self_trace: Option<String>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub enum ThreadMode {
    All,
    Main,
    Active,
}

#[derive(Clone, ValueEnum)]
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

#[derive(Clone, ValueEnum, Default)]
pub enum OutputFormat {
    /// Flamegraph SVG output
    #[default]
    Flamegraph,
    /// Binary profile format (for post-processing)
    Binary,
    /// Firefox Profiler JSON format (<https://profiler.firefox.com>/)
    Gecko,
    /// Speedscope JSON format (<https://www.speedscope.app>/)
    Speedscope,
}

impl OutputFormat {
    /// Returns the default output filename for this format.
    pub fn default_filename(&self) -> &'static str {
        match self {
            OutputFormat::Flamegraph => "profile.svg",
            OutputFormat::Binary => "profile.bin",
            OutputFormat::Gecko => "profile.gecko.json",
            OutputFormat::Speedscope => "profile.speedscope.json",
        }
    }

    /// Returns the CLI value name used with `--format`.
    pub fn cli_name(&self) -> &'static str {
        match self {
            OutputFormat::Flamegraph => "flamegraph",
            OutputFormat::Binary => "binary",
            OutputFormat::Gecko => "gecko",
            OutputFormat::Speedscope => "speedscope",
        }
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

/// Shared profiling feature flags used across CLI commands.
///
/// Groups the boolean profiling toggles (`native`, `no_gc`, `blocking`)
/// that appear in both `DumpOptions` and `RunOptions`.
#[derive(Debug, Clone, Default)]
pub struct ProfilingFlags {
    /// Enable native stack unwinding (hybrid Python + C stacks).
    pub native: bool,
    /// Profile as native-only (skip Python detection entirely).
    pub native_only: bool,
    /// Show Python runtime frames (libpython internals) in native/native-only mode.
    pub show_python_runtime: bool,
    /// Exclude GC frames from output.
    pub no_gc: bool,
    /// Enable blocking mode (suspend target during sampling).
    pub blocking: bool,
}

impl ProfileMode {
    pub fn to_profiling_mode(&self) -> chronon::ProfilingMode {
        match self {
            ProfileMode::Wall => chronon::ProfilingMode::Wall,
            ProfileMode::Cpu => chronon::ProfilingMode::Cpu,
            ProfileMode::Gil => chronon::ProfilingMode::Gil,
            ProfileMode::All => chronon::ProfilingMode::All,
            ProfileMode::Exception => chronon::ProfilingMode::Exception,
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
