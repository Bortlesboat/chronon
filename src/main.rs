//! Chronon CLI.

mod cli;

use clap::Parser;
use cli::{commands, Cli, Commands};
use tracing_error::ErrorLayer;
use tracing_subscriber::{fmt, prelude::*, EnvFilter, Registry};

#[cfg(feature = "self-trace")]
fn extract_self_trace_path(cli: &Cli) -> Option<&str> {
    match &cli.command {
        Commands::Run { self_trace, .. } | Commands::Benchmark { self_trace, .. } => {
            self_trace.as_deref()
        }
        Commands::Dump { .. } => None,
    }
}

/// Initialize the tracing/logging subscriber.
///
/// When the `self-trace` feature is enabled and a trace path is configured,
/// a Chrome-format trace layer is added. Returns a flush guard that must be
/// held alive for the duration of the program.
#[cfg(feature = "self-trace")]
fn init_tracing(cli: &Cli) -> Option<tracing_chrome::FlushGuard> {
    let fmt_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));

    let fmt_layer = fmt::layer()
        .with_span_events(fmt::format::FmtSpan::CLOSE)
        .with_thread_ids(true)
        .with_file(true)
        .with_line_number(true)
        .with_filter(fmt_filter);

    if let Some(path) = extract_self_trace_path(cli) {
        let file = std::fs::File::create(path).expect("Failed to create self-trace output file");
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
            .expect("Failed to set global tracing subscriber");
        Some(guard)
    } else {
        let subscriber = Registry::default()
            .with(fmt_layer)
            .with(ErrorLayer::default());
        tracing::subscriber::set_global_default(subscriber)
            .expect("Failed to set global tracing subscriber");
        None
    }
}

/// Initialize the tracing/logging subscriber (no self-trace support).
#[cfg(not(feature = "self-trace"))]
fn init_tracing() {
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
        .expect("Failed to set global tracing subscriber");
}

fn dispatch_command(command: Commands) {
    match command {
        Commands::Run {
            pid,
            command,
            output,
            format,
            binary_compression,
            duration,
            rate,
            mode,
            native,
            native_only,
            show_python_runtime,
            no_gc,
            blocking,
            gecko_skip_idle,
            show_stats,
            #[cfg(feature = "self-trace")]
                self_trace: _,
        } => {
            let output = output.unwrap_or_else(|| format.default_filename().to_string());
            commands::run::run(
                pid,
                &command,
                &commands::run::RunConfig {
                    output,
                    format,
                    duration,
                    rate_str: rate,
                    show_stats,
                    opts: commands::run::RunOptions {
                        mode,
                        binary_compression,
                        profiling: cli::ProfilingFlags {
                            native,
                            native_only,
                            show_python_runtime,
                            no_gc,
                            blocking,
                        },
                        gecko_skip_idle,
                    },
                },
            );
        }

        Commands::Dump {
            pid,
            core,
            lib_method,
            no_source,
            native,
            show_python_runtime,
            no_gc,
            blocking,
        } => commands::dump::run(
            pid,
            core,
            &lib_method,
            &commands::dump::DumpOptions {
                display: commands::dump::DumpDisplayOptions { no_source },
                profiling: cli::ProfilingFlags {
                    native,
                    native_only: false,
                    show_python_runtime,
                    no_gc,
                    blocking,
                },
            },
        ),

        Commands::Benchmark {
            pid,
            duration,
            threads,
            no_cache,
            native,
            blocking,
            show_stats,
            #[cfg(feature = "self-trace")]
                self_trace: _,
        } => commands::benchmark::run(
            pid,
            duration,
            threads,
            &commands::benchmark::BenchmarkOptions {
                profiling: cli::ProfilingFlags {
                    native,
                    native_only: false,
                    show_python_runtime: false,
                    no_gc: false,
                    blocking,
                },
                no_cache,
                show_stats,
            },
        ),
    }
}

fn main() {
    let cli = Cli::parse();

    #[cfg(feature = "self-trace")]
    let _chrome_guard = init_tracing(&cli);

    #[cfg(not(feature = "self-trace"))]
    init_tracing();

    dispatch_command(cli.command);
}
