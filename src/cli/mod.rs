//! Command-line parser definitions and shared CLI helpers.
//!
//! This module defines the `chronon` CLI surface: subcommands, shared profiling
//! arguments, output-format parsing, and help styling.

mod args;
pub(crate) mod child_command;
pub(crate) mod commands;
mod config;
pub(crate) mod control_transport;
pub(crate) mod duration;
mod enums;
pub(crate) mod error_messages;
pub(crate) mod formatter;
mod labels;
pub(crate) mod logging;
pub(crate) mod output;
pub(crate) mod source;
pub(crate) mod stats_output;
#[cfg(target_os = "linux")]
mod syscall;
pub(crate) mod telemetry;
pub(crate) mod unwinder;
pub(crate) mod value_render;

pub(crate) use crate::profiler::PythonVersion;
pub(crate) use args::{DumpArgs, ReplayArgs, RunArgs};
pub(crate) use config::CaptureOptions;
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
#[path = "tests.rs"]
mod tests;
