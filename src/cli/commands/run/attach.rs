//! Attach-to-running-process path for the `run` command.
//!
//! Handles `chronon run --pid <PID>`: detects whether the target is Python,
//! creates the appropriate unwinder, and enters the profiling loop.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use chronon::{ProfilingMode, ThreadSelection};
use colored::Colorize;

#[cfg(not(feature = "native"))]
use crate::cli::output::native_feature_required_diagnostic;
use crate::cli::output::{
    ensure_process_exists, fatal_with, pid_program_name, symbols, target_error_diagnostic,
    target_pid_diagnostic, CliDiagnostic,
};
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
    ensure_process_exists(pid);
    let program = pid_program_name(pid);

    if config.opts.capture.native_only {
        if let Err(err) = validate_native_only_mode(&config.opts) {
            fatal_with(
                CliDiagnostic::error("`--native-only` cannot be combined with the requested profiling mode.")
                    .cause(err)
                    .fix("Use `--mode wall` or `--mode cpu` with `--native-only`, or point Chronon at a Python process."),
            );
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
        fatal_with(native_feature_required_diagnostic());
    }

    let is_python = chronon::is_python_process(pid);

    if !is_python {
        let non_python_summary = program.as_ref().map_or_else(
            || format!("Process {pid} is not running Python."),
            |program| format!("Process {pid} is running `{program}`, not Python."),
        );

        if config.opts.capture.mode.requires_python() {
            fatal_with(
                CliDiagnostic::error(format!(
                    "{non_python_summary} `--mode {}` cannot work here.",
                    config.opts.capture.mode.name(),
                ))
                .detail("GIL and exception-oriented sampling modes only work once a live Python interpreter is present.")
                .fix("Use `--mode wall` or `--mode cpu` with `--native`, or attach to a Python process."),
            );
        }

        if !config.opts.capture.native {
            fatal_with(
                CliDiagnostic::error(non_python_summary.clone())
                    .detail("Chronon's default attach path reads Python frames. This target only exposes native stacks.")
                    .fix("Retry with `--native` to capture native stacks, or `--native-only` to skip Python probing entirely."),
            );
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
        fatal_with(
            CliDiagnostic::error(non_python_summary)
                .detail("This Chronon build cannot fall back to native profiling because the `native` feature is disabled.")
                .fix("Rebuild Chronon with the `native` feature, or attach to a Python process."),
        );
    }

    println!(
        "{} Attaching to process {}...",
        symbols::BULLET.cyan(),
        pid.to_string().yellow().bold()
    );

    let unwinder_config = create_unwinder_config(mode, &config.opts);
    let unwinder = AnyUnwinder::create(pid, config.opts.capture.native, unwinder_config)
        .unwrap_or_else(|err| {
            fatal_with(target_pid_diagnostic(
                format!("Chronon couldn't attach to process {pid}."),
                &err,
                pid,
            ))
        });
    let mut unwinder = unwinder
        .init(ThreadSelection::AllThreads)
        .unwrap_or_else(|err| {
            fatal_with(target_pid_diagnostic(
                format!(
                    "Chronon attached to process {pid}, but profiling could not be initialized."
                ),
                &err,
                pid,
            ))
        });

    if let Err(err) = ensure_exception_detection_supported(&config.opts.capture.mode, &unwinder) {
        fatal_with(err);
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
        fatal_with(
            CliDiagnostic::error("Profiling stopped before Chronon could finish cleanly.")
                .cause(err)
                .fix("Check the diagnostic above, then retry with a lower rate or a simpler output format if needed."),
        );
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

    let unwinder = AnyUnwinder::create_native_only(pid, mode).unwrap_or_else(|err| {
        fatal_with(target_error_diagnostic(
            format!("Chronon couldn't attach to process {pid} for native profiling."),
            &err,
        ))
    });
    let unwinder = unwinder
        .init(ThreadSelection::AllThreads)
        .unwrap_or_else(|err| {
            fatal_with(
                target_error_diagnostic(
                    format!("Chronon attached to process {pid}, but native profiling could not be initialized."),
                    &err,
                ),
            )
        });

    println!(
        "{} {}",
        symbols::BULLET.green(),
        success_message.green().bold()
    );

    unwinder
}
