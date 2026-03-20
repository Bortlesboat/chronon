use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use colored::Colorize;

use chronon::ThreadSelection;

use crate::cli::output::{fatal, fatal_error, symbols};
use crate::cli::unwinder::{AnyUnwinder, InitUnwinder, UninitUnwinder};

use super::{config, run_profiling_session, RunConfig};

pub(super) fn run_attach(pid: i32, target_rate: u64, running: Arc<AtomicBool>, config: &RunConfig) {
    let mode = config::get_profiling_mode(&config.format, &config.opts);

    if config.opts.profiling.native_only {
        if config.opts.mode.requires_python() {
            fatal(format!(
                "--native-only cannot be used with --mode {}. \
                 GIL and exception modes require a Python process.",
                config.opts.mode.name()
            ));
        }

        #[cfg(feature = "native")]
        {
            println!(
                "{} Attaching to process {} (native-only mode)...",
                symbols::BULLET.cyan(),
                pid.to_string().yellow().bold()
            );

            let unwinder = AnyUnwinder::create_native_only(pid, mode)
                .unwrap_or_else(|err| fatal_error("Failed to create native unwinder", err));
            let mut unwinder = unwinder
                .init(ThreadSelection::AllThreads)
                .unwrap_or_else(|err| fatal_error("Failed to initialize native unwinder", err));

            println!(
                "{} {}",
                symbols::BULLET.green(),
                "Successfully attached (native-only mode)!".green().bold()
            );

            return run_profiling_session(pid, target_rate, running, config, &mut unwinder);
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

            println!(
                "{} Attaching to process {} (native mode)...",
                symbols::BULLET.cyan(),
                pid.to_string().yellow().bold()
            );

            let unwinder = AnyUnwinder::create_native_only(pid, mode)
                .unwrap_or_else(|err| fatal_error("Failed to create native unwinder", err));
            let mut unwinder = unwinder
                .init(ThreadSelection::AllThreads)
                .unwrap_or_else(|err| fatal_error("Failed to initialize native unwinder", err));

            println!(
                "{} {}",
                symbols::BULLET.green(),
                "Successfully attached (native-only mode)!".green().bold()
            );

            return run_profiling_session(pid, target_rate, running, config, &mut unwinder);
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

    let unwinder_config = config::create_unwinder_config(mode, &config.opts);

    let unwinder = AnyUnwinder::create(pid, config.opts.profiling.native, unwinder_config)
        .unwrap_or_else(|err| fatal_error("Failed to create unwinder", err));
    let mut unwinder = unwinder
        .init(ThreadSelection::AllThreads)
        .unwrap_or_else(|err| fatal_error("Failed to initialize unwinder", err));

    if config.opts.mode.requires_exception_detection() && !unwinder.supports_exception_detection() {
        fatal(
            "Exception profiling mode requires Python 3.15 or later.\n\
             The target process does not support exception detection."
                .to_string(),
        );
    }

    println!(
        "{} {}",
        symbols::BULLET.green(),
        "Successfully attached!".green().bold()
    );

    run_profiling_session(pid, target_rate, running, config, &mut unwinder);
}
