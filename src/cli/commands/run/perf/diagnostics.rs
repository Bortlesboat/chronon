//! Perf warnings, error mapping, and source-chain classification.

use std::process::ExitCode;

use colored::Colorize;

use crate::cli::output::{symbols, warn_with, write_status_line, CliDiagnostic};

use super::super::session::collector_finish_error_diagnostic;
use super::stats::percentage;
use super::RunConfig;

const HIGH_PERF_LOSS_PERCENT: u64 = 1;

pub(super) fn is_replay_cancelled(err: &(dyn std::error::Error + 'static)) -> bool {
    find_source::<chronon_perf::PerfReplayCancelled>(err).is_some()
}

pub(super) fn replay_cancelled() -> ExitCode {
    write_status_line(format_args!(
        "{} Perf replay interrupted by user",
        symbols::BULLET.yellow()
    ));
    ExitCode::from(130)
}

pub(super) fn warn_kernel_unavailable() {
    let paranoid = chronon_perf::perf_event_paranoid()
        .map(|value| format!(" (kernel.perf_event_paranoid = {value})"))
        .unwrap_or_default();
    warn_with(
        CliDiagnostic::warning("Kernel stacks are unavailable; capturing user stacks only.")
            .detail(format!(
                "The kernel rejected perf sampling with kernel frames enabled{paranoid}."
            ))
            .fix("Set `kernel.perf_event_paranoid` to 1 or lower, grant CAP_PERFMON, or pass `--kernel false` to opt out."),
    );
}

pub(super) fn warn_if_rate_clamped(config: &RunConfig) {
    let Ok(kernel_max) = chronon_perf::max_sample_rate() else {
        return;
    };
    if config
        .rate
        .per_second()
        .is_some_and(|rate| rate.get() > kernel_max)
    {
        warn_with(
            CliDiagnostic::warning(format!(
                "Requested rate {} exceeds the kernel limit; sampling at {}.",
                config.rate,
                super::super::config::format_rate(kernel_max)
            ))
            .detail(format!(
                "`kernel.perf_event_max_sample_rate` = {kernel_max}."
            ))
            .fix("Raise the sysctl if you need a faster rate."),
        );
    }
}

pub(super) fn high_perf_loss_diagnostic(
    outcome: &chronon_perf::PerfRunOutcome,
) -> Option<CliDiagnostic> {
    let lost = outcome.summary.lost_events;
    let total = outcome.summary.sample_events.saturating_add(lost);
    if lost == 0
        || total == 0
        || u128::from(lost) * 100 < u128::from(total) * u128::from(HIGH_PERF_LOSS_PERCENT)
    {
        return None;
    }

    Some(
        CliDiagnostic::warning(format!(
            "Linux perf dropped {lost} of {total} sampling events ({:.1}%).",
            percentage(lost, total)
        ))
        .detail(
            "The profile is valid, but it may underrepresent the busiest threads because the recorder could not drain events fast enough.",
        )
        .fix(
            "Lower `--rate`, profile fewer subprocesses, or reserve CPU capacity for Chronon.",
        ),
    )
}

pub(super) fn zero_perf_samples_diagnostic(
    outcome: &chronon_perf::PerfRunOutcome,
) -> CliDiagnostic {
    let mut diagnostic = CliDiagnostic::warning("Chronon did not collect any perf stack samples.");
    if outcome.summary.sample_events > 0
        || outcome.summary.samples > 0
        || outcome.replay.filtered_stack_samples > 0
    {
        diagnostic = diagnostic
            .detail(format!(
                "Perf recorded {} event(s), decoded {} sample(s), and filtered {} stack sample(s), but none produced output frames.",
                outcome.summary.sample_events,
                outcome.summary.samples,
                outcome.replay.filtered_stack_samples
            ))
            .fix("Check whether Python perf support is enabled, reduce `--native-stack-size` if stacks are truncated, or retry with `--show-stats` to inspect perf sample quality.");
    } else {
        diagnostic = diagnostic
            .detail("Perf mode samples CPU time only, so a target that was idle, sleeping, or blocked the whole run produces no samples.")
            .fix("Profile without `--perf` for wall-clock sampling of idle targets, or use a longer duration to catch short bursts of activity.");
    }
    diagnostic
}

pub(super) fn perf_error_diagnostic(
    err: Box<dyn std::error::Error + Send + Sync>,
    requested_kernel: bool,
) -> CliDiagnostic {
    perf_error_diagnostic_for_outputs(err, requested_kernel, true, false)
}

pub(super) fn perf_run_error_diagnostic(
    err: Box<dyn std::error::Error + Send + Sync>,
    config: &RunConfig,
) -> CliDiagnostic {
    perf_error_diagnostic_for_outputs(
        err,
        config.opts.capture.kernel(),
        config
            .formats
            .iter()
            .any(|format| format.writes_local_file()),
        config.has_format(crate::cli::OutputFormat::Pyroscope),
    )
}

pub(super) fn perf_error_diagnostic_for_outputs(
    err: Box<dyn std::error::Error + Send + Sync>,
    requested_kernel: bool,
    writes_local: bool,
    streams_pyroscope: bool,
) -> CliDiagnostic {
    let err = match err.downcast::<CliDiagnostic>() {
        Ok(diagnostic) => return *diagnostic,
        Err(err) => err,
    };
    if let Some(command_err) = find_source::<chronon_perf::PerfCommandError>(err.as_ref()) {
        let cause = std::error::Error::source(command_err)
            .map_or_else(|| err.to_string(), ToString::to_string);
        return CliDiagnostic::error(format!(
            "Chronon couldn't start `{}`.",
            command_err.program()
        ))
        .cause(cause)
        .fix("Check the command path, executable permissions, and any required environment.");
    }
    if let Some(output_err) = find_source::<chronon_perf::PerfOutputError>(err.as_ref()) {
        if let Some(io_err) = find_source::<std::io::Error>(output_err) {
            return collector_finish_error_diagnostic(
                writes_local,
                streams_pyroscope,
                output_err.output(),
                io_err,
            );
        }
        return CliDiagnostic::error(format!(
            "Chronon collected samples, but couldn't write `{}`.",
            output_err.output()
        ))
        .cause(output_err.to_string())
        .fix("Check the output path and retry with a writable destination.");
    }
    if is_process_gone_error(err.as_ref()) {
        return CliDiagnostic::error("The target process exited before Chronon could attach.")
            .cause(err.to_string())
            .fix("Retry while the process is still running, or launch it under `chronon run --perf -- <command>`.");
    }
    if is_perf_resource_error(err.as_ref()) {
        return CliDiagnostic::error("Chronon could not allocate Linux perf recording resources.")
            .cause(err.to_string())
            .detail(
                "Perf setup needs kernel buffers, memory-lock budget, and file descriptors for the target processes.",
            )
            .fix(
                "Lower `--native-stack-size`, reduce the profiled process tree, raise file-descriptor limits, or free memory before retrying.",
            );
    }
    if is_permission_error(err.as_ref()) {
        let paranoid = chronon_perf::perf_event_paranoid()
            .map(|value| format!(" (kernel.perf_event_paranoid = {value})"))
            .unwrap_or_default();
        let mut diagnostic =
            CliDiagnostic::error("Chronon does not have permission to use Linux perf.")
                .cause(err.to_string())
                .detail(format!("The kernel denied perf event setup{paranoid}."))
                .detail(
                    "Even at lower paranoid levels, unprivileged runs are usually blocked by the \
                     perf ring-buffer memory-lock budget (`kernel.perf_event_mlock_kb`).",
                );
        if requested_kernel {
            diagnostic = diagnostic.detail(
                "If only kernel stacks are blocked, `--kernel false` avoids the kernel-frame request and still collects user-space stacks.",
            );
        }
        let fix = if requested_kernel {
            "Set `kernel.perf_event_paranoid` to -1 \
             (`sudo sysctl kernel.perf_event_paranoid=-1`), run as root, grant \
             CAP_PERFMON, raise `kernel.perf_event_mlock_kb`, lower \
             `--native-stack-size`, or retry with `--kernel false` for user-space stacks only."
        } else {
            "Set `kernel.perf_event_paranoid` to -1 \
             (`sudo sysctl kernel.perf_event_paranoid=-1`), run as root, or grant \
             CAP_PERFMON. If the failure is the perf ring-buffer memory-lock budget, raise \
             `kernel.perf_event_mlock_kb` or lower `--native-stack-size`."
        };
        return diagnostic.fix(fix);
    }
    CliDiagnostic::error("Chronon perf mode stopped before it could finish cleanly.")
        .cause(err.to_string())
        .fix("Retry with a lower rate if the target is under heavy load.")
}

fn find_source<'a, E: std::error::Error + 'static>(
    err: &'a (dyn std::error::Error + 'static),
) -> Option<&'a E> {
    chronon_process::error_chain(err).find_map(|err| err.downcast_ref::<E>())
}

