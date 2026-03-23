//! Run command implementation - profile a process.
//!
//! Can either attach to a running process (`--pid`) or spawn and profile a new
//! one. Static binary inspection is only used as a best-effort startup hint;
//! live probing still decides whether the target is Python or native.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use colored::Colorize;

use crate::cli::output::fatal;
use crate::cli::{OutputFormat, ProfileMode};

mod attach;
mod config;
mod lifecycle;
mod sampling;
mod session;
mod spawn;
mod startup;

pub use config::{RunConfig, RunOptions};
pub use startup::DEFAULT_STARTUP_TIMEOUT_MS;

/// Entry point for the `run` subcommand.
///
/// Validates options, installs a Ctrl-C handler, and dispatches to either
/// [`attach::run_attach`] (when `--pid` is given) or [`spawn::run_spawn`]
/// (when a command is given).
pub fn run(pid: Option<i32>, command: &[String], config: &RunConfig) {
    if matches!(config.format, OutputFormat::Gecko)
        && !matches!(config.opts.mode, ProfileMode::Wall)
    {
        fatal(
            "--format gecko is incompatible with --mode. \
             Gecko output currently captures with --mode all; \
             remove --mode or use a different format."
                .to_string(),
        );
    }

    let target_rate = match config::parse_rate(&config.rate_str) {
        Ok(rate) => rate,
        Err(err) => fatal(err),
    };

    config::warn_high_overhead_config(target_rate, &config.opts);

    if pid.is_none() && command.is_empty() {
        fatal("Either --pid or a command to run must be specified".to_string());
    }

    if pid.is_some() && !command.is_empty() {
        fatal("Cannot specify both --pid and a command".to_string());
    }

    let running = Arc::new(AtomicBool::new(true));
    if let Err(err) = ctrlc::set_handler({
        let running = running.clone();
        move || running.store(false, Ordering::SeqCst)
    }) {
        eprintln!(
            "{} Failed to set Ctrl-C handler: {}",
            "Warning:".yellow().bold(),
            err
        );
    }

    match pid {
        Some(target_pid) => attach::run_attach(target_pid, target_rate, running, config),
        None => spawn::run_spawn(command, target_rate, running, config),
    }
}
