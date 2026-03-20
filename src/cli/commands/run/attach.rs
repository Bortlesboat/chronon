//! Attach-to-running-process path for the `run` command.
//!
//! Handles `chronon run --pid <PID>`: detects whether the target is Python,
//! creates the appropriate unwinder, and enters the profiling loop.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use colored::Colorize;

use chronon::{ProfilingMode, ThreadSelection};

use crate::cli::output::{fatal, fatal_error, symbols};
use crate::cli::unwinder::{AnyUnwinder, InitializedAnyUnwinder, UninitUnwinder};

use super::config::{create_unwinder_config, get_profiling_mode, validate_native_only_mode};
use super::lifecycle::ensure_exception_detection_supported;
use super::session::{print_profiling_banner, run_profiling_session, ProfilingSession};
use super::RunConfig;

/// Attach to a running process and profile it.
///
/// Detects whether the target is Python, falls back to native-only when
/// appropriate, and runs the profiling session until interrupted or the
/// duration elapses.
pub(super) fn run_attach(pid: i32, target_rate: u64, running: Arc<AtomicBool>, config: &RunConfig) {
    let mode = get_profiling_mode(&config.format, &config.opts);

    if config.opts.profiling.native_only {
        if let Err(err) = validate_native_only_mode(&config.opts) {
            fatal(err);
        }

        #[cfg(feature = "native")]
        {
            let mut unwinder = attach_native_unwinder(
                pid,
                mode,
                "native-only mode",
                "Successfully attached (native-only mode)!",
            );

            return run_attached_session(pid, target_rate, running, config, &mut unwinder);
        }

        #[cfg(not(feature = "native"))]
        fatal(
            "--native-only requires the `native` feature. \
             Rebuild with the `native` feature enabled."
                .to_string(),
        );
    }

    let is_python = chronon::is_python_process(pid);

    if !is_python {
        if config.opts.mode.requires_python() {
            fatal(format!(
                "Process {pid} is not a Python process. \
                 --mode {} requires a Python process.",
                config.opts.mode.name()
            ));
        }

        if !config.opts.profiling.native {
            fatal(format!(
                "Process {pid} is not a Python process. \
                 Use --native to profile native processes, or --native-only to skip Python detection entirely."
            ));
        }

        #[cfg(feature = "native")]
        {
            eprintln!(
                "{} Process {} is not a Python process. Falling back to native-only profiling.",
                "Warning:".yellow().bold(),
                pid
            );

            let mut unwinder = attach_native_unwinder(
                pid,
                mode,
                "native mode",
                "Successfully attached (native-only mode)!",
            );

            return run_attached_session(pid, target_rate, running, config, &mut unwinder);
        }

        #[cfg(not(feature = "native"))]
        fatal(format!(
            "Process {pid} is not a Python process. \
             Build with the `native` feature to enable native-only profiling."
        ));
    }

    println!(
        "{} Attaching to Python process {}...",
        symbols::BULLET.cyan(),
        pid.to_string().yellow().bold()
    );

    let unwinder_config = create_unwinder_config(mode, &config.opts);
    let unwinder = AnyUnwinder::create(pid, config.opts.profiling.native, unwinder_config)
        .unwrap_or_else(|err| fatal_error("Failed to create unwinder", err));
    let mut unwinder = unwinder
        .init(ThreadSelection::AllThreads)
        .unwrap_or_else(|err| fatal_error("Failed to initialize unwinder", err));

    if let Err(err) = ensure_exception_detection_supported(&config.opts.mode, &unwinder) {
        fatal(err);
    }

    println!(
        "{} {}",
        symbols::BULLET.green(),
        "Successfully attached!".green().bold()
    );

    run_attached_session(pid, target_rate, running, config, &mut unwinder);
}

fn run_attached_session(
    pid: i32,
    target_rate: u64,
    running: Arc<AtomicBool>,
    config: &RunConfig,
    unwinder: &mut InitializedAnyUnwinder,
) {
    print_profiling_banner(config.duration, target_rate);
    let session = ProfilingSession::new(pid, target_rate, running, config);
    if let Err(err) = run_profiling_session(unwinder, &session) {
        fatal(format!("Profiling failed: {err}"));
    }
}

#[cfg(feature = "native")]
fn attach_native_unwinder(
    pid: i32,
    mode: ProfilingMode,
    attach_mode: &str,
    success_message: &str,
) -> InitializedAnyUnwinder {
    println!(
        "{} Attaching to process {} ({attach_mode})...",
        symbols::BULLET.cyan(),
        pid.to_string().yellow().bold()
    );

    let unwinder = AnyUnwinder::create_native_only(pid, mode)
        .unwrap_or_else(|err| fatal_error("Failed to create native unwinder", err));
    let unwinder = unwinder
        .init(ThreadSelection::AllThreads)
        .unwrap_or_else(|err| fatal_error("Failed to initialize native unwinder", err));

    println!(
        "{} {}",
        symbols::BULLET.green(),
        success_message.green().bold()
    );

    unwinder
}