fn is_permission_error(err: &(dyn std::error::Error + 'static)) -> bool {
    chronon_process::error_chain(err).any(|err| {
        err.downcast_ref::<std::io::Error>()
            .is_some_and(|io_err| io_err.kind() == std::io::ErrorKind::PermissionDenied)
    })
}

fn is_process_gone_error(err: &(dyn std::error::Error + 'static)) -> bool {
    chronon_process::error_chain(err).any(|err| {
        err.downcast_ref::<std::io::Error>()
            .is_some_and(|io_err| io_err.raw_os_error() == Some(libc::ESRCH))
    })
}

fn is_perf_resource_error(err: &(dyn std::error::Error + 'static)) -> bool {
    chronon_process::error_chain(err).any(|err| {
        err.downcast_ref::<std::io::Error>().is_some_and(|io_err| {
            matches!(
                io_err.raw_os_error(),
                Some(libc::ENOMEM | libc::EMFILE | libc::ENFILE)
            )
        })
    })
}

pub(super) fn warn_if_python_perf_map_missing(pid: i32) {
    use chronon_python_engine::startup::linux;
    let executable_is_python =
        linux::classify_process_executable(pid).is_ok_and(|kind| kind.is_python_binary());
    let has_loaded_libpython = linux::process_has_loaded_libpython(pid).unwrap_or(false);
    if !executable_is_python && !has_loaded_libpython {
        return;
    }

    let path = chronon_perf::python_perf_map_path(pid);
    if path.exists() {
        return;
    }

    warn_with(
        CliDiagnostic::warning(format!(
            "Python perf map `{}` was not found.",
            path.display()
        ))
        .detail("Perf attach mode can only resolve Python frames when the running Python process already has perf support enabled.")
        .fix(format!(
            "Start the target with `-X perf` or `{}`=1, then attach again.",
            chronon_perf::PYTHON_PERF_SUPPORT_ENV
        )),
    );
}
