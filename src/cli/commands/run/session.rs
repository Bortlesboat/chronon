//! Profiling session orchestration.
//!
//! Owns the lifecycle of a single profiling run: prints the banner, builds a
//! collector, runs the sampling loop, writes output, and optionally prints
//! error statistics.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use colored::Colorize;

use chronon_formats::collectors::Collector;

use crate::cli::collector_factory;
use crate::cli::commands::replay::{run_merge_from_bundle_dir, MergeReplayOptions};
use crate::cli::merge_bundle::{
    build_manifest_from_bundle, ensure_bundle_dir, manifest_has_replayable_samples,
    reset_bundle_dir, spool_path_for_process, write_manifest, write_process_metadata,
    ProcessMetadata,
};
use crate::cli::output::{
    current_ui_verbosity, fatal_with, internal_subprocess_profiler_active,
    output_write_error_diagnostic, pid_program_name, symbols, warn_with, write_status_line,
    write_summary_line, CliDiagnostic, UiVerbosity,
};
use crate::cli::stats_output::{
    print_failed_sample_stats, print_sampling_stats_summary, print_unwinder_stats_summary,
    ImpactMetrics, SamplingCounts, SamplingStatsSummary,
};
use crate::cli::unwinder::{InitUnwinder, InitializedAnyUnwinder};
use crate::control::{self, ControlCommand};

use super::config::{calculate_sample_interval, format_rate};
use super::lifecycle::start_subprocess_tracker;
use super::sampling::{sample_loop, SampleLoopContext, SampleLoopResult, SampleTiming};
use super::RunConfig;

/// Microseconds per second for interval calculations.
const MICROS_PER_SECOND: u64 = 1_000_000;

/// Runtime state for an active profiling session.
pub(super) struct ProfilingSession<'a> {
    pid: i32,
    target_rate: u64,
    running: Arc<AtomicBool>,
    config: &'a RunConfig,
}

impl<'a> ProfilingSession<'a> {
    /// Create a new session from a target PID, rate, interrupt flag, and config.
    pub(super) fn new(
        pid: i32,
        target_rate: u64,
        running: Arc<AtomicBool>,
        config: &'a RunConfig,
    ) -> Self {
        Self {
            pid,
            target_rate,
            running,
            config,
        }
    }
}

/// Print a one-line banner showing the profiling duration and sample rate.
pub(super) fn print_profiling_banner(duration: u64, target_rate: u64) {
    if internal_subprocess_profiler_active() {
        return;
    }

    let rate_msg = if target_rate > 0 {
        format!(" at {}", format_rate(target_rate))
    } else {
        " at max speed".to_string()
    };

    if duration > 0 {
        write_status_line(format_args!(
            "{} Profiling for {} seconds{} (Ctrl-C to stop early)...",
            symbols::BULLET.blue(),
            duration.to_string().yellow().bold(),
            rate_msg.cyan()
        ));
    } else {
        write_status_line(format_args!(
            "{} Profiling{} until Ctrl-C...",
            symbols::BULLET.blue(),
            rate_msg.cyan()
        ));
    }
}

/// Run a complete profiling session for an attach target: optionally start
/// subprocess tracking, run the sampling loop, and clean up.
///
/// # Errors
///
/// Returns an error message if the profiling loop or output finalization fails.
pub(super) fn run_profiling_session(
    unwinder: &mut InitializedAnyUnwinder,
    session: &ProfilingSession<'_>,
) -> Result<(), CliDiagnostic> {
    if session.config.merge_output.is_some() && !internal_subprocess_profiler_active() {
        prepare_fresh_merge_bundle(session)?;
    }

    let tracker_handle = if session.config.subprocesses {
        start_subprocess_tracker(session.pid, session.running.clone(), session.config)
    } else {
        None
    };

    let result = run_profiling_loop(unwinder, session);
    drop(tracker_handle);
    result?;

    if session.config.merge_output.is_some() && !internal_subprocess_profiler_active() {
        finalize_merged_output(session)?;
    }

    Ok(())
}

