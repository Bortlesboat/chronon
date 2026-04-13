//! Attach-to-running-process path for the `run` command.
//!
//! Handles `chronon run --pid <PID>`: detects whether the target is Python,
//! creates the appropriate unwinder, and enters the profiling loop.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use chronon::ThreadSelection;
use chronon_process::startup::ExecutableKind;
use colored::Colorize;

#[cfg(not(feature = "native"))]
use crate::cli::output::native_feature_required_diagnostic;
#[cfg(feature = "native")]
use crate::cli::output::target_error_diagnostic;
use crate::cli::output::write_status_line;
use crate::cli::output::{ensure_process_exists, fatal_with, symbols, target_pid_diagnostic};
use crate::cli::unwinder::{AnyUnwinder, InitializedAnyUnwinder, UninitUnwinder};
#[cfg(feature = "native")]
use chronon::ProfilingMode;

use super::config::{create_unwinder_config, ensure_native_only_mode_valid, get_profiling_mode};
use super::lifecycle::ensure_exception_detection_supported;
use super::session::{print_profiling_banner, run_profiling_session, ProfilingSession};
use super::startup;
use super::RunConfig;

/// Attach to a running process and profile it.
///
/// Probes the target until it becomes ready for the requested profiling mode,
/// then runs the profiling session until interrupted or the duration elapses.
pub(super) fn run_attach(pid: i32, target_rate: u64, running: Arc<AtomicBool>, config: &RunConfig) {
    let mode = get_profiling_mode(&config.format, &config.opts);
    let unwinder_config = create_unwinder_config(mode, &config.opts);

    ensure_process_exists(pid);

    if config.opts.capture.native_only {
        ensure_native_only_mode_valid(&config.opts);

        #[cfg(feature = "native")]
        {
            let mut unwinder = attach_native_unwinder(
                pid,
                mode,
                unwinder_config.native,
                unwinder_config.collect_stats(),
                "native-only mode",
                "Successfully attached (native-only mode)!",
            );

            return run_attached_session(pid, target_rate, running, config, &mut unwinder);
        }

        #[cfg(not(feature = "native"))]
        fatal_with(native_feature_required_diagnostic());
    }

    write_status_line(format_args!(
        "{} Attaching to process {}...",
        symbols::BULLET.cyan(),
        pid.to_string().yellow().bold()
    ));

    let executable = startup::attached_pid_executable(pid);
    let startup_context = startup::StartupProbeContext::new(
        &executable,
        ExecutableKind::Unknown,
        false,
        &config.opts,
        unwinder_config,
        Duration::from_millis(config.startup_timeout_ms),
    );

    let unwinder = match startup::run_attached_pid_startup(pid, startup_context) {
        Ok(unwinder) => unwinder,
        Err(err) => {
            fatal_with(err);
        }
    };

    let mut unwinder = match unwinder.init(config.opts.capture.thread_selection()) {
        Ok(unwinder) => unwinder,
        Err(err) => {
            fatal_with(target_pid_diagnostic(
                format!(
                    "Chronon attached to process {pid}, but profiling could not be initialized."
                ),
                &err,
                pid,
            ));
        }
    };

    if let Err(err) = ensure_exception_detection_supported(&config.opts.capture.mode, &unwinder) {
        fatal_with(err);
    }

    write_status_line(format_args!(
        "{} {}",
        symbols::BULLET.green(),
        "Successfully attached!".green().bold()
    ));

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
        fatal_with(err);
    }
}

#[cfg(feature = "native")]
fn attach_native_unwinder(
    pid: i32,
    mode: ProfilingMode,
    native_config: chronon::NativeUnwindConfig,
    collect_stats: bool,
    attach_mode: &str,
    success_message: &str,
) -> InitializedAnyUnwinder {
    write_status_line(format_args!(
        "{} Attaching to process {} ({attach_mode})...",
        symbols::BULLET.cyan(),
        pid.to_string().yellow().bold()
    ));

    let unwinder = match AnyUnwinder::create_native_only(pid, mode, native_config, collect_stats) {
        Ok(unwinder) => unwinder,
        Err(err) => {
            fatal_with(target_error_diagnostic(
                format!("Chronon couldn't attach to process {pid} for native profiling."),
                &err,
            ));
        }
    };

    let unwinder = match unwinder.init(ThreadSelection::AllThreads) {
        Ok(unwinder) => unwinder,
        Err(err) => {
            fatal_with(target_error_diagnostic(
                format!(
                    "Chronon attached to process {pid}, but native profiling could not be initialized."
                ),
                &err,
            ));
        }
    };

    write_status_line(format_args!(
        "{} {}",
        symbols::BULLET.green(),
        success_message.green().bold()
    ));

    unwinder
}
