#![deny(unsafe_code)]
//! Chronon CLI.

mod cli;
use chronon::capture as profiler;
mod subprocess_tracker;

pub(crate) use chronon_formats::collectors::pyroscope;

#[global_allocator]
static GLOBAL_ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

use std::io;
use std::process::ExitCode;

use clap::Parser;
use cli::output::CliDiagnostic;
use cli::{commands, Cli, Commands};

fn dispatch_command(command: Commands) -> io::Result<ExitCode> {
    match command {
        Commands::Run(args) => {
            let args = args.resolve();
            Ok(commands::run::run(args.target, &args.config))
        }
        Commands::Dump(args) => {
            let args = args.resolve();
            commands::dump::run(args.target, &args.lib_method, &args.options)?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Replay(args) => {
            commands::replay::run(args)?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn main() -> ExitCode {
    #[cfg(target_os = "linux")]
    if let Some(exit_code) = profiler::gsym_cache::dispatch_hidden_worker() {
        return exit_code;
    }
    #[cfg(all(target_os = "linux", feature = "experimental-event-wait"))]
    if std::env::var_os("CHRONON_EXPERIMENT_EVENT_WAIT").as_deref()
        == Some(std::ffi::OsStr::new("1"))
    {
        if let Err(error) = chronon_suspend::enable_experimental_event_wait() {
            eprintln!("Cannot initialize the event-wait experiment: {error}");
            return ExitCode::from(2);
        }
    }
    let exit_code = run_cli();
    #[cfg(all(target_os = "linux", feature = "experimental-event-wait"))]
    {
        let stats = chronon_suspend::experimental_event_wait_stats();
        if stats.enabled {
            eprintln!(
                "CHRONON_EVENT_WAIT_STATS {}",
                serde_json::json!({
                    "pid": std::process::id(),
                    "enabled": stats.enabled,
                    "ppoll_calls": stats.ppoll_calls,
                    "ppoll_timeouts": stats.ppoll_timeouts,
                    "notifications_read": stats.notifications_read,
                    "lease_fallbacks": stats.lease_fallbacks,
                    "timer_arms": stats.timer_arms,
                    "timer_expirations": stats.timer_expirations,
                    "timer_disarms": stats.timer_disarms,
                    "timer_cleanup_errors": stats.timer_cleanup_errors,
                    "timer_service_healthy": stats.timer_service_healthy,
                })
            );
        }
    }
    exit_code
}

fn run_cli() -> ExitCode {
    let cli = Cli::parse();
    cli::telemetry::emit_invocation(&cli);
    if let Err(err) = cli::logging::init() {
        eprintln!(
            "{}",
            CliDiagnostic::error("Chronon couldn't initialize its tracing/logging pipeline.")
                .cause(err.to_string())
                .fix("Check the `RUST_LOG` filter and retry.")
                .render()
        );
        return ExitCode::from(2);
    }

    match dispatch_command(cli.command) {
        Ok(code) => {
            cli::telemetry::emit_completion();
            code
        }
        // Reader closed the pipe (e.g. `chronon … | head`); exit silently per
        // Unix convention. Rust's runtime ignores SIGPIPE, so the closed pipe
        // surfaces as an io::Error here instead of killing the process.
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {
            cli::telemetry::emit_completion();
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