fn prepare_fresh_merge_bundle(session: &ProfilingSession<'_>) -> Result<(), CliDiagnostic> {
    let Some(bundle_dir) = session.config.bundle_dir.as_ref() else {
        return Ok(());
    };

    reset_bundle_dir(bundle_dir).map_err(|err| {
        CliDiagnostic::error("Chronon couldn't prepare a fresh merged replay bundle directory.")
            .cause(err.to_string())
            .fix("Check the output path and directory permissions, then retry.")
    })
}

pub(super) fn write_quiet_run_success(output: &str) {
    if internal_subprocess_profiler_active() || current_ui_verbosity() != UiVerbosity::Quiet {
        return;
    }

    write_summary_line(format_args!(
        "{} Wrote profile to {}",
        symbols::BULLET.green(),
        output.cyan().bold()
    ));
}

/// Build a collector, run the sampling loop, finalize output, and optionally
/// print error statistics.
///
/// This is the inner profiling driver shared by both attach and spawn paths.
///
/// # Errors
///
/// Returns an error message if collector creation, sampling, or output writing fails.
pub(super) fn run_profiling_loop(
    unwinder: &mut InitializedAnyUnwinder,
    session: &ProfilingSession<'_>,
) -> Result<(), CliDiagnostic> {
    let (collector_output, collector_format) = if session.config.merge_output.is_some() {
        let bundle_dir = session
            .config
            .bundle_dir
            .as_ref()
            .expect("merge output requires bundle dir");
        let spool = spool_path_for_process(bundle_dir, session.pid)
            .to_string_lossy()
            .into_owned();
        (spool, crate::cli::OutputFormat::Binary)
    } else {
        (session.config.output.clone(), session.config.format)
    };
    let start_time = Instant::now();
    let start_timestamp_us = u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros(),
    )
    .unwrap_or(u64::MAX);
    let sample_interval_us = MICROS_PER_SECOND
        .checked_div(session.target_rate)
        .unwrap_or(0);
    let python_version = unwinder.python_version().into();
    let opcode_plan = collector_factory::plan_opcode_labels(
        collector_format,
        python_version,
        session.config.opts.capture.opcodes,
    );
    if let Some(message) = opcode_plan.warning.as_deref() {
        warn_with(CliDiagnostic::warning(message));
    }

    let collector_ctx = collector_factory::CollectorContext {
        format: collector_format,
        pid: session.pid,
        output: &collector_output,
        python_version,
        start_timestamp_us,
        sample_interval_us,
    };
    let mut collector = collector_factory::build_run_collector(
        &collector_ctx,
        &session.config.opts,
        opcode_plan.labels,
    )
    .unwrap_or_else(|err| {
        fatal_with(
            CliDiagnostic::error("Chronon couldn't create the requested output collector.")
                .cause(err)
                .fix("Check the requested format and output path, then retry."),
        )
    });

    write_process_bundle_metadata_if_needed(session, &collector_output)?;

    let end_duration = if session.config.duration > 0 {
        Some(Duration::from_secs(session.config.duration))
    } else {
        None
    };

    let timing = SampleTiming {
        start_time,
        start_timestamp_us,
        end_duration,
        sample_interval: calculate_sample_interval(session.target_rate),
    };
    let mut control_channel = session.config.control.as_ref().map(|spec| {
        let channel = control::parse_control_spec(spec).unwrap_or_else(|err| {
            fatal_with(
                CliDiagnostic::error("Chronon couldn't create the control channel.")
                    .cause(err.to_string())
                    .fix("Check the control-channel path/spec and make sure the directory exists."),
            )
        });
        write_status_line(format_args!(
            "{} Control channel listening on {}",
            symbols::BULLET.cyan(),
            channel.path().display()
        ));
        channel
    });

    let result = sample_loop(
        unwinder,
        collector.as_mut(),
        SampleLoopContext {
            timing: &timing,
            running: &session.running,
            show_stats: session.config.show_stats,
            control: control_channel.as_mut(),
            snapshot_output_base: if session.config.merge_output.is_some()
                && !internal_subprocess_profiler_active()
            {
                None
            } else {
                Some(&collector_output)
            },
        },
    )
    .map_err(|err| {
        CliDiagnostic::error("Profiling stopped before Chronon could finish cleanly.")
            .cause(err)
            .fix("Check the diagnostic above, then retry with a lower rate or a simpler output format if needed.")
    })?;
    let sample_count = collector.sample_count();
    let elapsed_secs = start_time.elapsed().as_secs_f64();
    crate::telemetry::record_run_efficiency(crate::telemetry::RunEfficiency {
        samples: sample_count,
        iterations: result.total_attempts,
        errors: result.error_count,
        elapsed_secs,
        target_rate: session.target_rate,
    });

    let finalize_result = finalize_output(
        collector,
        &result,
        elapsed_secs,
        &collector_output,
        session.config.show_stats,
    );
    if result.stop_via_control {
        if let Some(ctl) = control_channel.as_mut() {
            match &finalize_result {
                Ok(()) => ctl.respond_ok(ControlCommand::Stop, None),
                Err(err) => {
                    let err_message = err.to_string();
                    ctl.respond_err(ControlCommand::Stop, &err_message);
                }
            }
        }
    }
    finalize_result?;

    if session.config.show_stats {
        print_stats(unwinder, &result, sample_count, elapsed_secs);
    }

    Ok(())
}

