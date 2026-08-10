//! Run command implementation - profile a process.
//!
//! Can either attach to a running process (`--pid`) or spawn and profile a new
//! one. Static binary inspection is only used as a best-effort startup hint;
//! live probing still decides whether the target is Python or native.

use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::cli::output::{
    ensure_output_path_writable, fatal_with, init_ui_verbosity, nfs_output_warning_diagnostic,
    warn_with, CliDiagnostic, UiVerbosity,
};
use crate::cli::{OutputFormat, ProfileMode};

mod attach;
mod config;
#[cfg(target_os = "linux")]
mod deferred_samples;
mod lifecycle;
#[cfg(target_os = "linux")]
mod perf;
mod sampling;
mod session;
mod spawn;
mod startup;

pub(crate) use config::RunConfig;
pub(crate) use config::{parse_rate_arg, SampleRate};
pub(in crate::cli) use config::{BundleConfig, RunOptions};

const MAX_PYROSCOPE_RATE_HZ: u64 = 1_000_000;

pub(crate) enum RunTarget {
    Attach(i32),
    Spawn(Vec<String>),
    Missing,
    Conflicting,
}

fn build_capture_metadata(
    pid: i32,
    config: &RunConfig,
) -> Result<chronon_formats::collectors::CaptureMetadata, CliDiagnostic> {
    let environment_labels = resolve_env_labels(pid, &config.opts.labels_from_env)?;
    let labels = config
        .opts
        .labels
        .iter()
        .chain(&environment_labels)
        .cloned()
        .map(crate::cli::ProfileLabel::into_parts)
        .collect();
    Ok(chronon::capture_metadata_for_process(pid, labels).unwrap_or_default())
}

fn resolve_env_labels(
    pid: i32,
    selectors: &[crate::cli::LabelFromEnv],
) -> Result<Vec<crate::cli::ProfileLabel>, CliDiagnostic> {
    let variables = selectors
        .iter()
        .map(crate::cli::LabelFromEnv::variable)
        .collect::<Vec<_>>();
    let values = chronon_process::environment_variables(pid, &variables).map_err(|err| {
        CliDiagnostic::error("Chronon couldn't read labels from the target environment.")
            .cause(format!(
                "Failed to read the environment of process {pid}: {err}"
            ))
            .fix("Check target-process permissions or remove --label-from-env and retry.")
    })?;
    let mut labels = Vec::with_capacity(selectors.len());
    for (selector, value) in selectors.iter().zip(values) {
        match value {
            Ok(Some(value)) => labels.push(selector.with_value(value)),
            Ok(None) => {}
            Err(err) => {
                return Err(CliDiagnostic::error(
                    "Chronon couldn't read a label from the target environment.",
                )
                .cause(format!(
                    "Environment variable `{}` in process {pid}: {err}",
                    selector.variable()
                ))
                .fix("Use a UTF-8 environment value or remove this --label-from-env selector."));
            }
        }
    }
    Ok(labels)
}

/// Entry point for the `run` subcommand.
///
/// Validates options, installs an interrupt handler, and dispatches to either
/// [`attach::run_attach`] or [`spawn::run_spawn`]. Returns the spawned child's exit code when
/// available; falls back to [`ExitCode::SUCCESS`] for attach mode and for
/// spawned children that Chronon had to force-kill.
pub(crate) fn run(target: &RunTarget, config: &RunConfig) -> ExitCode {
    init_ui_verbosity(if config.quiet {
        UiVerbosity::Quiet
    } else {
        UiVerbosity::Normal
    });

    if let Some(diagnostic) = output_formats_diagnostic(&config.formats, config.opts.capture.perf())
    {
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

    if !config.opts.capture.perf()
        && config.has_format(OutputFormat::Gecko)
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
        ensure_output_path_writable(&config.output);
        if path_is_on_nfs(&config.output) {
            warn_with(nfs_output_warning_diagnostic(&config.output));
        }
    }

    config::warn_high_overhead_config(config.rate, &config.opts);

    validate_target(target, config);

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
            CliDiagnostic::warning("Chronon could not install its interrupt handler.")
                .cause(err.to_string())
                .fix("You can still stop profiling by terminating the process directly."),
        );
    }

    match target {
        RunTarget::Attach(pid) => {
            #[cfg(target_os = "linux")]
            if config.opts.capture.perf() {
                return perf::run_attach(*pid, running, config);
            }
            attach::run_attach(*pid, running, config);
            ExitCode::SUCCESS
        }
        RunTarget::Spawn(command) => {
            #[cfg(target_os = "linux")]
            if config.opts.capture.perf() {
                return perf::run_spawn(command, running, config);
            }
            spawn::run_spawn(command, running, config)
        }
        RunTarget::Missing | RunTarget::Conflicting => ExitCode::FAILURE,
    }
}

