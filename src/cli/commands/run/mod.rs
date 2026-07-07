//! Run command implementation - profile a process.
//!
//! Can either attach to a running process (`--pid`) or spawn and profile a new
//! one. Static binary inspection is only used as a best-effort startup hint;
//! live probing still decides whether the target is Python or native.

use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::cli::output::{
    fatal_with, init_ui_verbosity, nfs_output_warning_diagnostic,
    output_path_check_error_diagnostic, warn_with, CliDiagnostic, UiVerbosity,
};
use crate::cli::{OutputFormat, ProfileMode};

mod attach;
mod config;
mod lifecycle;
mod sampling;
mod session;
mod spawn;
mod startup;

pub(crate) use config::parse_rate_arg;
pub use config::{BundleConfig, RunConfig, RunOptions};

/// Entry point for the `run` subcommand.
///
/// Validates options, installs a Ctrl-C handler, and dispatches to either
/// [`attach::run_attach`] (when `--pid` is given) or [`spawn::run_spawn`]
/// (when a command is given). Returns the spawned child's exit code when
/// available; falls back to [`ExitCode::SUCCESS`] for attach mode and for
/// spawned children that Chronon had to force-kill.
pub fn run(pid: Option<i32>, command: &[String], config: &RunConfig) -> ExitCode {
    init_ui_verbosity(if config.quiet {
        UiVerbosity::Quiet
    } else {
        UiVerbosity::Normal
    });

    if config
        .bundle
        .as_ref()
        .is_some_and(BundleConfig::is_merge_root)
    {
        if !config.subprocesses {
            fatal_with(
                CliDiagnostic::error("`--merge` requires `--subprocesses` for live profiling.")
                    .fix("Add `--subprocesses`, or use `chronon replay --merge ...` to merge existing binary profiles."),
            );
        }
        if !config.format.supports_merge() {
            fatal_with(
                CliDiagnostic::error(format!(
                    "`{}` output does not support live merged subprocess replay.",
                    config.format.cli_name()
                ))
                .detail("`run --subprocesses --merge` currently supports only `gecko`, `speedscope`, and `chrometrace`.")
                .fix("Choose `-f gecko`, `-f speedscope`, or `-f chrometrace`."),
            );
        }
    }

    if matches!(config.format, OutputFormat::Gecko)
        && !matches!(config.opts.capture.mode, ProfileMode::Wall)
    {
        fatal_with(
            CliDiagnostic::error(
                "`--format gecko` is incompatible with an explicit non-wall `--mode`.",
            )
            .detail(
                "Gecko output needs full thread-state data, so Chronon captures it internally with `--mode all`.",
            )
            .fix("Remove `--mode`, or choose a different output format if you need CPU/GIL/exception filtering."),
        );
    }

    // Child-spool collectors write to a derived bundle path, not config.output.
    if !config
        .bundle
        .as_ref()
        .is_some_and(BundleConfig::is_child_spool)
    {
        check_output_writable(&config.output);
        if path_is_on_nfs(&config.output) {
            warn_with(nfs_output_warning_diagnostic(&config.output));
        }
    }

    config::warn_high_overhead_config(config.rate, &config.opts);

    if pid.is_none() && command.is_empty() {
        fatal_with(
            CliDiagnostic::error("`chronon run` needs exactly one target to profile.")
                .detail("You did not provide `--pid <PID>` or a command after `--`.")
                .fix("Pass `--pid <PID>` to attach to a running process, or `chronon run -- <command>` to launch one."),
        );
    }

    if pid.is_some() && !command.is_empty() {
        fatal_with(
            CliDiagnostic::error("`chronon run` cannot take both `--pid` and a command.")
                .detail("Attach mode and spawn mode are mutually exclusive.")
                .fix("Choose one target style: either `--pid <PID>` or a command after `--`."),
        );
    }

    let running = Arc::new(AtomicBool::new(true));
    if let Err(err) = ctrlc::set_handler({
        let running = running.clone();
        move || running.store(false, Ordering::SeqCst)
    }) {
        warn_with(
            CliDiagnostic::warning("Chronon could not install its Ctrl-C handler.")
                .cause(err.to_string())
                .fix("You can still stop profiling by terminating the process directly."),
        );
    }

    match pid {
        Some(target_pid) => {
            attach::run_attach(target_pid, config.rate, running, config);
            ExitCode::SUCCESS
        }
        None => spawn::run_spawn(command, config.rate, running, config),
    }
}

fn check_output_writable(path: &str) {
    // truncate(false) so the probe doesn't clobber an existing output file
    // before profiling has had a chance to produce a replacement.
    if let Err(err) = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
    {
        fatal_with(output_path_check_error_diagnostic(path, &err));
    }
}

/// Best-effort NFS detection for the output path. Returns false on any statfs
/// error: a missing answer must never block profiling.
#[cfg(target_os = "linux")]
fn path_is_on_nfs(path: &str) -> bool {
    use nix::sys::statfs::{statfs, NFS_SUPER_MAGIC};
    matches!(statfs(path), Ok(fs) if fs.filesystem_type() == NFS_SUPER_MAGIC)
}

#[cfg(not(target_os = "linux"))]
fn path_is_on_nfs(_path: &str) -> bool {
    false
}