/// Print summary and write the collected profile to disk.
fn finalize_output(
    collector: Box<dyn Collector>,
    loop_result: &SampleLoopResult,
    elapsed_secs: f64,
    output: &str,
    show_stats: bool,
) -> Result<(), CliDiagnostic> {
    let sample_count = collector.sample_count();
    let internal_subprocess = internal_subprocess_profiler_active();
    if !internal_subprocess {
        write_status_line(format_args!(""));
        if show_stats {
            write_status_line(format_args!(
                "{} Collected {} samples over {} iterations ({} errors, {:.1}%) in {:.1}s",
                symbols::BULLET.green(),
                sample_count.to_string().cyan().bold(),
                loop_result.total_attempts.to_string().cyan(),
                loop_result.error_count.to_string().yellow(),
                loop_result.error_percentage(),
                elapsed_secs
            ));
        } else {
            write_status_line(format_args!(
                "{} Collected {} samples in {:.1}s",
                symbols::BULLET.green(),
                sample_count.to_string().cyan().bold(),
                elapsed_secs
            ));
        }
    }

    if sample_count == 0 {
        if !internal_subprocess {
            warn_with(
                CliDiagnostic::warning("Chronon did not collect any stack samples.")
                    .fix("Check that the target stayed alive long enough and try a longer duration or a lower sample rate."),
            );
        }
        collector
            .finish(output)
            .map_err(|err| output_write_error_diagnostic(output, &err))?;
        return Ok(());
    }

    if !internal_subprocess {
        write_status_line(format_args!(
            "{} Writing to {}...",
            symbols::BULLET.blue(),
            output.cyan().bold()
        ));
    }

    collector
        .finish(output)
        .map_err(|err| output_write_error_diagnostic(output, &err))?;

    if !internal_subprocess {
        write_status_line(format_args!(
            "{} {} written successfully!",
            symbols::BULLET.green(),
            output.cyan().bold()
        ));
    }

    Ok(())
}