fn validate_target(target: &RunTarget, _config: &RunConfig) {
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

    #[cfg(target_os = "linux")]
    if _config.opts.capture.perf() {
        validate_perf_config(_config);
        if let RunTarget::Spawn(command) = target {
            if let Err(diagnostic) =
                perf::validate_spawn_command(command, _config.opts.capture.kernel())
            {
                fatal_with(diagnostic);
            }
        }
        return;
    }

    if let RunTarget::Spawn(command) = target {
        if let Err(diagnostic) = spawn::validate_spawn_command(command) {
            fatal_with(diagnostic);
        }
    }
}

#[cfg(target_os = "linux")]
fn format_command(command: &[String]) -> String {
    command
        .split_first()
        .map_or_else(String::new, |(program, args)| {
            format_command_parts(program, args)
        })
}

fn format_command_parts(program: &str, args: &[String]) -> String {
    if args.is_empty() {
        program.to_string()
    } else {
        format!("{program} {}", args.join(" "))
    }
}

#[cfg(target_os = "linux")]
fn validate_perf_config(config: &RunConfig) {
    if config.formats.len() != 1 || config.has_format(OutputFormat::Pyroscope) {
        fatal_with(
            CliDiagnostic::error("`--perf` requires exactly one local output format.")
                .fix("Choose one of flamegraph, binary, gecko, speedscope, chrometrace, or stackcollapse."),
        );
    }
    if let Some(stack_size) = config.opts.capture.native_stack_size() {
        let stack_size = stack_size.get().get();
        let max = chronon_perf::MAX_SAMPLE_USER_STACK as usize;
        if stack_size > max {
            fatal_with(
                CliDiagnostic::error(format!(
                    "`--native-stack-size {stack_size}` exceeds the perf user-stack limit of {max} bytes."
                ))
                .detail("Perf mode captures user stacks in a kernel sample buffer with a fixed per-sample limit.")
                .fix(format!(
                    "Choose a value at most {max}, or omit `--native-stack-size` to use the perf maximum."
                )),
            );
        }
    }
}

fn output_formats_diagnostic(
    formats: &[OutputFormat],
    perf_enabled: bool,
) -> Option<CliDiagnostic> {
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

    let local_format_count = formats
        .iter()
        .filter(|format| format.writes_local_file())
        .count();
    if local_format_count > 1 {
        let (detail, fix) = if perf_enabled {
            (
                "`--perf` writes exactly one local profile and does not support Pyroscope streaming.",
                "Keep exactly one local `--format` value.",
            )
        } else {
            (
                "Repeated `--format` is supported for one local format plus `pyroscope`.",
                "Keep one local `--format` value and add `--format pyroscope`.",
            )
        };
        return Some(
            CliDiagnostic::error("A run can write only one local output format at a time.")
                .detail(detail)
                .fix(fix),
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
        assert!(output_formats_diagnostic(
            &[OutputFormat::Flamegraph, OutputFormat::Pyroscope],
            false,
        )
        .is_none());
    }

    #[test]
    fn rejects_two_local_outputs() {
        assert!(output_formats_diagnostic(
            &[OutputFormat::Flamegraph, OutputFormat::Binary],
            false,
        )
        .is_some());
    }

    #[test]
    fn perf_multiple_output_diagnostic_does_not_suggest_pyroscope() {
        let rendered =
            output_formats_diagnostic(&[OutputFormat::Flamegraph, OutputFormat::Binary], true)
                .unwrap()
                .render();

        assert!(rendered.contains("Keep exactly one local"));
        assert!(rendered.contains("does not support Pyroscope"));
        assert!(!rendered.contains("add `--format pyroscope`"));
    }
}
