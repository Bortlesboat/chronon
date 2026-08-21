//! `chronon run --perf` CLI glue.

mod diagnostics;
mod progress;
mod stats;

use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use chronon_perf::PerfRunOptions;
use chronon_python_engine::runtime::{
    detect_live_python_version, detect_python_version_from_executable, DetectedPythonVersion,
};
use colored::Colorize;

use crate::cli::output::{
    ensure_process_exists, fatal_with, symbols, write_status_line, CliDiagnostic,
};
use crate::cli::PythonVersion;
use crate::profiler::perf::{collector_factory, PerfCollectorRequest, PerfOutput};

use diagnostics::{
    is_replay_cancelled, perf_error_diagnostic, replay_cancelled, warn_if_python_perf_map_missing,
    warn_if_rate_clamped, warn_kernel_unavailable,
};
use progress::{perf_progress_callback, perf_replay_progress_callback};
use stats::finish_perf_run;

#[cfg(test)]
use diagnostics::{high_perf_loss_diagnostic, zero_perf_samples_diagnostic};
#[cfg(test)]
use stats::perf_stats_json_value;

use super::{format_command, RunConfig};

pub(super) fn run_attach(pid: i32, running: Arc<AtomicBool>, config: &RunConfig) -> ExitCode {
    let pid = chronon_perf::thread_group_id(pid);
    ensure_process_exists(pid);
    warn_if_python_perf_map_missing(pid);

    print_attaching(pid);
    super::session::print_profiling_banner(config.duration, config.rate);
    print_perf_mode_banner(config);
    warn_if_rate_clamped(config);

    let options = match options_from_config(config) {
        Ok(options) => options,
        Err(diagnostic) => fatal_with(diagnostic),
    };
    let python_version = detect_live_python_version(pid)
        .and_then(python_version_tuple)
        .unwrap_or_default();
    let capture_metadata = match super::build_capture_metadata(pid, config) {
        Ok(metadata) => metadata,
        Err(diagnostic) => fatal_with(diagnostic),
    };
    let collector_factory =
        collector_factory(collector_request(config, python_version, capture_metadata));
    let result = chronon_perf::run_attach(pid, running, options, collector_factory);

    match result {
        Ok(outcome) => {
            finish_perf_run(config, outcome);
            ExitCode::SUCCESS
        }
        Err(err) if is_replay_cancelled(err.as_ref()) => replay_cancelled(),
        Err(err) => fatal_with(perf_error_diagnostic(err, config.opts.capture.kernel())),
    }
}

pub(super) fn run_spawn(
    command: &[String],
    running: Arc<AtomicBool>,
    config: &RunConfig,
) -> ExitCode {
    write_status_line(format_args!(
        "{} Running: {}",
        symbols::BULLET.cyan(),
        format_command(command).yellow().bold()
    ));
    super::session::print_profiling_banner(config.duration, config.rate);
    print_perf_mode_banner(config);
    warn_if_rate_clamped(config);

    let options = match options_from_config(config) {
        Ok(options) => options,
        Err(diagnostic) => fatal_with(diagnostic),
    };
    let python_version = command
        .first()
        .and_then(|program| detect_python_version_from_executable(program))
        .and_then(python_version_tuple)
        .unwrap_or_default();
    let result = chronon_perf::run_spawn_with_target(command, running, options, |pid, _options| {
        print_attaching(pid);
        let capture_metadata = super::build_capture_metadata(pid, config)?;
        let collector_factory =
            collector_factory(collector_request(config, python_version, capture_metadata));
        Ok(((), collector_factory))
    });

    match result {
        Ok(outcome) => {
            let exit_code = exit_code_from_perf_status(outcome.exit_status);
            finish_perf_run(config, outcome);
            exit_code
        }
        Err(err) if is_replay_cancelled(err.as_ref()) => replay_cancelled(),
        Err(err) => fatal_with(perf_error_diagnostic(err, config.opts.capture.kernel())),
    }
}

