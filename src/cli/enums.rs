//! Value enums shared across CLI subcommand definitions.
//!
//! Most of these are clap `ValueEnum` types that show up as `--foo` choices
//! in `--help`; their `impl` blocks provide the conversions used by the
//! runtime side of each command.

use clap::ValueEnum;

/// User-facing startup-probe technique for spawned targets.
///
/// `--native-only` overrides this and skips startup probing entirely.
#[derive(Clone, Copy, Debug, PartialEq, ValueEnum)]
pub(crate) enum StartupMethod {
    /// Trace exec transitions to attach at the earliest Python-ready point.
    TraceExec,
    /// Poll the target for Python readiness without intercepting exec.
    Poll,
}

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum ThreadMode {
    /// Profile all threads
    All,
    /// Profile only the main thread
    Main,
    /// Profile only the active Python thread (GIL holder)
    Active,
}

impl ThreadMode {
    #[must_use]
    pub(super) fn thread_selection(self) -> chronon::ThreadSelection {
        match self {
            ThreadMode::All => chronon::ThreadSelection::AllThreads,
            ThreadMode::Main => chronon::ThreadSelection::MainThread,
            ThreadMode::Active => chronon::ThreadSelection::OnlyActive,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, ValueEnum)]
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
pub(crate) enum CoreLibMethod {
    /// Try rendezvous first, fall back to `NT_FILE`
    Auto,
    /// Use rendezvous structure (`r_debug` via `DT_DEBUG`)
    Rendezvous,
    /// Use `NT_FILE` note
    NtFile,
}

#[derive(Clone, Copy, Debug, PartialEq, ValueEnum)]
pub(crate) enum StatsFormat {
    /// Human-readable text format
    Text,
    /// JSON
    Json,
}

#[derive(Clone, Copy, Debug, PartialEq, ValueEnum, Default)]
pub(crate) enum OutputFormat {
    /// Flamegraph SVG output
    #[default]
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
    /// Stream pprof windows to Grafana Pyroscope
    Pyroscope,
}

impl From<OutputFormat> for crate::profiler::collector::CollectorFormat {
    fn from(format: OutputFormat) -> Self {
        match format {
            OutputFormat::Flamegraph => Self::Flamegraph,
            OutputFormat::Binary => Self::Binary,
            OutputFormat::Gecko => Self::Gecko,
            OutputFormat::Speedscope => Self::Speedscope,
            OutputFormat::Chrometrace => Self::Chrometrace,
            OutputFormat::Stackcollapse => Self::Stackcollapse,
            OutputFormat::Pyroscope => Self::Pyroscope,
        }
    }
}

#[derive(Clone, Copy)]
struct FormatMeta {
    default_filename: &'static str,
    cli_name: &'static str,
    label: &'static str,
    viewer_url: Option<&'static str>,
    supports_merge: bool,
}

impl OutputFormat {
    fn meta(self) -> FormatMeta {
        match self {
            Self::Flamegraph => FormatMeta {
                default_filename: "profile.svg",
                cli_name: "flamegraph",
                label: "flamegraph SVG",
                viewer_url: None,
                supports_merge: false,
            },
            Self::Binary => FormatMeta {
                default_filename: "profile.bin",
                cli_name: "binary",
                label: "binary profile",
                viewer_url: None,
                supports_merge: true,
            },
            Self::Gecko => FormatMeta {
                default_filename: "profile.gecko.json",
                cli_name: "gecko",
                label: "Firefox Profiler JSON",
                viewer_url: Some("https://profiler.firefox.com/"),
                supports_merge: true,
            },
            Self::Speedscope => FormatMeta {
                default_filename: "profile.speedscope.json",
                cli_name: "speedscope",
                label: "speedscope JSON",
                viewer_url: Some("https://www.speedscope.app/"),
                supports_merge: true,
            },
            Self::Chrometrace => FormatMeta {
                default_filename: "profile.chrometrace.json",
                cli_name: "chrometrace",
                label: "Perfetto protobuf trace",
                viewer_url: Some("https://ui.perfetto.dev/"),
                supports_merge: true,
            },
            Self::Stackcollapse => FormatMeta {
                default_filename: "profile.folded",
                cli_name: "stackcollapse",
                label: "collapsed stacks",
                viewer_url: None,
                supports_merge: false,
            },
            Self::Pyroscope => FormatMeta {
                default_filename: "pyroscope",
                cli_name: "pyroscope",
                label: "Pyroscope remote stream",
                viewer_url: None,
                supports_merge: false,
            },
        }
    }

    /// Returns the default output filename for this format.
    pub(crate) fn default_filename(self) -> &'static str {
        self.meta().default_filename
    }

    /// Returns the CLI value name used with `--format`.
    pub(crate) fn cli_name(self) -> &'static str {
        self.meta().cli_name
    }

    /// Returns a human-readable description of the format.
    pub(super) fn label(self) -> &'static str {
        self.meta().label
    }

    /// Returns the URL of an interactive viewer for this format, if any.
    #[must_use]
    pub(super) fn viewer_url(self) -> Option<&'static str> {
        self.meta().viewer_url
    }

    /// Whether this format can be produced by replaying a merged bundle.
    #[must_use]
    pub(super) fn supports_merge(self) -> bool {
        self.meta().supports_merge
    }

    #[must_use]
    pub(super) fn writes_local_file(self) -> bool {
        !matches!(self, Self::Pyroscope)
    }

    /// The first requested format that writes a local file, falling back to the
    /// first format when every requested format streams remotely.
    ///
    /// Panics if `formats` is empty; callers always pass a non-empty list.
    #[must_use]
    pub(super) fn primary(formats: &[OutputFormat]) -> OutputFormat {
        formats
            .iter()
            .copied()
            .find(|format| format.writes_local_file())
            .unwrap_or(formats[0])
    }
}

#[derive(Clone, Copy, ValueEnum)]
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
        }
    }
}
