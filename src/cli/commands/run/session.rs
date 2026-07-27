//! Profiling session orchestration.
//!
//! Owns the lifecycle of a single profiling run: prints the banner, builds a
//! collector, runs the sampling loop, writes output, and optionally prints
//! error statistics.

use serde_json::json;
use std::io::Write;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use colored::Colorize;

use chronon_formats::collectors::capture_env::{current_host, current_user};
use chronon_formats::collectors::Collector;
use chronon_formats::collectors::{CaptureMetadata, ProcessCaptureInfo};

use crate::cli::collector_factory;
use crate::cli::commands::replay::{run_merge_from_bundle, MergeReplayOptions};
use crate::cli::merge_bundle::{
    build_manifest_from_bundle, ensure_bundle_dir, live_snapshot_dir, reset_bundle_dir,
    spool_path_for_process, write_manifest, write_process_metadata, MergeBundle, ProcessMetadata,
};
use crate::cli::output::{
    fatal_with, internal_subprocess_profiler_active, output_write_error_diagnostic,
    pid_program_name, pyroscope_upload_error_diagnostic, symbols, warn_with, write_profile_summary,
    write_status_line, write_summary_line, CliDiagnostic,
};
use crate::cli::stats_output::{
    failed_sample_stats_json, print_failed_sample_stats, print_sampling_stats_summary,
    print_unwinder_stats_summary, sampling_stats_summary_json, unwinder_stats_summary_json,
    FailedSampleSummary, ImpactMetrics, SamplingCounts, SamplingStatsSummary, UnwinderStatsSummary,
};
use crate::cli::unwinder::{InitUnwinder, InitializedAnyUnwinder};
use crate::cli::{OutputFormat, StatsFormat};
use crate::control::{self, ControlCommand};

use super::config::{calculate_sample_interval, SampleRate};
use super::lifecycle::{bundle_dir_create_error, start_subprocess_tracker};
use super::sampling::{
    sample_loop, MergeSnapshotter, SampleLoopContext, SampleLoopResult, SampleTiming, SnapshotSink,
};
use super::{BundleConfig, RunConfig};

/// Microseconds per second for interval calculations.
const MICROS_PER_SECOND: u64 = 1_000_000;

/// Runtime state for an active profiling session.
pub(super) struct ProfilingSession<'a> {
    pid: i32,
    target_rate: SampleRate,
    running: Arc<AtomicBool>,
    config: &'a RunConfig,
}

impl<'a> ProfilingSession<'a> {
    /// Create a new session from a target PID, rate, interrupt flag, and config.
    pub(super) fn new(
        pid: i32,
        target_rate: SampleRate,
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
        prepare_fresh_merge_bundle(bundle.bundle_dir())?;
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

fn prepare_fresh_merge_bundle(bundle_dir: &std::path::Path) -> Result<(), CliDiagnostic> {
    // reset_bundle_dir removes files only; stale live spools would enter the first merge.
    let _ = std::fs::remove_dir_all(live_snapshot_dir(bundle_dir));

    reset_bundle_dir(bundle_dir).map_err(|err| {
        CliDiagnostic::error("Chronon couldn't prepare a fresh merged replay bundle directory.")
            .cause(err.to_string())
            .fix("Check the output path and directory permissions, then retry.")
    })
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
    tracker: Option<&mut super::lifecycle::TrackerGuard>,
) -> Result<(), CliDiagnostic> {
    let merge_root_bundle_dir = session
        .config
        .bundle
        .as_ref()
        .filter(|bundle| bundle.is_merge_root())
        .map(BundleConfig::bundle_dir);
    let collector_output = if let Some(bundle_dir) = merge_root_bundle_dir {
        spool_path_for_process(bundle_dir, session.pid)
            .to_string_lossy()
            .into_owned()
    } else {
        session.config.output.clone()
    };
    let merge_formats = [OutputFormat::Binary];
    let collector_formats: &[OutputFormat] = if merge_root_bundle_dir.is_some() {
        &merge_formats
    } else {
        &session.config.formats
    };
    let collector_format = OutputFormat::primary(collector_formats);
    let start_time = Instant::now();
    let epoch_duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| {
            CliDiagnostic::error("Chronon could not determine the profile start timestamp.")
                .cause(error.to_string())
        })?;
    let start_timestamp_us = u64::try_from(epoch_duration.as_micros()).map_err(|error| {
        CliDiagnostic::error("The profile start timestamp exceeds the supported range.")
            .cause(error.to_string())
    })?;
    let sample_interval_us = session
        .target_rate
        .per_second()
        .and_then(|rate| std::num::NonZeroU64::new((MICROS_PER_SECOND / rate.get()).max(1)));
    let python_version = unwinder.python_version().map_err(|error| {
        CliDiagnostic::error("Chronon could not represent the target Python version.")
            .cause(error.to_string())
    })?;
    let opcode_format = collector_formats
        .iter()
        .copied()
        .find(|format| !matches!(format, OutputFormat::Binary))
        .unwrap_or(collector_format);
    let opcode_plan = collector_factory::plan_opcode_labels(
        opcode_format,
        python_version,
        session.config.opts.capture.opcodes(),
    );
    if let Some(message) = opcode_plan.warning.as_deref() {
        warn_with(CliDiagnostic::warning(message));
    }

    let collector_ctx = collector_factory::CollectorContext {
        formats: collector_formats,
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
        let fix = if collector_format.writes_local_file() {
            "Check the requested format and output path, then retry."
        } else {
            "Check --pyroscope-base-url, the Pyroscope service name, authentication, tenant, labels and target environment label variables, then retry."
        };
        fatal_with(
            CliDiagnostic::error("Chronon couldn't create the requested output collector.")
                .cause(err.to_string())
                .fix(fix),
        )
    });

