//! Profiling session orchestration.
//!
//! Owns the lifecycle of a single profiling run: prints the banner, builds a
//! collector, runs the sampling loop, writes output, and optionally prints
//! error statistics.

use serde_json::json;
use std::io::Write;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use colored::Colorize;

use chronon_formats::collectors::FrameFilters;

use crate::cli::commands::replay::{run_merge_from_bundle, MergeBundleOutcome};
use crate::cli::control_transport::{self as control, ControlCommand};
use crate::cli::output::{
    fatal_with, internal_subprocess_profiler_active, output_write_error_diagnostic,
    pyroscope_upload_error_diagnostic, symbols, target_error_diagnostic, warn_with,
    write_profile_summary, write_status_line, write_summary_line, CliDiagnostic,
};
use crate::cli::stats_output::{
    failed_sample_stats_json, print_failed_sample_stats, print_sampling_stats_summary,
    print_unwinder_stats_summary, sampling_stats_summary_json, unwinder_stats_summary_json,
    FailedSampleSummary, ImpactMetrics, SamplingCounts, SamplingStatsSummary, UnwinderStatsSummary,
};
use crate::cli::unwinder::{InitUnwinder, InitializedAnyUnwinder};
#[cfg(target_os = "linux")]
use crate::cli::ProfileMode;
use crate::cli::{OutputFormat, StatsFormat};
use crate::profiler::collector;
use crate::profiler::run::native_pipeline::{NativePipeline, NativePipelineError};
use crate::profiler::run::sampling::SamplingCollector;
use crate::profiler::run::session as profiler_session;

use super::config::{calculate_sample_interval, SampleRate};
use super::lifecycle::{bundle_dir_create_error, start_subprocess_tracker};
use super::sampling::{
    sample_loop, SampleLoopContext, SampleLoopResult, SampleTiming, SnapshotSink,
};
use super::{BundleConfig, RunConfig};

/// Runtime state for an active profiling session.
pub(super) struct ProfilingSession<'a> {
    pid: i32,
    running: Arc<AtomicBool>,
    config: &'a RunConfig,
}

impl<'a> ProfilingSession<'a> {
    /// Create a new session from a target PID, interrupt flag, and config.
    pub(super) fn new(pid: i32, running: Arc<AtomicBool>, config: &'a RunConfig) -> Self {
        Self {
            pid,
            running,
            config,
        }
    }
}

