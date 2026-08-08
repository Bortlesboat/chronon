//! Command-line parser definitions and shared CLI helpers.
//!
//! This module defines the `chronon` CLI surface: subcommands, shared profiling
//! arguments, output-format parsing, and help styling.

mod args;
mod collector_factory;
pub(crate) mod commands;
mod config;
pub(crate) mod duration;
mod enums;
pub(crate) mod formatter;
mod labels;
pub(crate) mod merge_bundle;
mod native_unwinder;
mod opcode_names;
pub(crate) mod output;
pub(crate) mod source;
pub(crate) mod stats_output;
#[cfg(target_os = "linux")]
mod syscall;
pub(crate) mod unwinder;

pub(crate) use args::{DumpArgs, ReplayArgs, RunArgs};
pub(crate) use config::{CaptureOptions, PythonVersion};
pub(crate) use enums::{
    CoreLibMethod, OutputFormat, ProfileMode, ReplayOutputFormat, StartupMethod, StatsFormat,
    ThreadMode,
};
pub(crate) use labels::{LabelFromEnv, ProfileLabel};

use std::num::NonZeroUsize;

use clap::builder::styling::{AnsiColor, Effects, Styles};
use clap::{Parser, Subcommand};

use args::BenchmarkArgs;

#[derive(Debug, thiserror::Error)]
enum IntegerArgumentError {
    #[error("invalid integer '{value}': {source}")]
    Parse {
        value: String,
        #[source]
        source: std::num::ParseIntError,
    },
    #[error("value must be at least 1")]
    Zero,
    #[error("value must be at most {maximum}")]
    AboveMaximum { maximum: usize },
    #[error(transparent)]
    NativeStackSize(#[from] chronon::NativeStackSizeError),
}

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

fn parse_nonzero_usize(value: &str) -> Result<NonZeroUsize, IntegerArgumentError> {
    let parsed: usize = value
        .parse()
        .map_err(|source| IntegerArgumentError::Parse {
            value: value.to_string(),
            source,
        })?;
    NonZeroUsize::new(parsed).ok_or(IntegerArgumentError::Zero)
}

fn parse_positive_usize(value: &str) -> Result<usize, IntegerArgumentError> {
    Ok(parse_nonzero_usize(value)?.get())
}

fn parse_positive_i32(value: &str) -> Result<i32, IntegerArgumentError> {
    let parsed: i32 = value
        .parse()
        .map_err(|source| IntegerArgumentError::Parse {
            value: value.to_string(),
            source,
        })?;
    if parsed < 1 {
        return Err(IntegerArgumentError::Zero);
    }
    Ok(parsed)
}

const DEFAULT_DUMP_SOURCE_CONTEXT: usize = 0;
const MAX_DUMP_SOURCE_CONTEXT: usize = 10;

fn parse_dump_source_context(value: &str) -> Result<usize, IntegerArgumentError> {
    let parsed: usize = value
        .parse()
        .map_err(|source| IntegerArgumentError::Parse {
            value: value.to_string(),
            source,
        })?;
    if parsed > MAX_DUMP_SOURCE_CONTEXT {
        return Err(IntegerArgumentError::AboveMaximum {
            maximum: MAX_DUMP_SOURCE_CONTEXT,
        });
    }
    Ok(parsed)
}

fn parse_stack_size(value: &str) -> Result<chronon::NativeStackSize, IntegerArgumentError> {
    let parsed = value
        .parse::<usize>()
        .map_err(|source| IntegerArgumentError::Parse {
            value: value.to_string(),
            source,
        })?;
    chronon::NativeStackSize::try_from(parsed).map_err(IntegerArgumentError::from)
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
pub(crate) struct Cli {
    #[command(subcommand)]
    pub(crate) command: Commands,
}

#[derive(Subcommand)]
pub(crate) enum Commands {
    /// Profile a process and generate one of Chronon's output formats
    ///
    /// Either attach to a running process with --pid, or run a new process:
    ///   chronon run --pid 1234                    # Attach to PID
    ///   chronon run -- python3 script.py          # Run a Python script
    ///   chronon run -- python3 -m mymodule        # Run a Python module
    ///   chronon run -- /usr/bin/myapp arg1 arg2   # Run any native binary
    #[command(
        verbatim_doc_comment,
        after_help = "\
Examples:
  chronon run --pid 1234 -o out.svg       Attach and write flamegraph
  chronon run -d 30 -- python3 app.py     Profile for 30 seconds
  chronon run -r 10k --native -- ./app    10kHz hybrid profiling
  chronon run --opcodes -f stackcollapse -- python3 app.py
  chronon run -f gecko -- python3 app.py  Firefox Profiler format
  chronon run -f flamegraph -f pyroscope -- python3 app.py
                                              Write SVG and stream to Pyroscope
  chronon run --subprocesses -- gunicorn  Track child workers"
    )]
    Run(RunArgs),