    collector.set_capture_metadata(&build_capture_metadata(session));

    write_process_bundle_metadata_if_needed(session, &collector_output)?;

    let timing = SampleTiming {
        start_time,
        start_timestamp_us,
        end_duration: session.config.duration,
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
    let bundle = session.config.bundle.as_ref();
    let snap_spool = bundle
        .map(|bundle| spool_path_for_process(&live_snapshot_dir(bundle.bundle_dir()), session.pid));
    let merge_snapshotter = bundle
        .filter(|bundle| bundle.is_merge_root())
        .map(|bundle| {
            MergeSnapshotter::new(
                live_snapshot_dir(bundle.bundle_dir()),
                session.config.output.clone(),
                session.config.primary_format(),
                session.config.opts.capture.opcodes(),
                merge_replay_options(session, bundle),
            )
        });
    let snapshot_sink = match snap_spool.as_deref() {
        Some(spool) => SnapshotSink::Merge {
            spool,
            root: merge_snapshotter.as_ref(),
        },
        None => SnapshotSink::Direct {
            output_base: &collector_output,
        },
    };

    let result = sample_loop(
        unwinder,
        collector.as_mut(),
        SampleLoopContext {
            timing: &timing,
            running: &session.running,
            show_stats: session.config.stats_format.is_some(),
            syscalls: session.config.opts.capture.syscalls(),
            control: control_channel.as_mut(),
            snapshot: snapshot_sink,
            child_control_dir: child_control_dir.as_deref(),
        },
    )?;
    let sample_count = collector.sample_count();
    let elapsed_secs = start_time.elapsed().as_secs_f64();
    if let Some(tracker) = tracker {
        tracker.shutdown();
    }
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
    let wrote_profile = finalize_result?;

    if let Some(stats_format) = session.config.stats_format {
        print_stats(unwinder, &result, sample_count, elapsed_secs, stats_format);
    }

    // In merge mode the per-process output here is just a binary spool;
    // the user-facing summary comes from the replay step that produces the
    // merged file (finish_replay_output → write_profile_summary).
    if wrote_profile && merge_root_bundle_dir.is_none() {
        if session.config.has_format(OutputFormat::Pyroscope) {
            write_summary_line(format_args!(
                "{} Uploaded profile windows to Pyroscope at {}",
                symbols::BULLET.green(),
                session.config.opts.pyroscope.url.cyan().bold()
            ));
        }
        if session.config.primary_format().writes_local_file() {
            write_profile_summary(&collector_output, session.config.primary_format());
        }
    }

    Ok(())
}

/// Print summary and write the collected profile to disk.
///
/// Returns `true` if a profile file was written, `false` if `sample_count`
/// was zero (collector skips the write in that case).
fn finalize_output(
    collector: Box<dyn Collector>,
    loop_result: &SampleLoopResult,
    elapsed_secs: f64,
    output: &str,
    formats: &[OutputFormat],
    show_stats: bool,
) -> Result<bool, CliDiagnostic> {
    let sample_count = collector.sample_count();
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

    collector.finish(output).map_err(|err| {
        collector_finish_error_diagnostic(writes_local, streams_pyroscope, output, &err)
    })?;

    Ok(has_samples)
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

/// Read the target's command line, best-effort (never fatal).
fn live_cmdline_for_pid(pid: i32) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        chronon_process::process::linux::command_line(pid)
            .ok()
            .flatten()
    }
    #[cfg(target_os = "macos")]
    {
        chronon_process::process::macos::command_line(pid)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        None
    }
}