fn write_process_bundle_metadata_if_needed(
    session: &ProfilingSession<'_>,
    collector_output: &str,
) -> Result<(), CliDiagnostic> {
    let Some(bundle_dir) = session.config.bundle_dir.as_ref() else {
        return Ok(());
    };

    ensure_bundle_dir(bundle_dir).map_err(|err| {
        CliDiagnostic::error("Chronon couldn't create the merged replay bundle directory.")
            .cause(err.to_string())
            .fix("Check the output path and directory permissions, then retry.")
    })?;

    let metadata = ProcessMetadata {
        pid: session.pid,
        display_name: pid_program_name(session.pid),
    };

    write_process_metadata(std::path::Path::new(collector_output), &metadata).map_err(|err| {
        CliDiagnostic::error("Chronon couldn't write subprocess metadata for merged replay.")
            .cause(err.to_string())
            .fix("Check the output directory permissions and retry.")
    })
}

fn finalize_merged_output(session: &ProfilingSession<'_>) -> Result<(), CliDiagnostic> {
    let bundle_dir = session
        .config
        .bundle_dir
        .as_ref()
        .expect("merge output requires bundle dir");
    let manifest =
        build_manifest_from_bundle(bundle_dir, Some(&session.config.output)).map_err(|err| {
            CliDiagnostic::error("Chronon couldn't assemble the merged replay bundle.")
                .cause(err.to_string())
                .fix("Check that the binary spool files still exist and retry.")
        })?;
    write_manifest(bundle_dir, &manifest).map_err(|err| {
        CliDiagnostic::error("Chronon couldn't write the merged replay manifest.")
            .cause(err.to_string())
            .fix("Check the bundle directory permissions and retry.")
    })?;

    if manifest.processes.is_empty() {
        warn_with(
            CliDiagnostic::warning(
                "Chronon kept the merge bundle, but no subprocess spools were found.",
            )
            .detail(format!("Bundle: {}", bundle_dir.display()))
            .fix("No merged profile was written because the profiling run collected zero samples. Re-run the workload or reduce the profiling load."),
        );
        return Ok(());
    }

    let has_replayable_samples =
        manifest_has_replayable_samples(bundle_dir, &manifest).map_err(|err| {
            CliDiagnostic::error("Chronon couldn't inspect the merged replay bundle contents.")
                .cause(err.to_string())
                .fix("Check that the bundle files are readable and retry.")
        })?;
    if !has_replayable_samples {
        warn_with(
            CliDiagnostic::warning(
                "Chronon kept the merge bundle, but every subprocess spool was empty.",
            )
            .detail(format!("Bundle: {}", bundle_dir.display()))
            .fix("No merged profile was written because the profiling run collected zero samples. Re-run the workload or reduce the profiling load."),
        );
        return Ok(());
    }

    write_status_line(format_args!(
        "{} Merging subprocess spools from {}...",
        symbols::BULLET.blue(),
        bundle_dir.display().to_string().cyan().bold()
    ));

    run_merge_from_bundle_dir(
        bundle_dir,
        session.config.format,
        &session.config.output,
        session.config.opts.capture.opcodes,
        &MergeReplayOptions {
            gecko_skip_idle: session.config.opts.gecko_skip_idle,
            full_filenames: session.config.opts.full_filenames,
        },
    );

    Ok(())
}

/// Print benchmark-style sampling metrics, then unwinder and failed-sample statistics.
fn print_stats(
    unwinder: &InitializedAnyUnwinder,
    loop_result: &SampleLoopResult,
    sample_count: u64,
    elapsed_secs: f64,
) {
    if internal_subprocess_profiler_active() {
        return;
    }

    let summary = SamplingStatsSummary::profiling_run(
        "Profiling Statistics",
        elapsed_secs,
        SamplingCounts {
            total_attempts: loop_result.total_attempts,
            successful_count: loop_result.successful_attempts,
            failed_count: loop_result.error_count,
        },
        sample_count,
        loop_result.total_work_time_secs,
        ImpactMetrics::from_stats(unwinder.get_stats(), true),
    );
    print_sampling_stats_summary(&summary);

    if let Ok(stats) = unwinder.get_stats() {
        print_unwinder_stats_summary(unwinder);
        print_failed_sample_stats(stats, sample_count);
    }
}