    /// One-shot stack dump with source context
    #[command(after_help = "\
Examples:
  chronon dump 1234                       Dump all threads (PID can be positional)
  chronon dump --pid 1234                 Dump all threads
  chronon dump --pid 1234 --locals        Dump frame locals, arguments, and module globals
  chronon dump --pid 1234 --source-context 4
                                         Show wider source context
  chronon dump --pid 1234 --opcodes       Show Python bytecode opcodes
  chronon dump --native --pid 1234        Include native frames
  chronon dump --native --native-all-threads --pid 1234
                                         Include native-only OS threads too
  chronon dump --native-only --pid 1234   Native-only stack dump (samply-style)
  chronon dump --pid 1234 --subprocesses  Dump the process and its children
  chronon dump --core core.1234           Analyze a Linux core file
  chronon dump --core core --no-source    Frames only, no source")]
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
        after_help = "\
Examples:
  chronon benchmark 1234                  Benchmark for 10s (default)
  chronon benchmark 1234 -d 60            Benchmark for 60 seconds
  chronon benchmark 1234 --native         Benchmark with native unwinding
  chronon benchmark 1234 --show-stats     Show detailed error breakdown"
    )]
    Benchmark(BenchmarkArgs),
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;

    use chronon::ThreadSelection;
    use clap::{error::ErrorKind, Parser, ValueEnum};

    use super::commands::dump::DumpTarget;
    use super::commands::run::{BundleConfig, RunTarget};
    use super::enums::LocalsDisplayMode;
    use super::{
        CaptureOptions, Cli, Commands, OutputFormat, ProfileMode, StartupMethod, StatsFormat,
    };

    #[test]
    fn native_only_marks_native_unwinding_enabled() {
        let mut capture = CaptureOptions::default();
        capture.enable_native_only();
        let config = capture.to_unwinder_config(chronon::ProfilingMode::Wall);

        assert!(config.native.enabled);
    }

    #[test]
    fn native_runtime_prefilter_follows_hybrid_display_flag() {
        let mut capture = CaptureOptions::default();
        capture.enable_native();
        let hidden = capture.to_unwinder_config(chronon::ProfilingMode::Wall);
        assert!(hidden.native.hide_python_runtime);

        capture.unwinder_mut().native.hide_python_runtime = false;
        let shown = capture.to_unwinder_config(chronon::ProfilingMode::Wall);
        assert!(!shown.native.hide_python_runtime);

        capture.enable_native_only();
        let native_only = capture.to_unwinder_config(chronon::ProfilingMode::Wall);
        assert!(!native_only.native.hide_python_runtime);
    }

    #[test]
    fn native_tuning_maps_to_native_unwind_config() {
        let mut capture = CaptureOptions::default();
        capture.enable_native();
        capture.set_native_stack_size(65_536);
        capture.set_native_max_frames(2_048);
        let config = capture.to_unwinder_config(chronon::ProfilingMode::Wall);

        assert_eq!(config.native.stack_size.get().get(), 65_536);
        assert_eq!(config.native.max_frames.get(), 2_048);
    }

    #[test]
    fn capture_mode_selects_threads() {
        let cases = [
            (ProfileMode::Gil, ThreadSelection::OnlyActive),
            (ProfileMode::Wall, ThreadSelection::AllThreads),
            (ProfileMode::Cpu, ThreadSelection::AllThreads),
            (ProfileMode::All, ThreadSelection::AllThreads),
            (ProfileMode::Exception, ThreadSelection::AllThreads),
        ];
        let mut capture = CaptureOptions::default();
        for (mode, expected) in cases {
            capture.set_mode(mode);
            assert_eq!(capture.thread_selection(), expected);
        }
    }

    #[test]
    fn append_run_flags_propagates_native_tuning() {
        let mut capture = CaptureOptions::default();
        capture.enable_native();
        capture.set_native_stack_size(32_768);
        capture.set_native_max_frames(4_096);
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
        let mut capture = CaptureOptions::default();
        capture.unwinder_mut().python.frame_cache = None;
        let mut cmd = std::process::Command::new("chronon");

        capture.append_run_flags(&mut cmd);

        let args: Vec<_> = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();

        assert!(args.iter().any(|arg| arg == "--no-cache"));
    }

    #[test]
    fn append_run_flags_does_not_emit_mode_for_perf() {
        let mut capture = CaptureOptions::default();
        capture.enable_perf(false);
        let mut cmd = std::process::Command::new("chronon");

        capture.append_run_flags(&mut cmd);

        let args: Vec<_> = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();

        assert!(args.iter().any(|arg| arg == "--perf"));
        assert!(args.windows(2).any(|pair| pair == ["--kernel", "false"]));
        assert!(!args.iter().any(|arg| arg == "--mode"));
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
        let config = args.resolve().config;

        assert_eq!(
            config
                .opts
                .capture
                .native_stack_size()
                .map(|size| size.get().get()),
            Some(65_536)
        );
        assert_eq!(
            config
                .opts
                .capture
                .native_max_frames()
                .map(NonZeroUsize::get),
            Some(4_096)
        );
        assert!(config.opts.capture.native_only());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn run_cli_accepts_perf_options() {
        let cli = Cli::try_parse_from([
            "chronon",
            "run",
            "--pid",
            "1234",
            "--perf",
            "--kernel",
            "false",
            "--native-stack-size",
            "32768",
            "--show-python-runtime",
            "--subprocesses",
        ])
        .expect("run CLI should accept perf options");

        let Commands::Run(args) = cli.command else {
            panic!("expected run command");
        };
        let config = args.resolve().config;

        assert!(config.opts.capture.perf());
        assert!(!config.opts.capture.kernel());
        assert_eq!(
            config
                .opts
                .capture
                .native_stack_size()
                .map(|value| value.get().get()),
            Some(32_768)
        );
        assert!(config.opts.capture.show_python_runtime());
        assert!(config.subprocesses);
    }

    #[test]
    fn run_cli_accepts_advanced_output_stats_and_merge_options() {
        let cli = Cli::try_parse_from([
            "chronon",
            "run",
            "--pid",
            "1234",
            "--format",
            "gecko",
            "--binary-compression",
            "false",
            "--gecko-skip-idle",
            "--full-filenames",
            "--show-stats",
            "--stats-format",
            "json",
            "--subprocesses",
            "--merge",
            "--merge-downsample",
            "3",
            "--poll-interval",
            "250ms",
        ])
        .expect("run CLI should accept advanced output, stats, and merge options");

        let Commands::Run(args) = cli.command else {
            panic!("expected run command");
        };
        let config = args.resolve().config;

        assert_eq!(config.formats, vec![OutputFormat::Gecko]);
        assert_eq!(config.opts.binary_compression, Some(false));
        assert!(config.opts.gecko_skip_idle);
        assert!(config.opts.full_filenames);
        assert_eq!(config.stats_format, Some(StatsFormat::Json));
        assert!(config.subprocesses);
        assert_eq!(config.poll_interval, std::time::Duration::from_millis(250));

        let bundle = config.bundle.expect("merge should create a bundle config");
        let BundleConfig::MergeRoot {
            downsample_stride, ..
        } = bundle
        else {
            panic!("expected merge-root bundle");
        };
        assert_eq!(downsample_stride.map(std::num::NonZeroUsize::get), Some(3));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn run_cli_rejects_perf_conflicting_flags() {
        let cases: &[&[&str]] = &[
            &["--native"],
            &["--native-only"],
            &["--native-all-threads"],
            &["--blocking"],
            &["--no-gc"],
            &["--no-cache"],
            &["--opcodes"],
            &["--native-max-frames", "16"],
            &["--syscalls"],
            &["--show-importlib"],
            &["--startup-method", "poll"],
            &["--startup-timeout", "1s"],
            &["--mode", "wall"],
            &["--control", "fifo:/tmp/chronon-test"],
            &["--subprocesses", "--merge"],
            &["--subprocesses", "--merge", "--merge-downsample", "2"],
            &["--poll-interval", "10ms"],
        ];

        for case in cases {
            let mut args = vec!["chronon", "run", "--perf"];
            args.extend_from_slice(case);
            args.extend_from_slice(&["--", "python"]);

            let Err(err) = Cli::try_parse_from(args) else {
                panic!("run CLI should reject --perf with {case:?}");
            };
            assert_eq!(err.kind(), ErrorKind::ArgumentConflict);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn run_cli_rejects_kernel_without_perf() {
        let err =
            match Cli::try_parse_from(["chronon", "run", "--pid", "1234", "--kernel", "false"]) {
                Ok(_) => panic!("run CLI should reject --kernel without --perf"),
                Err(err) => err,
            };

        assert_eq!(err.kind(), ErrorKind::MissingRequiredArgument);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn run_cli_rejects_empty_rate() {
        let err = match Cli::try_parse_from([
            "chronon", "run", "--perf", "--rate", "", "--pid", "1234",
        ]) {
            Ok(_) => panic!("run CLI should reject empty rate"),
            Err(err) => err,
        };

        assert!(err.to_string().contains("Sample rate cannot be empty"));
    }

    #[test]
    fn run_cli_rejects_negative_pid() {
        for args in [
            &["chronon", "run", "--pid=-1"][..],
            &["chronon", "run", "--pid", "-1"][..],
        ] {
            let err = match Cli::try_parse_from(args) {
                Ok(_) => panic!("run CLI should reject negative pid"),
                Err(err) => err,
            };

            assert!(err.to_string().contains("value must be at least 1"));
        }
    }

    #[test]
    fn dump_cli_rejects_negative_pid() {
        for args in [
            &["chronon", "dump", "--pid=-1"][..],
            &["chronon", "dump", "--pid", "-1"][..],
            &["chronon", "dump", "-1"][..],
        ] {
            let err = match Cli::try_parse_from(args) {
                Ok(_) => panic!("dump CLI should reject negative pid"),
                Err(err) => err,
            };

            assert!(err.to_string().contains("value must be at least 1"));
        }
    }

    #[test]
    fn benchmark_cli_rejects_negative_pid() {
        let err = match Cli::try_parse_from(["chronon", "benchmark", "-1"]) {
            Ok(_) => panic!("benchmark CLI should reject negative pid"),
            Err(err) => err,
        };

        assert!(err.to_string().contains("value must be at least 1"));
    }

    #[test]
    fn run_cli_quiet_disables_show_stats_in_parts() {
        let cli =
            Cli::try_parse_from(["chronon", "run", "--pid", "1234", "--show-stats", "--quiet"])
                .expect("run CLI should accept --quiet with --show-stats");

        let Commands::Run(args) = cli.command else {
            panic!("expected run command");
        };
        let config = args.resolve().config;

        assert!(config.quiet);
        assert!(config.stats_format.is_none());
        assert!(
            !config
                .unwinder_config(chronon::ProfilingMode::Wall)
                .collect_stats
        );
    }

    #[test]
    fn run_cli_show_stats_enables_collection() {
        let cli = Cli::try_parse_from(["chronon", "run", "--pid", "1234", "--show-stats"])
            .expect("run CLI should accept --show-stats");

        let Commands::Run(args) = cli.command else {
            panic!("expected run command");
        };
        let config = args.resolve().config;

        assert!(config.stats_format.is_some());
        assert!(
            config
                .unwinder_config(chronon::ProfilingMode::Wall)
                .collect_stats
        );
    }

    #[test]
    fn run_cli_accepts_repeated_formats_for_local_output_and_pyroscope() {
        for formats in [["pyroscope", "flamegraph"], ["flamegraph", "pyroscope"]] {
            let cli = Cli::try_parse_from([
                "chronon", "run", "--pid", "1234", "--format", formats[0], "--format", formats[1],
            ])
            .expect("run CLI should accept repeated output formats");

            let Commands::Run(args) = cli.command else {
                panic!("expected run command");
            };
            let config = args.resolve().config;

            assert_eq!(config.formats.len(), 2);
            assert!(config.has_format(OutputFormat::Flamegraph));
            assert!(config.has_format(OutputFormat::Pyroscope));
            assert_eq!(config.output, "profile.svg");
        }
    }

    #[test]
    fn explicit_format_replaces_the_default_format() {
        let cli = Cli::try_parse_from(["chronon", "run", "--pid", "1234", "--format", "pyroscope"])
            .expect("run CLI should accept Pyroscope output");

        let Commands::Run(args) = cli.command else {
            panic!("expected run command");
        };
        let config = args.resolve().config;

        assert_eq!(config.formats, vec![OutputFormat::Pyroscope]);
        assert_eq!(config.output, "pyroscope");
    }

    #[test]
    fn run_cli_accepts_no_cache() {
        let cli = Cli::try_parse_from(["chronon", "run", "--pid", "1234", "--no-cache"])
            .expect("run CLI should accept --no-cache");

        let Commands::Run(args) = cli.command else {
            panic!("expected run command");
        };
        let config = args.resolve().config;

        assert!(!config.opts.capture.cache_frames());
        assert!(!config
            .opts
            .capture
            .to_unwinder_config(chronon::ProfilingMode::Wall)
            .python
            .frame_cache
            .is_some());
    }

    #[test]
    fn python_only_flags_reject_native_only_mode() {
        for flag in ["--no-gc", "--no-cache", "--show-importlib", "--opcodes"] {
            let error =
                Cli::try_parse_from(["chronon", "run", "--pid", "1234", "--native-only", flag])
                    .err()
                    .unwrap_or_else(|| panic!("{flag} should reject --native-only"));
            assert_eq!(error.kind(), ErrorKind::ArgumentConflict, "{flag}");
        }
    }

    #[test]
    fn dump_python_only_flags_reject_native_only_mode() {
        for flag in [
            "--no-gc",
            "--no-cache",
            "--show-importlib",
            "--opcodes",
            "--locals",
        ] {
            let error =
                Cli::try_parse_from(["chronon", "dump", "--pid", "1234", "--native-only", flag])
                    .err()
                    .unwrap_or_else(|| panic!("{flag} should reject --native-only"));
            assert_eq!(error.kind(), ErrorKind::ArgumentConflict, "{flag}");
        }
    }

    #[test]
    fn show_python_runtime_requires_hybrid_native_mode() {
        let error =
            Cli::try_parse_from(["chronon", "run", "--pid", "1234", "--show-python-runtime"])
                .err()
                .unwrap_or_else(|| panic!("--show-python-runtime should require --native"));
        assert_eq!(error.kind(), ErrorKind::MissingRequiredArgument);
    }

    #[test]
    fn format_specific_run_options_reject_other_formats() {
        let cli = Cli::try_parse_from([
            "chronon",
            "run",
            "--pid",
            "1234",
            "--format",
            "flamegraph",
            "--binary-compression",
            "false",
        ])
        .unwrap_or_else(|error| panic!("CLI parsing failed: {error}"));
        let Commands::Run(args) = cli.command else {
            panic!("expected run command");
        };
        assert!(args.resolve().config.validate_format_options().is_err());

        let cli = Cli::try_parse_from([
            "chronon",
            "run",
            "--pid",
            "1234",
            "--format",
            "speedscope",
            "--gecko-skip-idle",
        ])
        .unwrap_or_else(|error| panic!("CLI parsing failed: {error}"));
        let Commands::Run(args) = cli.command else {
            panic!("expected run command");
        };
        assert!(args.resolve().config.validate_format_options().is_err());
    }

    #[test]
    fn format_specific_run_options_accept_their_formats() {
        let cli = Cli::try_parse_from([
            "chronon",
            "run",
            "--pid",
            "1234",
            "--format",
            "binary",
            "--binary-compression",
            "false",
        ])
        .unwrap_or_else(|error| panic!("CLI parsing failed: {error}"));
        let Commands::Run(args) = cli.command else {
            panic!("expected run command");
        };
        assert!(args.resolve().config.validate_format_options().is_ok());

        let cli = Cli::try_parse_from([
            "chronon",
            "run",
            "--pid",
            "1234",
            "--format",
            "gecko",
            "--gecko-skip-idle",
        ])
        .unwrap_or_else(|error| panic!("CLI parsing failed: {error}"));
        let Commands::Run(args) = cli.command else {
            panic!("expected run command");
        };
        assert!(args.resolve().config.validate_format_options().is_ok());
    }

    #[test]
    fn run_cli_preserves_command_target_validation() {
        let cli = Cli::try_parse_from(["chronon", "run"])
            .expect("run target validation should preserve the command diagnostic");
        let Commands::Run(args) = cli.command else {
            panic!("expected run command");
        };
        assert!(matches!(args.resolve().target, RunTarget::Missing));

        let cli = Cli::try_parse_from(["chronon", "run", "--pid", "1234", "--", "python"])
            .expect("conflicting run targets should preserve the command diagnostic");
        let Commands::Run(args) = cli.command else {
            panic!("expected run command");
        };
        assert!(matches!(args.resolve().target, RunTarget::Conflicting));
    }

    #[test]
    fn run_cli_rejects_unknown_flag_before_command_separator() {
        // Regression: `allow_hyphen_values = true` used to slurp unknown flags
        // into the command vector, so `chronon run --bogus -- python` would try
        // to exec `--bogus` instead of erroring.
        let err = match Cli::try_parse_from([
            "chronon",
            "run",
            "--bogus",
            "--native",
            "--",
            "python",
            "-c",
            "import sys; sys.exit(42)",
        ]) {
            Ok(_) => panic!("run CLI should reject unknown flags appearing before `--`"),
            Err(err) => err,
        };

        assert_eq!(err.kind(), ErrorKind::UnknownArgument);
        assert!(err.to_string().contains("--bogus"));
    }

    #[test]
    fn run_cli_passes_command_flags_after_separator() {
        // With `--`, every following token (including ones that look like
        // flags) must reach the spawned command verbatim.
        let cli = Cli::try_parse_from([
            "chronon",
            "run",
            "--native",
            "--",
            "python",
            "-c",
            "import sys; sys.exit(42)",
        ])
        .expect("run CLI should pass everything after `--` through to the command");

        let Commands::Run(args) = cli.command else {
            panic!("expected run command");
        };
        let RunTarget::Spawn(command) = args.resolve().target else {
            panic!("expected spawn target");
        };
        assert_eq!(
            command,
            vec![
                "python".to_string(),
                "-c".to_string(),
                "import sys; sys.exit(42)".to_string(),
            ],
        );
    }

    #[test]
    fn run_cli_collects_hyphen_args_after_first_positional() {
        // No explicit `--`: once a non-flag positional starts the trailing
        // var-arg, subsequent hyphen tokens belong to the command.
        let cli =
            Cli::try_parse_from(["chronon", "run", "python", "-c", "import sys; sys.exit(42)"])
                .expect("run CLI should treat hyphen args after the first positional as command");

        let Commands::Run(args) = cli.command else {
            panic!("expected run command");
        };
        let RunTarget::Spawn(command) = args.resolve().target else {
            panic!("expected spawn target");
        };
        assert_eq!(
            command,
            vec![
                "python".to_string(),
                "-c".to_string(),
                "import sys; sys.exit(42)".to_string(),
            ],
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
        let config = args.resolve().config;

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
        let opts = args.resolve().options;

        assert_eq!(
            opts.capture
                .native_stack_size()
                .map(|size| size.get().get()),
            Some(131_072)
        );
        assert_eq!(
            opts.capture.native_max_frames().map(NonZeroUsize::get),
            Some(2_048)
        );
        assert!(opts.capture.native());
    }

    #[test]
    fn dump_cli_accepts_no_cache() {
        let cli = Cli::try_parse_from(["chronon", "dump", "--pid", "1234", "--no-cache"])
            .expect("dump CLI should accept --no-cache");

        let Commands::Dump(args) = cli.command else {
            panic!("expected dump command");
        };
        let opts = args.resolve().options;

        assert!(!opts.capture.cache_frames());
        assert!(!opts
            .capture
            .to_unwinder_config(chronon::ProfilingMode::All)
            .python
            .frame_cache
            .is_some());
    }

    #[test]
    fn dump_cli_accepts_locals_modes() {
        // GIVEN
        let cases = [
            (
                ["chronon", "dump", "--pid", "1234", "--locals"],
                LocalsDisplayMode::Normal,
                chronon::LocalRenderMode::Normal,
            ),
            (
                ["chronon", "dump", "--pid", "1234", "--locals=verbose"],
                LocalsDisplayMode::Verbose,
                chronon::LocalRenderMode::Verbose,
            ),
            (
                ["chronon", "dump", "--pid", "1234", "--locals=normal"],
                LocalsDisplayMode::Normal,
                chronon::LocalRenderMode::Normal,
            ),
        ];

        // WHEN / THEN
        for (args, expected_cli_mode, expected_render_mode) in cases {
            let cli = Cli::try_parse_from(args).expect("dump CLI should accept locals mode");

            let Commands::Dump(args) = cli.command else {
                panic!("expected dump command");
            };
            assert_eq!(args.locals, Some(expected_cli_mode));

            let opts = args.resolve().options;
            assert!(opts.capture.locals_mode().is_some());
            assert_eq!(opts.capture.locals_mode(), Some(expected_render_mode));
            assert_eq!(
                opts.capture
                    .to_unwinder_config(chronon::ProfilingMode::All)
                    .python
                    .locals,
                Some(expected_render_mode)
            );
        }

        for mode in [LocalsDisplayMode::Normal, LocalsDisplayMode::Verbose] {
            assert_eq!(
                mode.to_possible_value()
                    .expect("locals mode has a clap value")
                    .get_name(),
                mode.cli_name()
            );
        }
    }

    #[test]
    fn dump_cli_defaults_locals_to_disabled() {
        // GIVEN
        let args = ["chronon", "dump", "--pid", "1234"];

        // WHEN
        let cli = Cli::try_parse_from(args).expect("dump CLI should accept dump without locals");

        // THEN
        let Commands::Dump(args) = cli.command else {
            panic!("expected dump command");
        };
        assert_eq!(args.locals, None);

        let opts = args.resolve().options;
        let unwinder_config = opts.capture.to_unwinder_config(chronon::ProfilingMode::All);
        assert_eq!(unwinder_config.python.locals, None);
    }

    #[test]
    fn dump_cli_rejects_invalid_locals_modes() {
        // GIVEN
        let invalid_value_cases = [
            ["chronon", "dump", "--pid", "1234", "--locals=everything"],
            ["chronon", "dump", "--pid", "1234", "--locals=normalish"],
        ];
        let unsupported_explicit_args = ["chronon", "dump", "--pid", "1234", "--locals", "verbose"];

        // WHEN / THEN
        for args in invalid_value_cases {
            let Err(err) = Cli::try_parse_from(args) else {
                panic!("invalid locals mode should fail");
            };
            assert_eq!(err.kind(), ErrorKind::InvalidValue);
        }

        assert!(
            Cli::try_parse_from(unsupported_explicit_args).is_err(),
            "--locals should require --locals=MODE for explicit modes"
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
        let opts = args.resolve().options;

        assert!(opts.capture.native());
        assert!(opts.capture.native_all_threads());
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
        let opts = args.resolve().options;

        assert!(opts.capture.native_only());
        assert!(opts.capture.native_all_threads());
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

    #[cfg(target_os = "linux")]
    #[test]
    fn dump_cli_rejects_syscalls_for_core_file() {
        // GIVEN
        let argv = ["chronon", "dump", "--core", "core.1234", "--syscalls"];

        // WHEN
        let err = match Cli::try_parse_from(argv) {
            Ok(_) => panic!("--syscalls should require a live process"),
            Err(err) => err,
        };

        // THEN
        assert_eq!(err.kind(), ErrorKind::ArgumentConflict);
        assert_eq!(
            err.to_string().lines().next(),
            Some("error: the argument '--core <CORE>' cannot be used with '--syscalls'")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn run_cli_rejects_syscalls_with_gecko_idle_filter() {
        // GIVEN
        let argv = [
            "chronon",
            "run",
            "--pid",
            "1234",
            "--syscalls",
            "--gecko-skip-idle",
        ];

        // WHEN
        let err = match Cli::try_parse_from(argv) {
            Ok(_) => panic!("idle filtering would discard blocked syscall samples"),
            Err(err) => err,
        };

        // THEN
        assert_eq!(err.kind(), ErrorKind::ArgumentConflict);
        assert_eq!(
            err.to_string().lines().next(),
            Some("error: the argument '--syscalls' cannot be used with '--gecko-skip-idle'")
        );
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
        assert!(err
            .to_string()
            .contains("native stack size must be greater than zero"));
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
        assert!(err
            .to_string()
            .contains("native stack size must be at most 16777216 bytes"));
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
    fn dump_cli_accepts_subprocesses() {
        let cli = Cli::try_parse_from(["chronon", "dump", "--pid", "1234", "--subprocesses"])
            .expect("dump CLI should accept --subprocesses");

        let Commands::Dump(args) = cli.command else {
            panic!("expected dump command");
        };
        let opts = args.resolve().options;

        assert!(opts.subprocesses);
    }

    #[test]
    fn dump_cli_preserves_command_target_validation() {
        let cli = Cli::try_parse_from(["chronon", "dump"])
            .expect("dump target validation should preserve the command diagnostic");
        let Commands::Dump(args) = cli.command else {
            panic!("expected dump command");
        };
        assert!(matches!(args.resolve().target, DumpTarget::Missing));
    }

    #[test]
    fn dump_cli_accepts_positional_pid() {
        // GIVEN a bare PID with no --pid/--core flag
        let cli = Cli::try_parse_from(["chronon", "dump", "1234"])
            .expect("dump CLI should accept a positional PID");

        // WHEN the args are lowered
        let Commands::Dump(args) = cli.command else {
            panic!("expected dump command");
        };
        let target = args.resolve().target;

        // THEN the positional PID resolves to the dump target
        assert!(matches!(target, DumpTarget::Pid(1234)));
    }

    #[test]
    fn dump_cli_rejects_positional_pid_with_other_target() {
        let conflicting = [
            ["chronon", "dump", "1234", "--pid", "5678"],
            ["chronon", "dump", "1234", "--core", "core.1234"],
        ];

        for args in conflicting {
            let Err(err) = Cli::try_parse_from(args) else {
                panic!("dump CLI should reject a positional PID alongside {args:?}");
            };
            assert_eq!(err.kind(), ErrorKind::ArgumentConflict);
        }
    }

    #[test]
    fn dump_cli_accepts_subprocesses_with_positional_pid() {
        let cli = Cli::try_parse_from(["chronon", "dump", "1234", "--subprocesses"])
            .expect("dump CLI should accept --subprocesses with a positional PID");

        let Commands::Dump(args) = cli.command else {
            panic!("expected dump command");
        };
        let args = args.resolve();

        assert!(matches!(args.target, DumpTarget::Pid(1234)));
        assert!(args.options.subprocesses);
    }

    #[test]
    fn dump_cli_rejects_subprocesses_with_core() {
        let err =
            match Cli::try_parse_from(["chronon", "dump", "--core", "core.1234", "--subprocesses"])
            {
                Ok(_) => panic!("dump CLI should reject --subprocesses with --core"),
                Err(err) => err,
            };

        assert_eq!(err.kind(), ErrorKind::ArgumentConflict);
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
