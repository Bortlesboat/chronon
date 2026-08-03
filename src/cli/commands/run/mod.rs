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

pub(crate) use config::{parse_rate_arg, SampleRate};
pub use config::{BundleConfig, RunConfig, RunOptions};

const MAX_PYROSCOPE_RATE_HZ: u64 = 1_000_000;

pub(crate) enum RunTarget {
    Attach(i32),
    Spawn(Vec<String>),
    Missing,
    Conflicting,
}

/// Entry point for the `run` subcommand.
///
/// Validates options, installs a Ctrl-C handler, and dispatches to either
/// [`attach::run_attach`] or [`spawn::run_spawn`]. Returns the spawned child's exit code when
/// available; falls back to [`ExitCode::SUCCESS`] for attach mode and for
/// spawned children that Chronon had to force-kill.
pub fn run(target: &RunTarget, config: &RunConfig) -> ExitCode {
    init_ui_verbosity(if config.quiet {
        UiVerbosity::Quiet
    } else {
        UiVerbosity::Normal
    });

    if let Some(diagnostic) = output_formats_diagnostic(&config.formats) {
        fatal_with(diagnostic);
    }
    if let Err(error) = config.validate_format_options() {
        fatal_with(
            CliDiagnostic::error(error.to_string())
                .fix("Remove the option or select the output format it configures."),
        );
    }
    if let Some(diagnostic) = syscall_mode_diagnostic(config.opts.capture) {
        fatal_with(diagnostic);
    }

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
        if config.formats.len() != 1 || !config.primary_format().supports_merge() {
            fatal_with(
                CliDiagnostic::error(format!(
                    "`{}` output does not support live merged subprocess replay.",
                    config.primary_format().cli_name()
                ))
                .detail("`run --subprocesses --merge` currently supports only `binary`, `gecko`, `speedscope`, and `chrometrace`.")
                .fix("Choose `-f binary`, `-f gecko`, `-f speedscope`, or `-f chrometrace`."),
            );
        }
    }

    if let Some(diagnostic) =
        pyroscope_rate_diagnostic(config.has_format(OutputFormat::Pyroscope), config.rate)
    {
        fatal_with(diagnostic);
    }

    if config.has_format(OutputFormat::Pyroscope) {
        if let Err(err) = config.opts.pyroscope.validate() {
            fatal_with(
                CliDiagnostic::error("The Pyroscope streaming configuration is invalid.")
                    .cause(err.to_string())
                    .fix("Correct the reported Pyroscope option before starting the target."),
            );
        }
    }

    if config.has_format(OutputFormat::Gecko)
        && !matches!(config.opts.capture.mode(), ProfileMode::Wall)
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

    if !config
        .bundle
        .as_ref()
        .is_some_and(BundleConfig::is_child_spool)
        && config.primary_format().writes_local_file()
    {
        check_output_writable(&config.output);
        if path_is_on_nfs(&config.output) {
            warn_with(nfs_output_warning_diagnostic(&config.output));
        }
    }

    config::warn_high_overhead_config(config.rate, &config.opts);

    match target {
        RunTarget::Missing => {
            fatal_with(
                CliDiagnostic::error("`chronon run` needs exactly one target to profile.")
                    .detail("You did not provide `--pid <PID>` or a command after `--`.")
                    .fix("Pass `--pid <PID>` to attach to a running process, or `chronon run -- <command>` to launch one."),
            );
        }
        RunTarget::Conflicting => {
            fatal_with(
                CliDiagnostic::error("`chronon run` cannot take both `--pid` and a command.")
                    .detail("Attach mode and spawn mode are mutually exclusive.")
                    .fix("Choose one target style: either `--pid <PID>` or a command after `--`."),
            );
        }
        RunTarget::Attach(_) | RunTarget::Spawn(_) => {}
    }

    if config.has_format(OutputFormat::Pyroscope) {
        if let Err(err) = config.opts.pyroscope.preflight() {
            fatal_with(
                CliDiagnostic::error(
                    "Chronon couldn't connect to Pyroscope. Aborting before profiling starts.",
                )
                .cause(err.to_string())
                .fix(
                    "Check the spelling and reachability of --pyroscope-base-url, plus any authentication, tenant, and header options.",
                ),
            );
        }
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

    match target {
        RunTarget::Attach(pid) => {
            attach::run_attach(*pid, config.rate, running, config);
            ExitCode::SUCCESS
        }
        RunTarget::Spawn(command) => spawn::run_spawn(command, config.rate, running, config),
        RunTarget::Missing | RunTarget::Conflicting => ExitCode::FAILURE,
    }
}

fn output_formats_diagnostic(formats: &[OutputFormat]) -> Option<CliDiagnostic> {
    for (index, format) in formats.iter().enumerate() {
        if formats[..index].contains(format) {
            return Some(
                CliDiagnostic::error(format!(
                    "Output format `{}` was requested more than once.",
                    format.cli_name()
                ))
                .fix("Remove the duplicate `--format` option."),
            );
        }
    }

    let local_formats: Vec<_> = formats
        .iter()
        .filter(|format| format.writes_local_file())
        .collect();
    if local_formats.len() > 1 {
        return Some(
            CliDiagnostic::error("A run can write only one local output format at a time.")
                .detail("Repeated `--format` is supported for one local format plus `pyroscope`.")
                .fix("Keep one local `--format` value and add `--format pyroscope`."),
        );
    }

    None
}

fn pyroscope_rate_diagnostic(pyroscope_enabled: bool, rate: SampleRate) -> Option<CliDiagnostic> {
    let representable = matches!(
        rate,
        SampleRate::PerSecond(value) if value.get() <= MAX_PYROSCOPE_RATE_HZ
    );
    if !pyroscope_enabled || representable {
        return None;
    }
    Some(
        CliDiagnostic::error("The requested Pyroscope sample rate cannot be represented exactly.")
            .detail(
                "Pyroscope streaming currently timestamps samples at microsecond resolution, so `--rate max` and rates above 1 MHz would overstate profile weights.",
            )
            .fix(format!(
                "Use `--rate {MAX_PYROSCOPE_RATE_HZ}` or lower, or choose a local output format for maximum-rate sampling."
            )),
    )
}

fn syscall_mode_diagnostic(capture: crate::cli::CaptureOptions) -> Option<CliDiagnostic> {
    let error = capture.validate_syscall_mode().err()?;
    Some(
        CliDiagnostic::error("`--syscalls` is incompatible with `--mode cpu`.")
            .cause(error.to_string())
            .fix("Use `--mode wall` or `--mode all` with `--syscalls`."),
    )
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unrepresentable_pyroscope_rates() {
        assert!(pyroscope_rate_diagnostic(true, SampleRate::Unlimited).is_some());
        assert!(pyroscope_rate_diagnostic(
            true,
            SampleRate::PerSecond(std::num::NonZeroU64::new(1_000_001).unwrap())
        )
        .is_some());
        assert!(pyroscope_rate_diagnostic(
            true,
            SampleRate::PerSecond(std::num::NonZeroU64::new(1_000_000).unwrap())
        )
        .is_none());
        assert!(pyroscope_rate_diagnostic(false, SampleRate::Unlimited).is_none());
    }

    #[test]
    fn accepts_local_output_with_pyroscope() {
        assert!(
            output_formats_diagnostic(&[OutputFormat::Flamegraph, OutputFormat::Pyroscope,])
                .is_none()
        );
    }

    #[test]
    fn rejects_two_local_outputs() {
        assert!(
            output_formats_diagnostic(&[OutputFormat::Flamegraph, OutputFormat::Binary,]).is_some()
        );
    }
}
