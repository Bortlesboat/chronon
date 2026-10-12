//! Value enums shared across CLI subcommand definitions.
//!
//! Most of these are clap `ValueEnum` types that show up as `--foo` choices
//! in `--help`; their `impl` blocks provide the conversions used by the
//! runtime side of each command.

use clap::ValueEnum;

#[derive(Clone, Copy, Debug, PartialEq, ValueEnum)]
/// Thread-selection and status mode requested by the CLI.
pub(crate) enum ProfileMode {
    /// All threads, no CPU status check (fastest)
    Wall,
    /// Only threads on CPU
    Cpu,
    /// Only threads holding GIL
    Gil,
    /// All threads with full status
    All,
    /// Only threads with active exceptions (requires Python 3.15)
    Exception,
}

impl ProfileMode {
    pub(super) fn to_profiling_mode(self) -> chronon::ProfilingMode {
        match self {
            ProfileMode::Wall => chronon::ProfilingMode::Wall,
            ProfileMode::Cpu => chronon::ProfilingMode::Cpu,
            ProfileMode::Gil => chronon::ProfilingMode::Gil,
            ProfileMode::All => chronon::ProfilingMode::All,
            ProfileMode::Exception => chronon::ProfilingMode::Exception,
        }
    }

    /// Returns true if this mode requires a Python process.
    ///
    /// GIL and Exception modes are Python-specific concepts that have no
    /// meaning for native-only profiling.
    pub(super) fn requires_python(self) -> bool {
        crate::profiler::run::startup::mode_requires_python(self.to_profiling_mode())
    }

    /// Returns the CLI name of this mode for use in error messages.
    #[inline]
    pub(crate) fn name(self) -> &'static str {
        crate::profiler::run::startup::mode_name(self.to_profiling_mode())
    }
}

impl From<chronon::ProfilingMode> for ProfileMode {
    fn from(mode: chronon::ProfilingMode) -> Self {
        match mode {
            chronon::ProfilingMode::Wall => Self::Wall,
            chronon::ProfilingMode::Cpu => Self::Cpu,
            chronon::ProfilingMode::Gil => Self::Gil,
            chronon::ProfilingMode::All => Self::All,
            chronon::ProfilingMode::Exception => Self::Exception,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, ValueEnum)]
/// Amount of interpreter state included with local values.
pub(crate) enum LocalsDisplayMode {
    /// Show user-facing local values and hide interpreter bookkeeping.
    Normal,
    /// Include interpreter bookkeeping attributes, still bounded by traversal limits.
    Verbose,
}

impl LocalsDisplayMode {
    #[must_use]
    pub(super) fn render_mode(self) -> chronon::LocalRenderMode {
        match self {
            Self::Normal => chronon::LocalRenderMode::Normal,
            Self::Verbose => chronon::LocalRenderMode::Verbose,
        }
    }

    #[must_use]
    pub(crate) fn cli_name(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Verbose => "verbose",
        }
    }
}

#[derive(Clone, ValueEnum)]
/// Shared-library discovery method for Linux core files.
pub(crate) enum CoreLibMethod {
    /// Try rendezvous first, fall back to `NT_FILE`
    Auto,
    /// Use rendezvous structure (`r_debug` via `DT_DEBUG`)
    Rendezvous,
    /// Use `NT_FILE` note
    NtFile,
}

#[derive(Clone, Copy, Debug, PartialEq, ValueEnum)]
/// Machine-readable or terminal-oriented statistics output.
pub(crate) enum StatsFormat {
    /// Human-readable text format
    Text,
    /// JSON
    Json,
}

pub(crate) use crate::profiler::collector::OutputFormat;

#[derive(Clone, Copy, ValueEnum)]
/// Local output formats accepted by profile replay.
pub(crate) enum ReplayOutputFormat {
    /// Flamegraph SVG output
    Flamegraph,
    /// Binary profile format (for post-processing)
    Binary,
    /// Firefox Profiler JSON format (<https://profiler.firefox.com/>)
    Gecko,
    /// Speedscope JSON format (<https://www.speedscope.app/>)
    Speedscope,
    /// Perfetto protobuf trace (<https://ui.perfetto.dev/>)
    Chrometrace,
    /// Collapsed/folded stack format (for FlameGraph tools)
    Stackcollapse,
    /// Gzip-compressed pprof protobuf.
    Pprof,
}

impl ReplayOutputFormat {
    #[must_use]
    pub(crate) fn as_output_format(self) -> OutputFormat {
        match self {
            Self::Flamegraph => OutputFormat::Flamegraph,
            Self::Binary => OutputFormat::Binary,
            Self::Gecko => OutputFormat::Gecko,
            Self::Speedscope => OutputFormat::Speedscope,
            Self::Chrometrace => OutputFormat::Chrometrace,
            Self::Stackcollapse => OutputFormat::Stackcollapse,
            Self::Pprof => OutputFormat::Pprof,
        }
    }
}
