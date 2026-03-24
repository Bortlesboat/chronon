#![deny(unsafe_code)]
//! Chronon CLI.

mod cli;
mod control;
mod subprocess_tracker;

use clap::Parser;
use cli::output::CliDiagnostic;
use cli::{commands, Cli, Commands};
use tracing_error::ErrorLayer;
use tracing_subscriber::{fmt, prelude::*, EnvFilter, Registry};

#[cfg(feature = "self-trace")]
fn extract_self_trace_path(cli: &Cli) -> Option<&str> {
    match &cli.command {
        Commands::Run(args) => args.self_trace_path(),
        Commands::Benchmark(args) => args.self_trace_path(),
        Commands::Dump(_) | Commands::Replay(_) => None,
    }
}

/// Initialize the tracing/logging subscriber.
///
/// When the `self-trace` feature is enabled and a trace path is configured,
/// a Chrome-format trace layer is added. Returns a flush guard that must be
/// held alive for the duration of the program.
#[cfg(feature = "self-trace")]
fn init_tracing(cli: &Cli) -> Result<Option<tracing_chrome::FlushGuard>, String> {
    let fmt_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));

    let fmt_layer = fmt::layer()
        .with_span_events(fmt::format::FmtSpan::CLOSE)
        .with_thread_ids(true)
        .with_file(true)
        .with_line_number(true)
        .with_filter(fmt_filter);

    if let Some(path) = extract_self_trace_path(cli) {
        let file = std::fs::File::create(path)
            .map_err(|e| format!("Failed to create self-trace output file '{path}': {e}"))?;
        let chrome_filter = EnvFilter::new(
            "chronon_unwind=trace,chronon=trace,chronon_suspend=trace,chronon_process=trace,warn",
        );
        let (chrome_layer, guard) = tracing_chrome::ChromeLayerBuilder::new()
            .writer(std::io::BufWriter::new(file))
            .include_args(true)
            .build();

        let subscriber = Registry::default()
            .with(fmt_layer)
            .with(ErrorLayer::default())
            .with(chrome_layer.with_filter(chrome_filter));
        tracing::subscriber::set_global_default(subscriber)
            .map_err(|e| format!("Failed to set global tracing subscriber: {e}"))?;
        Ok(Some(guard))
    } else {
        let subscriber = Registry::default()
            .with(fmt_layer)
            .with(ErrorLayer::default());
        tracing::subscriber::set_global_default(subscriber)
            .map_err(|e| format!("Failed to set global tracing subscriber: {e}"))?;
        Ok(None)
    }
}

/// Initialize the tracing/logging subscriber (no self-trace support).
#[cfg(not(feature = "self-trace"))]
fn init_tracing() -> Result<(), String> {
    let fmt_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));

    let fmt_layer = fmt::layer()
        .with_span_events(fmt::format::FmtSpan::CLOSE)
        .with_thread_ids(true)
        .with_file(true)
        .with_line_number(true)
        .with_filter(fmt_filter);

    let subscriber = Registry::default()
        .with(fmt_layer)
        .with(ErrorLayer::default());
    tracing::subscriber::set_global_default(subscriber)
        .map_err(|e| format!("Failed to set global tracing subscriber: {e}"))?;
    Ok(())
}

fn dispatch_command(command: Commands) {
    match command {
        Commands::Run(args) => {
            let (pid, command, config) = args.into_parts();
            commands::run::run(pid, &command, &config);
        }
        Commands::Dump(args) => {
            let (pid, core, lib_method, opts) = args.into_parts();
            commands::dump::run(pid, core, &lib_method, &opts);
        }
        Commands::Replay(args) => {
            let (input, format, output, opcodes) = args.into_parts();
            commands::replay::run(input, format, output, opcodes);
        }
        Commands::Benchmark(args) => {
            let (pid, duration, threads, opts) = args.into_parts();
            commands::benchmark::run(pid, duration, threads, &opts);
        }
    }
}

fn main() {
    let cli = Cli::parse();

    #[cfg(feature = "self-trace")]
    let _chrome_guard = match init_tracing(&cli) {
        Ok(guard) => guard,
        Err(err) => {
            eprintln!(
                "{}",
                CliDiagnostic::error("Chronon couldn't initialize its tracing/logging pipeline.")
                    .cause(err)
                    .fix("Check the `RUST_LOG` filter and any `--self-trace` output path, then retry.")
                    .render()
            );
            std::process::exit(2);
        }
    };

    #[cfg(not(feature = "self-trace"))]
    if let Err(err) = init_tracing() {
        eprintln!(
            "{}",
            CliDiagnostic::error("Chronon couldn't initialize its tracing/logging pipeline.")
                .cause(err)
                .fix("Check the `RUST_LOG` filter and retry.")
                .render()
        );
        std::process::exit(2);
    }

    dispatch_command(cli.command);
}