/// Assemble the self-describing capture metadata for this run.
///
/// Records the invocation-level labels plus one process entry (host, user,
/// command line, display name) for the target. Subprocess children each build
/// their own single-process metadata; the merge step folds them together.
fn build_capture_metadata(session: &ProfilingSession<'_>) -> CaptureMetadata {
    // Invocation-level `--label`s are stamped onto the process so they survive a
    // merge without any top-level reconciliation. `--label-from-env` labels are
    // resolved from the target's own environment and appended.
    let mut labels = session.config.opts.labels.clone();
    labels.extend(resolve_env_labels(
        session.pid,
        &session.config.opts.labels_from_env,
    ));

    let process = ProcessCaptureInfo {
        pid: u32::try_from(session.pid).unwrap_or(0),
        host: Some(current_host()),
        user: Some(current_user()),
        command_line: live_cmdline_for_pid(session.pid),
        name: pid_program_name(session.pid),
        labels,
    };
    CaptureMetadata {
        profiler_version: Some(env!("CARGO_PKG_VERSION").to_string()),
        processes: vec![process],
    }
}

/// Read each `(label, env_var)` pair from the target process's environment,
/// best-effort. Variables that are unset — or that can't be read — are skipped
/// so capture metadata never fails a run.
fn resolve_env_labels(pid: i32, selectors: &[(String, String)]) -> Vec<(String, String)> {
    selectors
        .iter()
        .filter_map(|(label, variable)| {
            let value = chronon_process::environment_variable(pid, variable)
                .ok()
                .flatten()?;
            Some((label.clone(), value))
        })
        .collect()
}

fn write_process_bundle_metadata_if_needed(
    session: &ProfilingSession<'_>,
    collector_output: &str,
) -> Result<(), CliDiagnostic> {
    let Some(bundle_dir) = session.config.bundle.as_ref().map(BundleConfig::bundle_dir) else {
        return Ok(());
    };

    ensure_bundle_dir(bundle_dir).map_err(bundle_dir_create_error)?;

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

fn finalize_merged_output(
    session: &ProfilingSession<'_>,
    bundle: &BundleConfig,
) -> Result<(), CliDiagnostic> {
    let bundle_dir = bundle.bundle_dir();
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
    let merge_bundle = MergeBundle {
        dir: bundle_dir.to_path_buf(),
        manifest,
    };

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

    if !run_merge_from_bundle(
        &merge_bundle,
        session.config.primary_format(),
        &session.config.output,
        session.config.opts.capture.opcodes(),
        &merge_replay_options(session, bundle),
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
    let _ = std::fs::remove_dir_all(live_snapshot_dir(bundle_dir));
    Ok(())
}

/// Shared by live snapshots and final merge so replay options cannot drift.
fn merge_replay_options(
    session: &ProfilingSession<'_>,
    bundle: &BundleConfig,
) -> MergeReplayOptions {
    MergeReplayOptions {
        downsample_stride: bundle.merge_root_downsample(),
        collector: collector_factory::ReplayOptions {
            filter_python_runtime: false,
            gecko_skip_idle: session.config.opts.gecko_skip_idle,
            full_filenames: session.config.opts.full_filenames,
            hide_importlib: session.config.opts.capture.hide_importlib(),
            binary_compression: session.config.opts.binary_compression,
        },
    }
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
    use super::resolve_env_labels;

    #[test]
    fn resolve_env_labels_reads_present_and_skips_missing() {
        // Read from our own process; `environment_variable` works on any
        // readable pid via /proc/<pid>/environ. Skip on the rare host where
        // even PATH is unset rather than asserting on a missing baseline.
        let Ok(expected_path) = std::env::var("PATH") else {
            return;
        };
        let pid = std::process::id() as i32;

        let resolved = resolve_env_labels(
            pid,
            &[
                ("search_path".to_string(), "PATH".to_string()),
                (
                    "missing".to_string(),
                    "CHRONON_TEST_DEFINITELY_UNSET_VAR".to_string(),
                ),
            ],
        );

        // Present var becomes a label under its chosen name; missing is dropped.
        assert_eq!(resolved, vec![("search_path".to_string(), expected_path)]);
    }
}