/// Print a one-line banner showing the profiling duration and per-thread sample rate.
pub(super) fn print_profiling_banner(duration: Option<Duration>, target_rate: SampleRate) {
    if internal_subprocess_profiler_active() {
        return;
    }

    let rate_msg = match target_rate {
        SampleRate::Unlimited => " at max speed".to_string(),
        SampleRate::PerSecond(_) => format!(" at {target_rate}/thread"),
    };

    if let Some(duration) = duration {
        write_status_line(format_args!(
            "{} Profiling for {}{} (Ctrl-C to stop early)...",
            symbols::BULLET.blue(),
            format!("{duration:?}").yellow().bold(),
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
    let merge_root = session
        .config
        .bundle
        .as_ref()
        .filter(|bundle| bundle.is_merge_root());

    if let Some(bundle) = merge_root {
        profiler_session::prepare_merge_bundle(bundle.bundle_dir()).map_err(|err| {
            CliDiagnostic::error("Chronon couldn't prepare a fresh merged replay bundle directory.")
                .cause(err.to_string())
                .fix("Check the output path and directory permissions, then retry.")
        })?;
    }

    let mut tracker_handle = if session.config.subprocesses {
        start_subprocess_tracker(session.pid, session.running.clone(), session.config)
    } else {
        None
    };

    let result = run_profiling_loop(unwinder, session, tracker_handle.as_mut());
    drop(tracker_handle);
    // Children remove their sockets; the parent owns the directory.
    if session.config.control.is_some() && session.config.subprocesses {
        let _ = std::fs::remove_dir_all(crate::subprocess_tracker::child_control_dir());
    }
    result?;

    if let Some(bundle) = merge_root {
        finalize_merged_output(session, bundle)?;
    }

    Ok(())
}

/// Build a collector, run the sampling loop, finalize output, and optionally
/// print error statistics.
///
/// This is the inner profiling driver shared by both attach and spawn paths.
///
/// # Errors
///
/// Returns an error message if collector creation, sampling, or output writing fails.
fn run_profiling_loop(
    unwinder: &mut InitializedAnyUnwinder,
    session: &ProfilingSession<'_>,
    tracker: Option<&mut super::lifecycle::TrackerGuard>,
) -> Result<(), CliDiagnostic> {
    let output_plan = profiler_session::SessionOutputPlan::new(
        session.pid,
        &session.config.output,
        session.config.bundle.as_ref(),
    );
    let merge_root_bundle_dir = output_plan.merge_root_bundle_dir();
    let merge_formats = [OutputFormat::Binary];
    let collector_formats: &[OutputFormat] = if merge_root_bundle_dir.is_some() {
        &merge_formats
    } else {
        &session.config.formats
    };
    let collector_format = OutputFormat::primary(collector_formats);
    let prepared = match profiler_session::prepare_run_collector(
        session.pid,
        &output_plan,
        session.config.rate.per_second(),
        unwinder,
        collector_formats.iter().copied().map(Into::into),
        collector_format.into(),
        || collector::RunCollectorOptions {
            filters: FrameFilters {
                python_runtime: session.config.opts.capture.filters_python_runtime(),
                importlib: session.config.opts.capture.hide_importlib(),
            },
            binary_compression: session.config.opts.binary_compression_enabled(),
            gecko_skip_idle: session.config.opts.gecko_skip_idle,
            full_filenames: session.config.opts.full_filenames,
            pyroscope: session.config.opts.pyroscope.clone(),
            profiling_mode: session.config.opts.capture.mode().to_profiling_mode(),
            native_only: session.config.opts.capture.native_only(),
        },
        session.config.opts.capture.opcodes(),
        &mut |message| warn_with(CliDiagnostic::warning(message)),
    ) {
        Ok(prepared) => prepared,
        Err(profiler_session::PrepareRunCollectorError::Clock(
            profiler_session::SessionClockError::BeforeEpoch(source),
        )) => {
            return Err(CliDiagnostic::error(
                "Chronon could not determine the profile start timestamp.",
            )
            .cause(source.to_string()));
        }
        Err(profiler_session::PrepareRunCollectorError::Clock(
            profiler_session::SessionClockError::TimestampOutOfRange(source),
        )) => {
            return Err(CliDiagnostic::error(
                "The profile start timestamp exceeds the supported range.",
            )
            .cause(source.to_string()));
        }
        Err(profiler_session::PrepareRunCollectorError::PythonVersion(source)) => {
            return Err(CliDiagnostic::error(
                "Chronon could not represent the target Python version.",
            )
            .cause(source.to_string()));
        }
        Err(profiler_session::PrepareRunCollectorError::Collector(source)) => {
            fatal_with(collector_creation_diagnostic(source, collector_format))
        }
    };

    let capture_metadata = super::build_capture_metadata(session.pid, session.config)?;
    let profiler_session::PreparedRunCollector { clock, collector } = prepared;
    #[cfg(target_os = "linux")]
    let weighted_deferred = matches!(
        session.config.opts.capture.mode(),
        ProfileMode::Wall | ProfileMode::All
    );
    #[cfg(not(target_os = "linux"))]
    let weighted_deferred = false;
    let mut collector = match collector {
        profiler_session::PreparedCollector::Inline(mut collector) => {
            collector.set_capture_metadata(&capture_metadata);
            SamplingCollector::Inline(collector)
        }
        profiler_session::PreparedCollector::Deferred(prepared) => {
            let (request, setup) = *prepared;
            let (pipeline, warning) =
                NativePipeline::start(request, setup, capture_metadata.clone(), weighted_deferred)
                    .map_err(|error| native_pipeline_start_diagnostic(error, collector_format))?;
            if let Some(warning) = warning {
                warn_with(CliDiagnostic::warning(warning));
            }
            SamplingCollector::Deferred(pipeline)
        }
    };
    profiler_session::install_capture_metadata(&output_plan, session.pid, &capture_metadata)
        .map_err(|error| match error {
            profiler_session::BundleProcessMetadataError::EnsureBundle(source) => {
                bundle_dir_create_error(source)
            }
            profiler_session::BundleProcessMetadataError::WriteMetadata(source) => {
                CliDiagnostic::error(
                    "Chronon couldn't write subprocess metadata for merged replay.",
                )
                .cause(source.to_string())
                .fix("Check the output directory permissions and retry.")
            }
        })?;

    let start_time = clock.started_at;
    let start_timestamp_us = clock.start_timestamp_us;

    let timing = SampleTiming {
        start_time,
        start_timestamp_us,
        end_duration: session.config.duration,
        sample_interval: calculate_sample_interval(session.config.rate),
    };
    let mut control_channel = session.config.control.as_ref().map(|spec| {
        let channel = control::parse_control_spec(spec).unwrap_or_else(|err| {
            fatal_with(
                CliDiagnostic::error("Chronon couldn't create the control channel.")
                    .cause(err.to_string())
                    .fix("Check the control-channel path/spec and make sure the directory exists."),
            )
        });
        if !internal_subprocess_profiler_active() {
            write_status_line(format_args!(
                "{} Control channel listening on {}",
                symbols::BULLET.cyan(),
                channel.path().display()
            ));
        }
        channel
    });

    // Each subprocess profiler exposes a socket here for snapshot fan-out.
    let child_control_dir = (session.config.control.is_some() && session.config.subprocesses)
        .then(crate::subprocess_tracker::child_control_dir);

    // Keep these owners outside SampleLoopContext so the snapshot sink can borrow.
    let snap_spool = output_plan.snapshot_spool(session.pid);
    let merge_snapshotter = output_plan.merge_snapshotter(&session.config.output, |bundle| {
        (
            session.config.primary_format().into(),
            session.config.opts.capture.opcodes(),
            profiler_session::merge_replay_options(
                bundle,
                session.config.opts.capture.hide_importlib(),
                session.config.opts.gecko_skip_idle,
                session.config.opts.full_filenames,
                session.config.opts.binary_compression_enabled(),
            ),
        )
    });
    let snapshot_sink = match snap_spool.as_deref() {
        Some(spool) => SnapshotSink::Merge {
            spool,
            root: merge_snapshotter.as_ref(),
        },
        None => SnapshotSink::Direct {
            output_base: output_plan.collector_output(),
        },
    };

    let result = sample_loop(
        unwinder,
        &mut collector,
        SampleLoopContext {
            timing: &timing,
            running: &session.running,
            show_stats: session.config.stats_format.is_some(),
            #[cfg(target_os = "linux")]
            defer_weighted_samples: weighted_deferred,
            control: control_channel.as_mut(),
            snapshot: snapshot_sink,
            child_control_dir: child_control_dir.as_deref(),
            attach: session.config.opts.capture.attach_options(),
        },
    );
    let elapsed_secs = start_time.elapsed().as_secs_f64();
    #[cfg(target_os = "linux")]
    let mut release_error = None;
    let mut release_stops = || {
        #[cfg(target_os = "linux")]
        if let Err(error) = unwinder.release_outstanding_stops() {
            release_error.get_or_insert(error);
        }
    };
    release_stops();
    if let Some(tracker) = tracker {
        tracker.shutdown_while_waiting(&mut release_stops);
    }
    let completion = result.as_ref().ok().map(|_| match &mut collector {
        SamplingCollector::Inline(_) => Ok(None),
        SamplingCollector::Deferred(pipeline) => {
            let stats = pipeline.drain(&mut release_stops);
            stats.map(Some).map_err(|error| {
                CliDiagnostic::error("Chronon couldn't finish native sample processing.")
                    .cause(error.to_string())
            })
        }
    });
    #[cfg(target_os = "linux")]
    let detach_result = unwinder.detach().map_err(|error| {
        CliDiagnostic::error("Chronon couldn't detach from the profiled process.")
            .cause(error.to_string())
    });
    let mut result = result?;
    #[cfg(target_os = "linux")]
    detach_result?;
    let native_stats =
        completion.expect("completion is present after a successful sampling loop")?;
    let sample_count = collector.sample_count();
    #[cfg(target_os = "linux")]
    if let Some(error) = release_error {
        return Err(
            CliDiagnostic::error("Chronon couldn't release a delayed thread stop.")
                .cause(error.to_string()),
        );
    }
    if let Some(stats) = native_stats {
        let failed_iterations = stats.failed_iterations();
        result.successful_attempts = result.successful_attempts.saturating_sub(failed_iterations);
        result.error_count = result.error_count.saturating_add(failed_iterations);
        result.total_work_time_secs += stats.processing_time_secs();
        unwinder.record_deferred_symbolization(stats.into_processor_stats());
    }
    crate::cli::telemetry::record_run_efficiency(crate::cli::telemetry::RunEfficiency {
        samples: sample_count,
        iterations: result.total_attempts,
        errors: result.error_count,
        elapsed_secs,
        target_rate: session.config.rate,
    });

    let finalize_result = finalize_output(
        collector,
        sample_count,
        &result,
        elapsed_secs,
        output_plan.collector_output(),
        collector_formats,
        session.config.stats_format.is_some(),
    );
    if result.stop_via_control {
        if let Some(ctl) = control_channel.as_mut() {
            match &finalize_result {
                Ok(_) => ctl.respond_ok(ControlCommand::Stop, None),
                Err(err) => {
                    let err_message = err.to_string();
                    ctl.respond_err(ControlCommand::Stop, &err_message)
                }
            }
        }
    }
    let finalization = finalize_result?;

    if let Some(stats_format) = session.config.stats_format {
        print_stats(unwinder, &result, sample_count, elapsed_secs, stats_format);
    }

    // In merge mode the per-process output here is just a binary spool;
    // the user-facing summary comes from the replay step that produces the
    // merged file (finish_replay_output → write_profile_summary).
    if matches!(finalization, profiler_session::OutputFinalization::Written)
        && merge_root_bundle_dir.is_none()
    {
        if session.config.has_format(OutputFormat::Pyroscope) {
            write_summary_line(format_args!(
                "{} Uploaded profile windows to Pyroscope at {}",
                symbols::BULLET.green(),
                session.config.opts.pyroscope.url.cyan().bold()
            ));
        }
        if session.config.primary_format().writes_local_file() {
            write_profile_summary(
                output_plan.collector_output(),
                session.config.primary_format(),
            );
        }
    }

    Ok(())
}

fn collector_creation_diagnostic(source: std::io::Error, format: OutputFormat) -> CliDiagnostic {
    let fix = if format.writes_local_file() {
        "Check the requested format and output path, then retry."
    } else {
        "Check --pyroscope-base-url, the Pyroscope service name, authentication, tenant, labels and target environment label variables, then retry."
    };
    CliDiagnostic::error("Chronon couldn't create the requested output collector.")
        .cause(source.to_string())
        .fix(fix)
}

fn native_pipeline_start_diagnostic(
    error: NativePipelineError,
    format: OutputFormat,
) -> CliDiagnostic {
    match error {
        NativePipelineError::CollectorStartup(source) => {
            collector_creation_diagnostic(source, format)
        }
        NativePipelineError::Startup(source) => {
            target_error_diagnostic("Chronon couldn't initialize native profiling.", &source)
        }
        error => CliDiagnostic::error("Chronon couldn't start native sample processing.")
            .cause(error.to_string()),
    }
}

/// Print summary and write the collected profile to disk.
///
/// Reports whether a profile file was written or `sample_count` was zero and
/// the collector skipped the write.
fn finalize_output(
    collector: SamplingCollector,
    sample_count: u64,
    loop_result: &SampleLoopResult,
    elapsed_secs: f64,
    output: &str,
    formats: &[OutputFormat],
    show_stats: bool,
) -> Result<profiler_session::OutputFinalization, CliDiagnostic> {
    let has_samples = announce_output_finalization(
        sample_count,
        loop_result,
        elapsed_secs,
        output,
        formats,
        show_stats,
    );
    let writes_local = formats.iter().any(|format| format.writes_local_file());
    let streams_pyroscope = formats.contains(&OutputFormat::Pyroscope);

    collector
        .finish(output, has_samples)
        .map_err(|error| match error {
            crate::profiler::run::sampling::SamplingFinishError::Inline(error)
            | crate::profiler::run::sampling::SamplingFinishError::Deferred(
                crate::profiler::run::native_pipeline::NativePipelineError::Output(error),
            ) => collector_finish_error_diagnostic(writes_local, streams_pyroscope, output, &error),
            error => CliDiagnostic::error("Chronon couldn't finish native sample processing.")
                .cause(error.to_string()),
        })
}

fn announce_output_finalization(
    sample_count: u64,
    loop_result: &SampleLoopResult,
    elapsed_secs: f64,
    output: &str,
    formats: &[OutputFormat],
    show_stats: bool,
) -> bool {
    let internal_subprocess = internal_subprocess_profiler_active();
    if !internal_subprocess {
        write_status_line(format_args!(""));
        if show_stats {
            write_status_line(format_args!(
                "{} Collected {} sample records over {} iterations ({} errors, {:.1}%) in {:.1}s",
                symbols::BULLET.green(),
                sample_count.to_string().cyan().bold(),
                loop_result.total_attempts.to_string().cyan(),
                loop_result.error_count.to_string().yellow(),
                loop_result.error_percentage(),
                elapsed_secs
            ));
        } else {
            write_status_line(format_args!(
                "{} Collected {} sample records in {:.1}s",
                symbols::BULLET.green(),
                sample_count.to_string().cyan().bold(),
                elapsed_secs
            ));
        }
    }

    let has_samples = sample_count != 0;
    let writes_local = formats.iter().any(|format| format.writes_local_file());
    let streams_pyroscope = formats.contains(&OutputFormat::Pyroscope);
    if !has_samples {
        if !internal_subprocess {
            warn_with(
                CliDiagnostic::warning("Chronon did not collect any stack samples.")
                    .fix("Check that the target stayed alive long enough and try a longer duration or a lower sample rate."),
            );
        }
    } else if !internal_subprocess {
        match (writes_local, streams_pyroscope) {
            (true, true) => write_status_line(format_args!(
                "{} Writing to {} and flushing Pyroscope upload windows...",
                symbols::BULLET.blue(),
                output.cyan().bold()
            )),
            (true, false) => write_status_line(format_args!(
                "{} Writing to {}...",
                symbols::BULLET.blue(),
                output.cyan().bold()
            )),
            (false, _) => write_status_line(format_args!(
                "{} Flushing Pyroscope upload windows...",
                symbols::BULLET.blue()
            )),
        }
    }

    has_samples
}

fn collector_finish_error_diagnostic(
    writes_local: bool,
    streams_pyroscope: bool,
    output: &str,
    err: &std::io::Error,
) -> CliDiagnostic {
    match (writes_local, streams_pyroscope) {
        (true, true) => CliDiagnostic::error("Chronon couldn't finalize every requested output.")
            .cause(err.to_string())
            .fix("Check both the local output path and the Pyroscope connection, then retry."),
        (true, false) => output_write_error_diagnostic(output, err),
        (false, _) => pyroscope_upload_error_diagnostic(err),
    }
}

fn finalize_merged_output(
    session: &ProfilingSession<'_>,
    bundle: &BundleConfig,
) -> Result<(), CliDiagnostic> {
    let bundle_dir = bundle.bundle_dir();
    let merge_bundle = profiler_session::assemble_merge_bundle(bundle_dir, &session.config.output)
        .map_err(|error| match error {
            profiler_session::AssembleMergeBundleError::BuildManifest(source) => {
                CliDiagnostic::error("Chronon couldn't assemble the merged replay bundle.")
                    .cause(source.to_string())
                    .fix("Check that the binary spool files still exist and retry.")
            }
            profiler_session::AssembleMergeBundleError::WriteManifest(source) => {
                CliDiagnostic::error("Chronon couldn't write the merged replay manifest.")
                    .cause(source.to_string())
                    .fix("Check the bundle directory permissions and retry.")
            }
        })?;

    if merge_bundle.manifest.processes.is_empty() {
        warn_with(
            CliDiagnostic::warning(
                "Chronon kept the merge bundle, but no subprocess spools were found.",
            )
            .detail(format!("Bundle: {}", bundle_dir.display()))
            .fix("No merged profile was written because the profiling run collected zero samples. Re-run the workload or reduce the profiling load."),
        );
        return Ok(());
    }

    if matches!(
        run_merge_from_bundle(
            &merge_bundle,
            session.config.primary_format(),
            &session.config.output,
            session.config.opts.capture.opcodes(),
            &profiler_session::merge_replay_options(
                bundle,
                session.config.opts.capture.hide_importlib(),
                session.config.opts.gecko_skip_idle,
                session.config.opts.full_filenames,
                session.config.opts.binary_compression_enabled(),
            ),
        ),
        MergeBundleOutcome::Empty
    ) {
        warn_with(
            CliDiagnostic::warning(
                "Chronon kept the merge bundle, but every subprocess spool was empty.",
            )
            .detail(format!("Bundle: {}", bundle_dir.display()))
            .fix("No merged profile was written because the profiling run collected zero samples. Re-run the workload or reduce the profiling load."),
        );
    }

    // The final merge uses top-level spools, not the live generation cache.
    profiler_session::clear_live_snapshots(bundle_dir);
    Ok(())
}

/// Print benchmark-style sampling metrics, then unwinder and failed-sample statistics.
fn print_stats(
    unwinder: &InitializedAnyUnwinder,
    loop_result: &SampleLoopResult,
    sample_count: u64,
    elapsed_secs: f64,
    stats_format: StatsFormat,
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
            dropped_iterations: loop_result.dropped_iterations,
        },
        sample_count,
        loop_result.total_work_time_secs,
        ImpactMetrics::from_stats(unwinder.get_stats(), true),
    );
    match stats_format {
        StatsFormat::Text => {
            print_sampling_stats_summary(&summary);

            if let Ok(stats) = unwinder.get_stats() {
                let unwinder_summary = UnwinderStatsSummary::new(unwinder, stats);
                print_unwinder_stats_summary(&unwinder_summary);
                let failed_summary = FailedSampleSummary::new(stats, sample_count);
                print_failed_sample_stats(&failed_summary);
            }
        }
        StatsFormat::Json => {
            let mut value = json!({
                "sampling_stats_summary": sampling_stats_summary_json(&summary),
            });

            if let Ok(stats) = unwinder.get_stats() {
                let unwinder_summary = UnwinderStatsSummary::new(unwinder, stats);
                value["unwinder_stats_summary"] = unwinder_stats_summary_json(&unwinder_summary);
                let failed_summary = FailedSampleSummary::new(stats, sample_count);
                value["failed_sample_stats"] = failed_sample_stats_json(&failed_summary);
            }

            // Stats go to stderr like the text path; stdout is reserved for the
            // profiled target's own output.
            if let Ok(rendered) = serde_json::to_string(&value) {
                let _ = writeln!(std::io::stderr(), "{rendered}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::resolve_env_labels;

    #[test]
    fn resolve_env_labels_reports_target_read_errors() {
        let error = resolve_env_labels(i32::MAX, &["label=VALUE".parse().unwrap()])
            .expect_err("an absent target must report its environment read error");

        assert_eq!(
            error.to_string(),
            "Chronon couldn't read labels from the target environment."
        );
        assert!(error
            .render()
            .contains("Failed to read the environment of process 2147483647"));
    }
}