fn exit_code_from_perf_status(exit_status: Option<chronon_perf::PerfExitStatus>) -> ExitCode {
    exit_status
        .and_then(chronon_perf::PerfExitStatus::exit_code)
        .map(|code| ExitCode::from(code as u8))
        .unwrap_or(ExitCode::SUCCESS)
}

pub(super) fn validate_spawn_command(
    command: &[String],
    requested_kernel: bool,
) -> Result<(), CliDiagnostic> {
    chronon_perf::preflight_spawn_command(command)
        .map_err(|err| perf_error_diagnostic(err, requested_kernel))
}

fn options_from_config(config: &RunConfig) -> Result<PerfRunOptions, CliDiagnostic> {
    perf_format(config.primary_format()).ok_or_else(|| {
        CliDiagnostic::error("`--perf` requires a local output format.").fix(
            "Choose one of flamegraph, binary, gecko, speedscope, chrometrace, or stackcollapse.",
        )
    })?;
    #[cfg(target_os = "linux")]
    crate::profiler::gsym_cache::start_for(
        config.opts.capture.native_symbols(),
        config.opts.capture.generates_gsym(),
    );

    Ok(PerfRunOptions {
        output: config.output.clone(),
        duration: config.duration.unwrap_or(Duration::ZERO),
        rate: config
            .rate
            .per_second()
            .map_or(0, std::num::NonZeroU64::get),
        include_kernel: config.opts.capture.kernel(),
        inherit_child_processes: config.subprocesses,
        native_stack_size: config
            .opts
            .capture
            .native_stack_size()
            .map(|value| u32::try_from(value.get().get()).unwrap_or(u32::MAX)),
        kernel_unavailable: Some(Arc::new(warn_kernel_unavailable)),
        progress: perf_progress_callback(config),
        replay_progress: perf_replay_progress_callback(config),
    })
}

fn collector_request(
    config: &RunConfig,
    python_version: (u8, u8, u8),
    capture_metadata: chronon_formats::collectors::CaptureMetadata,
) -> PerfCollectorRequest<'_> {
    PerfCollectorRequest {
        output: &config.output,
        format: perf_format(config.primary_format()).expect("perf output was validated"),
        binary_compression: config.opts.binary_compression_enabled(),
        gecko_skip_idle: config.opts.gecko_skip_idle,
        full_filenames: config.opts.full_filenames,
        show_python_runtime: config.opts.capture.show_python_runtime(),
        hide_importlib: config.opts.capture.hide_importlib(),
        python_version,
        capture_metadata,
    }
}

fn python_version_tuple(version: DetectedPythonVersion) -> Option<(u8, u8, u8)> {
    PythonVersion::try_from((version.major, version.minor, version.patch.unwrap_or(0)))
        .ok()
        .map(PythonVersion::as_tuple)
}

fn print_attaching(pid: i32) {
    write_status_line(format_args!(
        "{} Attaching to process {} (perf mode)...",
        symbols::BULLET.cyan(),
        pid.to_string().yellow().bold()
    ));
}

fn print_perf_mode_banner(config: &RunConfig) {
    let scope = if config.subprocesses {
        "sampling CPU time, subprocesses included"
    } else {
        "sampling CPU time"
    };
    write_status_line(format_args!(
        "{} Perf mode: {scope}",
        symbols::BULLET.blue()
    ));
}

fn perf_format(format: crate::cli::OutputFormat) -> Option<PerfOutput> {
    Some(match format {
        crate::cli::OutputFormat::Flamegraph => PerfOutput::Flamegraph,
        crate::cli::OutputFormat::Binary => PerfOutput::Binary,
        crate::cli::OutputFormat::Gecko => PerfOutput::Gecko,
        crate::cli::OutputFormat::Speedscope => PerfOutput::Speedscope,
        crate::cli::OutputFormat::Chrometrace => PerfOutput::Chrometrace,
        crate::cli::OutputFormat::Stackcollapse => PerfOutput::Stackcollapse,
        crate::cli::OutputFormat::Pyroscope => return None,
    })
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
