#![deny(unsafe_code)]
//! Chronon CLI.

mod cli;
mod control;
mod subprocess_tracker;
mod telemetry;

pub(crate) use chronon_formats::collectors::pyroscope;

#[global_allocator]
static GLOBAL_ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

use std::env;
use std::fmt as stdfmt;
use std::io;
use std::process::ExitCode;
use std::sync::OnceLock;
use std::time::Instant;

use clap::Parser;
use cli::output::CliDiagnostic;
use cli::{commands, Cli, Commands};
use tracing::{Event, Level, Metadata, Subscriber};
use tracing_error::ErrorLayer;
use tracing_subscriber::fmt::format::{FormatEvent, FormatFields, Writer};
use tracing_subscriber::fmt::{self as tracing_fmt, FmtContext};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::{prelude::*, EnvFilter, Registry};

#[derive(Debug, Clone, Copy, Default)]
struct ChrononLogFormatter;

static LOG_START: OnceLock<Instant> = OnceLock::new();

impl<S, N> FormatEvent<S, N> for ChrononLogFormatter
where
    S: Subscriber + for<'lookup> LookupSpan<'lookup>,
    N: for<'writer> FormatFields<'writer> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> stdfmt::Result {
        let meta = event.metadata();
        let ansi = writer.has_ansi_escapes();
        write_prefix(&mut writer, meta, ansi)?;
        ctx.format_fields(writer.by_ref(), event)?;
        writeln!(writer)
    }
}

fn write_prefix(writer: &mut Writer<'_>, meta: &Metadata<'_>, ansi: bool) -> stdfmt::Result {
    let start = LOG_START.get_or_init(Instant::now);
    let elapsed_secs = start.elapsed().as_secs_f64();
    write!(writer, "[{elapsed_secs:>7.3}s] ")?;
    write_styled(
        writer,
        meta.level().as_str(),
        level_style(meta.level()),
        ansi,
    )?;
    if let Some(category) = explicit_category(meta) {
        write_styled(writer, "/", "2", ansi)?;
        write_styled(writer, category, "1;36", ansi)?;
    }
    writer.write_char(' ')?;
    Ok(())
}

fn explicit_category<'a>(meta: &'a Metadata<'a>) -> Option<&'a str> {
    meta.target().strip_prefix("chronon::")
}

fn level_style(level: &Level) -> &'static str {
    match *level {
        Level::TRACE => "2",
        Level::DEBUG => "1;34",
        Level::INFO => "1;32",
        Level::WARN => "1;33",
        Level::ERROR => "1;31",
    }
}

fn write_styled(writer: &mut Writer<'_>, text: &str, style: &str, ansi: bool) -> stdfmt::Result {
    if ansi {
        write!(writer, "\x1b[{style}m{text}\x1b[0m")
    } else {
        writer.write_str(text)
    }
}

const DEFAULT_LOG_FILTER: &str = "warn";
fn load_log_filter() -> EnvFilter {
    match env::var("RUST_LOG") {
        Ok(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                EnvFilter::new(DEFAULT_LOG_FILTER)
            } else {
                EnvFilter::try_new(trimmed).unwrap_or_else(|e| {
                    eprintln!("Warning: invalid RUST_LOG filter ({e}), falling back to '{DEFAULT_LOG_FILTER}'");
                    EnvFilter::new(DEFAULT_LOG_FILTER)
                })
            }
        }
        Err(_) => EnvFilter::new(DEFAULT_LOG_FILTER),
    }
}

/// Initialize the tracing/logging subscriber.
fn init_tracing() -> Result<(), String> {
    LOG_START.get_or_init(Instant::now);

    let fmt_filter = load_log_filter();

    let fmt_layer = tracing_fmt::layer()
        .with_writer(std::io::stderr)
        .event_format(ChrononLogFormatter)
        .with_filter(fmt_filter);

    let subscriber = Registry::default()
        .with(fmt_layer)
        .with(ErrorLayer::default());
    tracing::subscriber::set_global_default(subscriber)
        .map_err(|e| format!("Failed to set global tracing subscriber: {e}"))?;
    Ok(())
}

fn dispatch_command(command: Commands) -> io::Result<ExitCode> {
    match command {
        Commands::Run(args) => {
            let (pid, command, config) = args.into_parts();
            Ok(commands::run::run(pid, &command, &config))
        }
        Commands::Dump(args) => {
            let (pid, core, lib_method, opts) = args.into_parts();
            commands::dump::run(pid, core, &lib_method, &opts)?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Replay(args) => {
            commands::replay::run(args)?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Benchmark(args) => {
            let (pid, duration, threads, opts) = args.into_parts();
            commands::benchmark::run(pid, duration, threads, &opts)?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    telemetry::emit_invocation(&cli);
    if let Err(err) = init_tracing() {
        eprintln!(
            "{}",
            CliDiagnostic::error("Chronon couldn't initialize its tracing/logging pipeline.")
                .cause(err)
                .fix("Check the `RUST_LOG` filter and retry.")
                .render()
        );
        return ExitCode::from(2);
    }

    match dispatch_command(cli.command) {
        Ok(code) => {
            telemetry::emit_completion();
            code
        }
        // Reader closed the pipe (e.g. `chronon … | head`); exit silently per
        // Unix convention. Rust's runtime ignores SIGPIPE, so the closed pipe
        // surfaces as an io::Error here instead of killing the process.
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {
            telemetry::emit_completion();
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!(
                "{}",
                CliDiagnostic::error("Chronon failed to write to stdout.")
                    .cause(e.to_string())
                    .render()
            );
            ExitCode::from(2)
        }
    }
}
