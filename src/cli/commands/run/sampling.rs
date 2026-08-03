//! Core sampling loop and progress display.
//!
//! Drives the tight collect-sleep-repeat loop that actually gathers stack
//! samples, handles control-channel commands, and renders a live progress
//! line on interactive terminals.

use std::fmt;
use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
use std::collections::HashMap;

use colored::Colorize;

#[cfg(target_os = "linux")]
use chronon_formats::collectors::blocked_syscall_frame;
use chronon_formats::collectors::Collector;
#[cfg(target_os = "linux")]
use chronon_formats::collectors::SampleRun;
#[cfg(target_os = "linux")]
use chronon_unwind::ThreadStopState;

use crate::cli::commands::replay::{try_merge_bundle_dir, MergeReplayOptions};
use crate::cli::duration::NANOS_PER_SECOND;
use crate::cli::output::{
    internal_subprocess_profiler_active, mark_progress_line_active, progress_ui_enabled,
    snapshot_write_error_diagnostic, symbols, warn_with, write_status_line, CliDiagnostic,
};
use crate::cli::unwinder::{InitUnwinder, InitializedAnyUnwinder};
use crate::cli::OutputFormat;
use crate::control::{self, ControlChannel, ControlCommand};

use super::lifecycle::ProcessWatch;

/// Timing parameters for the sampling loop.
pub(super) struct SampleTiming {
    pub(super) start_time: Instant,
    pub(super) start_timestamp_us: u64,
    pub(super) end_duration: Option<Duration>,
    /// Interval between sampling passes. Each pass captures every eligible
    /// thread, so this is the per-thread cadence, not an aggregate-process
    /// record budget divided by thread count.
    pub(super) sample_interval: Option<Duration>,
}

/// Counts from the sampling loop.
pub(super) struct SampleLoopResult {
    pub(super) error_count: u64,
    pub(super) total_attempts: u64,
    pub(super) successful_attempts: u64,
    pub(super) total_work_time_secs: f64,
    pub(super) stop_via_control: bool,
}

impl SampleLoopResult {
    /// Percentage of sampling iterations that returned an error.
    pub(super) fn error_percentage(&self) -> f64 {
        if self.total_attempts > 0 {
            self.error_count as f64 / self.total_attempts as f64 * 100.0
        } else {
            0.0
        }
    }
}

/// Borrowed references the sampling loop needs from its caller.
pub(super) struct SampleLoopContext<'a> {
    pub(super) timing: &'a SampleTiming,
    pub(super) running: &'a AtomicBool,
    pub(super) show_stats: bool,
    #[cfg(target_os = "linux")]
    pub(super) syscalls: bool,
    #[cfg(target_os = "linux")]
    pub(super) defer_weighted_samples: bool,
    pub(super) control: Option<&'a mut ControlChannel>,
    pub(super) snapshot: SnapshotSink<'a>,
    pub(super) child_control_dir: Option<&'a std::path::Path>,
    pub(super) attach: chronon_process::ProcessAttachOptions,
}

/// Where a `snapshot` control command writes its output.
pub(super) enum SnapshotSink<'a> {
    /// Non-merge run: sequenced snapshots in the collector's own output format.
    Direct { output_base: &'a str },
    /// Merge run: refresh this process's binary spool; the root merges the generation.
    Merge {
        spool: &'a std::path::Path,
        root: Option<&'a MergeSnapshotter>,
    },
}

/// Config needed by the merge root to assemble a live snapshot generation.
pub(super) struct MergeSnapshotter {
    snap_dir: std::path::PathBuf,
    output: String,
    format: OutputFormat,
    opcodes: bool,
    options: MergeReplayOptions,
}

impl MergeSnapshotter {
    pub(super) fn new(
        snap_dir: std::path::PathBuf,
        output: String,
        format: OutputFormat,
        opcodes: bool,
        options: MergeReplayOptions,
    ) -> Self {
        Self {
            snap_dir,
            output,
            format,
            opcodes,
            options,
        }
    }

    /// Drop stale spools before the current generation starts.
    fn begin(&self) {
        let _ = std::fs::remove_dir_all(&self.snap_dir);
        let _ = std::fs::create_dir_all(&self.snap_dir);
    }

    /// Merge the current generation into a sequenced output file.
    fn merge(&self, seq: u32) -> Result<String, CliDiagnostic> {
        let output = control::snapshot_filename(&self.output, seq);
        try_merge_bundle_dir(
            &self.snap_dir,
            self.format,
            &output,
            self.opcodes,
            &self.options,
        )?;
        Ok(output)
    }
}

/// Progress update interval - update every 100ms for smooth display
const PROGRESS_UPDATE_INTERVAL: Duration = Duration::from_millis(100);

const STATUS_DOT: &str = "●";
const ANSI_RESET: &str = "\x1b[0m";
const KHZ_DISPLAY_THRESHOLD: f64 = 999.95;
const MHZ_DISPLAY_THRESHOLD: f64 = 999_999.5;

#[derive(Clone, Copy)]
enum ProgressStyle {
    BrightBlack,
    Cyan,
    BrightCyan,
    Yellow,
}

struct DurationDisplay(f64);

impl fmt::Display for DurationDisplay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let clamped = if self.0.is_finite() {
            self.0.max(0.0)
        } else {
            0.0
        };
        let total_tenths = Duration::from_secs_f64(clamped).as_millis() / 100;
        if total_tenths >= 600 {
            let mins = total_tenths / 600;
            let rem_tenths = total_tenths % 600;
            let rem_secs = rem_tenths / 10;
            let rem_dec = rem_tenths % 10;
            write!(f, "{mins:02}:{rem_secs:02}.{rem_dec}")
        } else {
            let secs_whole = total_tenths / 10;
            let dec = total_tenths % 10;
            write!(f, "{secs_whole:02}.{dec}s")
        }
    }
}

struct SampleRateDisplay(f64);

impl fmt::Display for SampleRateDisplay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let rate = self.0;
        if rate >= MHZ_DISPLAY_THRESHOLD {
            write!(f, "{:.3} MHz", rate / 1_000_000.0)
        } else if rate >= KHZ_DISPLAY_THRESHOLD {
            write!(f, "{:.3} kHz", rate / 1_000.0)
        } else {
            write!(f, "{rate:.1} Hz")
        }
    }
}

fn progress_style_prefix(style: ProgressStyle) -> &'static str {
    match style {
        ProgressStyle::BrightBlack => "\x1b[90m",
        ProgressStyle::Cyan => "\x1b[36m",
        ProgressStyle::BrightCyan => "\x1b[96m",
        ProgressStyle::Yellow => "\x1b[33m",
    }
}

fn write_progress_fragment<W: Write, T: fmt::Display>(
    out: &mut W,
    colorize: bool,
    style: ProgressStyle,
    value: T,
) -> std::io::Result<()> {
    if colorize {
        write!(out, "{}{value}{ANSI_RESET}", progress_style_prefix(style))
    } else {
        write!(out, "{value}")
    }
}

fn write_labeled_segment<W: Write, T: fmt::Display>(
    out: &mut W,
    colorize: bool,
    label: &str,
    value_style: ProgressStyle,
    value: T,
) -> std::io::Result<()> {
    write!(out, " | ")?;
    write_progress_fragment(out, colorize, ProgressStyle::BrightBlack, label)?;
    write!(out, " ")?;
    write_progress_fragment(out, colorize, value_style, value)
}

fn animated_status_dot_style(step: usize) -> ProgressStyle {
    match step % 4 {
        0 => ProgressStyle::BrightBlack,
        2 => ProgressStyle::BrightCyan,
        _ => ProgressStyle::Cyan,
    }
}

fn write_timing_segment<W: Write>(
    out: &mut W,
    colorize: bool,
    timing: &SampleTiming,
    elapsed: f64,
) -> std::io::Result<()> {
    write!(out, "time ")?;
    write_progress_fragment(out, colorize, ProgressStyle::Cyan, DurationDisplay(elapsed))?;

    if let Some(max_dur) = timing.end_duration {
        let total_secs = max_dur.as_secs_f64();
        let remaining = (total_secs - elapsed).max(0.0);
        write!(out, "/")?;
        write_progress_fragment(
            out,
            colorize,
            ProgressStyle::Cyan,
            DurationDisplay(total_secs),
        )?;
        write!(out, " eta ")?;
        write_progress_fragment(
            out,
            colorize,
            ProgressStyle::Yellow,
            DurationDisplay(remaining),
        )?;
    }

    Ok(())
}

fn handle_control_command(
    ctl: &mut ControlChannel,
    cmd: ControlCommand,
    collector: &mut dyn Collector,
    snapshot: &SnapshotSink,
    child_control_dir: Option<&std::path::Path>,
    collection_enabled: &mut bool,
    snapshot_seq: &mut u32,
) -> bool {
    match cmd {
        ControlCommand::Snapshot => {
            if !collector.supports_snapshot() {
                warn_with(
                    CliDiagnostic::warning(
                        "Chronon can't create local snapshots for Pyroscope streaming output.",
                    )
                    .detail("Completed profile windows are already uploaded continuously.")
                    .fix("Query the running profile in Pyroscope or Grafana instead."),
                );
                ctl.respond_err(
                    cmd,
                    "local snapshots are unavailable for Pyroscope streaming",
                );
                return false;
            }
            match snapshot {
                SnapshotSink::Direct { output_base } => {
                    let Some(next_snapshot_seq) = snapshot_seq.checked_add(1) else {
                        warn_with(CliDiagnostic::warning(
                            "Chronon exhausted the live snapshot sequence.",
                        ));
                        ctl.respond_err(cmd, "snapshot sequence exhausted");
                        return false;
                    };
                    *snapshot_seq = next_snapshot_seq;
                    let snap_path = control::snapshot_filename(output_base, *snapshot_seq);
                    write_status_line(format_args!(
                        "{} Snapshot #{} → {}",
                        symbols::BULLET.cyan(),
                        snapshot_seq,
                        snap_path
                    ));
                    if let Err(err) = collector.snapshot(&snap_path) {
                        warn_with(snapshot_write_error_diagnostic(&snap_path, &err));
                        *snapshot_seq -= 1;
                        ctl.respond_err(cmd, &err.to_string());
                    } else if !std::path::Path::new(&snap_path).exists() {
                        warn_with(
                            CliDiagnostic::warning(
                                "Chronon skipped the snapshot because no samples have been collected yet.",
                            )
                            .fix("Wait for the profiler to gather data, then request another snapshot."),
                        );
                        *snapshot_seq -= 1;
                        ctl.respond_err(cmd, "no samples collected yet");
                    } else {
                        let reply_path = std::fs::canonicalize(&snap_path)
                            .map(|path| path.to_string_lossy().into_owned())
                            .unwrap_or(snap_path);
                        let detail = fan_out_snapshot(child_control_dir, reply_path);
                        ctl.respond_ok(cmd, Some(&detail));
                    }
                }
                SnapshotSink::Merge { spool, root } => {
                    snapshot_merge(
                        ctl,
                        cmd,
                        collector,
                        spool,
                        *root,
                        child_control_dir,
                        snapshot_seq,
                    );
                }
            }
            false
        }
        ControlCommand::Enable => {
            if !*collection_enabled {
                *collection_enabled = true;
                write_status_line(format_args!(
                    "{} Collection resumed",
                    symbols::BULLET.green()
                ));
            }
            ctl.respond_ok(cmd, None);
            false
        }
        ControlCommand::Disable => {
            if *collection_enabled {
                *collection_enabled = false;
                write_status_line(format_args!(
                    "{} Collection paused",
                    symbols::BULLET.yellow()
                ));
            }
            ctl.respond_ok(cmd, None);
            false
        }
        ControlCommand::Stop => {
            tracing::debug!(target: "chronon::control", "sample_loop exit: stop via control channel");
            write_status_line(format_args!(
                "{} Stopped via control channel",
                symbols::BULLET.cyan()
            ));
            true
        }
    }
}

/// Refresh this process's live spool, fan out, then let the root merge.
fn snapshot_merge(
    ctl: &mut ControlChannel,
    cmd: ControlCommand,
    collector: &mut dyn Collector,
    spool: &std::path::Path,
    root: Option<&MergeSnapshotter>,
    child_control_dir: Option<&std::path::Path>,
    snapshot_seq: &mut u32,
) {
    // The root clears stale spools before any process writes this generation.
    if let Some(snapshotter) = root {
        snapshotter.begin();
    }
    if let Some(parent) = spool.parent() {
        if let Err(err) = std::fs::create_dir_all(parent) {
            ctl.respond_err(cmd, &err.to_string());
            return;
        }
    }
    if let Err(err) = write_spool_atomic(collector, spool) {
        warn_with(snapshot_write_error_diagnostic(
            &spool.to_string_lossy(),
            &err,
        ));
        ctl.respond_err(cmd, &err.to_string());
        return;
    }

    // Children refresh their own spools recursively.
    let (acked, failed) = child_control_dir.map_or((0, 0), |dir| {
        let bcast = control::broadcast_snapshot(dir);
        report_broadcast_summary(&bcast);
        (bcast.acked, bcast.failed)
    });

    let Some(snapshotter) = root else {
        if failed > 0 {
            ctl.respond_err(cmd, &format_incomplete_snapshot_message(failed));
        } else {
            ctl.respond_ok(cmd, Some(&spool.to_string_lossy()));
        }
        return;
    };

    *snapshot_seq += 1;
    match snapshotter.merge(*snapshot_seq) {
        Ok(merged) => {
            write_status_line(format_args!(
                "{} Merged snapshot #{} → {}",
                symbols::BULLET.cyan(),
                snapshot_seq,
                merged
            ));
            let mut detail = merged;
            if acked > 0 {
                detail = format!("{detail} +{acked} subprocess");
            }
            if failed > 0 {
                detail = format!("{detail} ({})", format_incomplete_snapshot_message(failed));
            }
            ctl.respond_ok(cmd, Some(&detail));
        }
        Err(diag) => {
            *snapshot_seq -= 1;
            // Keep the control-wire reply to one line.
            let reply = diag.to_string();
            warn_with(diag);
            ctl.respond_err(cmd, &reply);
        }
    }
}

fn format_incomplete_snapshot_message(failed: usize) -> String {
    format!("incomplete: {failed} subprocess(es) unreachable")
}

/// Emit broadcast status only when at least one child was contacted.
fn report_broadcast_summary(bcast: &control::SnapshotBroadcast) {
    if bcast.acked == 0 && bcast.failed == 0 {
        return;
    }
    write_status_line(format_args!(
        "{} Subprocess snapshot: {} ok, {} unreachable",
        symbols::BULLET.cyan(),
        bcast.acked,
        bcast.failed
    ));
}

/// Atomically replace a live spool so a merge never reads a partial file.
fn write_spool_atomic(
    collector: &mut dyn Collector,
    spool: &std::path::Path,
) -> std::io::Result<()> {
    let tmp = spool.with_extension("part");
    collector.snapshot(&tmp.to_string_lossy())?;
    if tmp.exists() {
        std::fs::rename(&tmp, spool)?;
    }
    Ok(())
}

/// Fan out `snapshot` to subprocesses and add acknowledged children to the reply.
fn fan_out_snapshot(child_control_dir: Option<&std::path::Path>, reply_path: String) -> String {
    let Some(dir) = child_control_dir else {
        return reply_path;
    };
    let bcast = control::broadcast_snapshot(dir);
    report_broadcast_summary(&bcast);
    if bcast.acked > 0 {
        format!("{reply_path} +{} subprocess", bcast.acked)
    } else {
        reply_path
    }
}

#[cfg(target_os = "linux")]
struct DeferredSample {
    stop_id: u64,
    run: SampleRun,
    fallback_frames: chronon_unwind::FrameList,
    syscall_frame: Option<chronon_unwind::FrameInfo>,
}

#[cfg(target_os = "linux")]
fn syscall_frame(
    sample: &chronon_unwind::ThreadSample<'_>,
    inspector: Option<&crate::cli::syscall::Inspector>,
) -> Option<chronon_unwind::FrameInfo> {
    inspector
        .and_then(|inspector| inspector.describe_blocked_or_warn(sample.thread_id, sample.status))
        .map(|description| blocked_syscall_frame(&description))
}

#[cfg(target_os = "linux")]
fn deferred_sample(
    sample: &chronon_unwind::ThreadSample<'_>,
    stop_id: u64,
    timestamp_us: u64,
    syscall_inspector: Option<&crate::cli::syscall::Inspector>,
) -> DeferredSample {
    let syscall_frame = syscall_frame(sample, syscall_inspector);
    let fallback_frames = syscall_frame.as_ref().map_or_else(
        || {
            if sample.frames.is_empty() {
                chronon_unwind::FrameList::owned(vec![chronon_unwind::FrameInfo::synthetic(
                    "<native stack unavailable: thread stop pending>",
                )])
            } else {
                sample.frames.clone()
            }
        },
        |frame| sample.frames.with_leaf_frame(frame.clone()),
    );
    DeferredSample {
        stop_id,
        run: SampleRun {
            first_timestamp_us: timestamp_us,
            last_timestamp_us: timestamp_us,
            count: 1,
            status: sample.status,
        },
        fallback_frames,
        syscall_frame,
    }
}

#[cfg(target_os = "linux")]
fn extend_deferred(
    sample: &mut DeferredSample,
    timestamp_us: u64,
    interval_us: Option<u64>,
    include_current: bool,
) {
    let Some(interval_us) = interval_us.filter(|interval| *interval > 0) else {
        if include_current {
            sample.run.count = sample.run.count.saturating_add(1);
            sample.run.last_timestamp_us = timestamp_us;
        }
        return;
    };
    let intervals = timestamp_us.saturating_sub(sample.run.last_timestamp_us) / interval_us;
    let missing = intervals.saturating_sub(1);
    sample.run.count = sample
        .run
        .count
        .saturating_add(missing)
        .saturating_add(u64::from(include_current));
    sample.run.last_timestamp_us = if include_current {
        timestamp_us
    } else {
        sample
            .run
            .last_timestamp_us
            .saturating_add(missing.saturating_mul(interval_us))
    };
}

#[cfg(target_os = "linux")]
fn flush_deferred(
    collector: &mut dyn Collector,
    process_id: i32,
    deferred: &mut HashMap<chronon::NativeThreadId, DeferredSample>,
    through_timestamp_us: Option<u64>,
    sample_interval_us: Option<u64>,
) -> std::io::Result<()> {
    let mut first_error = None;
    for (thread_id, mut sample) in deferred.drain() {
        if let Some(timestamp_us) = through_timestamp_us {
            extend_deferred(&mut sample, timestamp_us, sample_interval_us, false);
        }
        let result = collector.collect_run(
            process_id,
            thread_id.as_u64(),
            sample.run,
            &sample.fallback_frames,
        );
        if first_error.is_none() {
            first_error = result.err();
        }
    }
    first_error.map_or(Ok(()), Err)
}

fn collect_sample_iteration(
    unwinder: &mut InitializedAnyUnwinder,
    collector: &mut dyn Collector,
    current_timestamp_us: u64,
    #[cfg(target_os = "linux")] sample_interval_us: Option<u64>,
    #[cfg(target_os = "linux")] defer_weighted_samples: bool,
    #[cfg(target_os = "linux")] syscall_inspector: Option<&crate::cli::syscall::Inspector>,
    #[cfg(target_os = "linux")] deferred: &mut HashMap<chronon::NativeThreadId, DeferredSample>,
) -> (Result<(), chronon_process::Error>, u32) {
    let process_id = unwinder.pid();
    let mut thread_count: u32 = 0;
    let result = unwinder.for_each_thread_sample(|sample| {
        thread_count += 1;

        #[cfg(target_os = "linux")]
        if let ThreadStopState::Pending(stop_id) = sample.stop_state {
            if !defer_weighted_samples {
                return Ok(());
            }
            let (pending, is_new) = match deferred.entry(sample.thread_id) {
                std::collections::hash_map::Entry::Vacant(entry) => (
                    entry.insert(deferred_sample(
                        &sample,
                        stop_id,
                        current_timestamp_us,
                        syscall_inspector,
                    )),
                    true,
                ),
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    if entry.get().stop_id != stop_id {
                        let previous = entry.insert(deferred_sample(
                            &sample,
                            stop_id,
                            current_timestamp_us,
                            syscall_inspector,
                        ));
                        collector.collect_run(
                            process_id,
                            sample.thread_id.as_u64(),
                            previous.run,
                            &previous.fallback_frames,
                        )?;
                        (entry.into_mut(), true)
                    } else {
                        (entry.into_mut(), false)
                    }
                }
            };
            if !is_new {
                extend_deferred(pending, current_timestamp_us, sample_interval_us, true);
            }
            return Ok(());
        }

        #[cfg(target_os = "linux")]
        if let Some(mut pending) = deferred.remove(&sample.thread_id) {
            extend_deferred(
                &mut pending,
                current_timestamp_us,
                sample_interval_us,
                false,
            );
            let recovered_frames = pending
                .syscall_frame
                .as_ref()
                .map(|frame| sample.frames.with_leaf_frame(frame.clone()));
            let frames = if sample.stop_state == ThreadStopState::Completed(pending.stop_id) {
                recovered_frames.as_ref().unwrap_or(sample.frames)
            } else {
                &pending.fallback_frames
            };
            collector.collect_run(process_id, sample.thread_id.as_u64(), pending.run, frames)?;
        }

        #[cfg(target_os = "linux")]
        let extended_frames = syscall_frame(&sample, syscall_inspector)
            .map(|frame| sample.frames.with_leaf_frame(frame));
        #[cfg(target_os = "linux")]
        let frame_list = extended_frames.as_ref().unwrap_or(sample.frames);
        #[cfg(not(target_os = "linux"))]
        let frame_list = sample.frames;

        collector.collect(
            process_id,
            sample.thread_id.as_u64(),
            current_timestamp_us,
            frame_list,
            sample.status,
        )?;
        Ok(())
    });

    (result, thread_count)
}

fn current_profile_timestamp(timing: &SampleTiming) -> Result<u64, CliDiagnostic> {
    let elapsed_us = u64::try_from(timing.start_time.elapsed().as_micros()).map_err(|_| {
        CliDiagnostic::error("The profiling elapsed time exceeded the supported range.")
    })?;
    timing
        .start_timestamp_us
        .checked_add(elapsed_us)
        .ok_or_else(|| {
            CliDiagnostic::error("The profiling timestamp exceeded the supported range.")
        })
}

#[inline]
fn wait_until_deadline(deadline: Instant) {
    let sleep_for = deadline.saturating_duration_since(Instant::now());
    if !sleep_for.is_zero() {
        std::thread::sleep(sleep_for);
    }
}

#[inline]
fn advance_sample_deadline(deadline: Instant, now: Instant, interval: Duration) -> Instant {
    if interval.is_zero() {
        return now;
    }

    // Use O(1) arithmetic instead of a loop to avoid stalling the sampling
    // thread when the interval is very small and the overshoot is large
    // (e.g. 1 MHz rate with a 100ms scheduling delay = 100k iterations).
    let elapsed_nanos = now.saturating_duration_since(deadline).as_nanos();
    let interval_nanos = interval.as_nanos();
    let skip_count = elapsed_nanos / interval_nanos;
    let Some(skip_nanos) = skip_count
        .checked_add(1)
        .and_then(|n| n.checked_mul(interval_nanos))
    else {
        return now;
    };
    let seconds = skip_nanos / u128::from(NANOS_PER_SECOND);
    let nanos = skip_nanos % u128::from(NANOS_PER_SECOND);
    let Some(skipped) = u64::try_from(seconds)
        .ok()
        .zip(u32::try_from(nanos).ok())
        .map(|(seconds, nanos)| Duration::new(seconds, nanos))
    else {
        return now;
    };
    match deadline.checked_add(skipped) {
        Some(next) => next,
        None => now,
    }
}

/// Run the tight sampling loop until the duration elapses, the user
/// interrupts, the process exits, or a control-channel stop is received.
///
/// # Errors
///
/// Returns an error message if an exec transition is detected mid-profiling
/// or if a fatal waitpid/control error occurs.
pub(super) fn sample_loop(
    unwinder: &mut InitializedAnyUnwinder,
    collector: &mut dyn Collector,
    mut ctx: SampleLoopContext<'_>,
) -> Result<SampleLoopResult, CliDiagnostic> {
    let mut error_count: u64 = 0;
    let mut total_attempts: u64 = 0;
    let mut successful_attempts: u64 = 0;
    let mut total_work_time_secs: f64 = 0.0;
    let mut last_progress_update = Instant::now();
    let mut progress_tick: usize = 0;
    let mut last_thread_count: u32 = 0;
    let mut snapshot_seq: u32 = 0;
    let mut collection_enabled = true;
    let mut stop_via_control = false;
    let interactive = std::io::stderr().is_terminal() && progress_ui_enabled();
    let mut process_watch = ProcessWatch::with_options(
        unwinder.pid(),
        unwinder.allows_exec_transitions(),
        ctx.attach,
    );
    #[cfg(target_os = "linux")]
    let syscall_inspector = if ctx.syscalls {
        crate::cli::syscall::Inspector::for_sampling(unwinder.pid())
    } else {
        None
    };
    #[cfg(target_os = "linux")]
    let mut deferred = HashMap::new();
    #[cfg(target_os = "linux")]
    let sample_interval_us = ctx
        .timing
        .sample_interval
        .and_then(|interval| u64::try_from(interval.as_micros()).ok());
    // Deadlines are absolute, not "sleep after work" delays. Sampling work
    // eats into the next sleep, which keeps the achieved cadence close to the
    // requested rate whenever the profiler can keep up. First deadline =
    // start_time (not start_time + interval) so the first sample fires
    // immediately; sub-interval workloads would otherwise finish before any
    // sample is taken.
    let mut next_sample_deadline = ctx.timing.sample_interval.map(|_| ctx.timing.start_time);

    let loop_result = (|| -> Result<(), CliDiagnostic> {
        loop {
            if let Some(max_dur) = ctx.timing.end_duration {
                if ctx.timing.start_time.elapsed() >= max_dur {
                    tracing::debug!(target: "chronon::session", "sample_loop exit: duration limit reached");
                    break;
                }
            }

            if !ctx.running.load(Ordering::SeqCst) {
                tracing::debug!(target: "chronon::session", "sample_loop exit: interrupted");
                if !internal_subprocess_profiler_active() {
                    write_status_line(format_args!(
                        "{} Interrupted by user",
                        symbols::BULLET.yellow()
                    ));
                }
                break;
            }

            if let Some(ref mut ctl) = ctx.control {
                let command = ctl.try_recv().map_err(|error| {
                    CliDiagnostic::error("Chronon lost the profiling control channel.")
                        .cause(error.to_string())
                        .fix("Check the control-channel endpoint and reconnect before retrying.")
                })?;
                if let Some(cmd) = command {
                    #[cfg(target_os = "linux")]
                    flush_deferred(
                        collector,
                        unwinder.pid(),
                        &mut deferred,
                        Some(current_profile_timestamp(ctx.timing)?),
                        sample_interval_us,
                    )
                    .map_err(|error| {
                        CliDiagnostic::error("Chronon could not flush delayed thread samples.")
                            .cause(error.to_string())
                    })?;
                    if handle_control_command(
                        ctl,
                        cmd,
                        collector,
                        &ctx.snapshot,
                        ctx.child_control_dir,
                        &mut collection_enabled,
                        &mut snapshot_seq,
                    ) {
                        stop_via_control = true;
                        break;
                    }
                }
            }

            let mut check_authoritative_exit = |tag: &str| -> bool {
                if process_watch.poll_authoritative_exit() {
                    tracing::debug!(
                        target: "chronon::session",
                        "sample_loop exit [{tag}]: authoritative watcher confirmed process gone (pid={})",
                        unwinder.pid()
                    );
                    true
                } else {
                    false
                }
            };

            if check_authoritative_exit("pre-sleep") {
                break;
            }

            if let (Some(interval), Some(deadline)) =
                (ctx.timing.sample_interval, next_sample_deadline)
            {
                wait_until_deadline(deadline);
                next_sample_deadline =
                    Some(advance_sample_deadline(deadline, Instant::now(), interval));

                if check_authoritative_exit("post-sleep") {
                    break;
                }
            }

            if process_watch.check_exec_transition()? {
                unwinder.handle_exec_transition().map_err(|error| {
                    CliDiagnostic::error(
                        "Chronon couldn't reset native state after the target exec'd.",
                    )
                    .cause(error.to_string())
                    .fix("Restart the profiling session for the replacement process image.")
                })?;
            }

            if !collection_enabled {
                #[cfg(target_os = "linux")]
                unwinder.release_outstanding_stops().map_err(|error| {
                    CliDiagnostic::error("Chronon could not release a delayed thread stop.")
                        .cause(error.to_string())
                })?;
                if process_watch.should_stop_while_paused() {
                    break;
                }
                continue;
            }

            let current_timestamp_us = current_profile_timestamp(ctx.timing)?;

            let work_start = Instant::now();
            let (result, thread_count) = collect_sample_iteration(
                unwinder,
                collector,
                current_timestamp_us,
                #[cfg(target_os = "linux")]
                sample_interval_us,
                #[cfg(target_os = "linux")]
                ctx.defer_weighted_samples,
                #[cfg(target_os = "linux")]
                syscall_inspector.as_ref(),
                #[cfg(target_os = "linux")]
                &mut deferred,
            );
            total_work_time_secs += work_start.elapsed().as_secs_f64();
            total_attempts += 1;
            if result.is_ok() {
                successful_attempts += 1;
            }
            if thread_count > 0 {
                last_thread_count = thread_count;
            }

            if process_watch.should_stop_after_sample_attempt(
                &result,
                thread_count,
                &mut error_count,
            ) {
                break;
            }

            if interactive && last_progress_update.elapsed() >= PROGRESS_UPDATE_INTERVAL {
                last_progress_update = Instant::now();
                maybe_print_progress(
                    unwinder,
                    ctx.timing,
                    collector.sample_count(),
                    &SampleLoopResult {
                        error_count,
                        total_attempts,
                        successful_attempts,
                        total_work_time_secs,
                        stop_via_control: false,
                    },
                    last_thread_count,
                    ctx.show_stats,
                    progress_tick,
                );
                progress_tick = progress_tick.wrapping_add(1);
            }
        }
        Ok(())
    })();

    #[cfg(target_os = "linux")]
    let flush_result = flush_deferred(
        collector,
        unwinder.pid(),
        &mut deferred,
        current_profile_timestamp(ctx.timing).ok(),
        sample_interval_us,
    )
    .map_err(|error| {
        CliDiagnostic::error("Chronon could not flush delayed thread samples.")
            .cause(error.to_string())
    });
    loop_result?;
    #[cfg(target_os = "linux")]
    flush_result?;
    Ok(SampleLoopResult {
        error_count,
        total_attempts,
        successful_attempts,
        total_work_time_secs,
        stop_via_control,
    })
}

fn maybe_print_progress(
    unwinder: &InitializedAnyUnwinder,
    timing: &SampleTiming,
    sample_count: u64,
    loop_stats: &SampleLoopResult,
    thread_count: u32,
    show_stats: bool,
    progress_tick: usize,
) {
    let elapsed = timing.start_time.elapsed().as_secs_f64();
    let colorize = colored::control::SHOULD_COLORIZE.should_colorize();
    let mut stderr = std::io::stderr().lock();

    let _ = write!(stderr, "\r\x1b[2K");
    let _ = write_progress_fragment(
        &mut stderr,
        colorize,
        animated_status_dot_style(progress_tick),
        STATUS_DOT,
    );
    let _ = write!(stderr, " ");
    let _ = write_timing_segment(&mut stderr, colorize, timing, elapsed);
    let _ = write_labeled_segment(
        &mut stderr,
        colorize,
        "records",
        ProgressStyle::Cyan,
        sample_count,
    );

    if show_stats {
        let collected_rate = loop_stats.total_attempts as f64 / elapsed.max(0.001);
        let error_pct = loop_stats.error_percentage();
        let merge_errors = unwinder
            .get_stats()
            .ok()
            .map(|stats| {
                stats
                    .error_stats
                    .get(chronon_unwind::SampleErrorKind::MergeTooManyPythonFrames)
                    + stats
                        .error_stats
                        .get(chronon_unwind::SampleErrorKind::MergeTooFewPythonFrames)
            })
            .unwrap_or(0);

        let _ = write_labeled_segment(
            &mut stderr,
            colorize,
            "passes",
            ProgressStyle::Cyan,
            loop_stats.total_attempts,
        );
        let _ = write!(stderr, " @ ");
        let _ = write_progress_fragment(
            &mut stderr,
            colorize,
            ProgressStyle::Cyan,
            SampleRateDisplay(collected_rate),
        );

        if thread_count > 0 {
            let _ = write_labeled_segment(
                &mut stderr,
                colorize,
                "threads",
                ProgressStyle::Cyan,
                thread_count,
            );
        }

        let _ = write_labeled_segment(
            &mut stderr,
            colorize,
            "failed attempts",
            ProgressStyle::Yellow,
            loop_stats.error_count,
        );
        let _ = write!(stderr, " ({error_pct:.1}%)");

        if merge_errors > 0 {
            let _ = write_labeled_segment(
                &mut stderr,
                colorize,
                "failed merges",
                ProgressStyle::Yellow,
                merge_errors,
            );
        }
    }
    let _ = stderr.flush();
    mark_progress_line_active();
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{advance_sample_deadline, SampleRateDisplay};
    #[cfg(target_os = "linux")]
    use super::{extend_deferred, DeferredSample};
    #[cfg(target_os = "linux")]
    use chronon_formats::collectors::SampleRun;

    #[test]
    fn advance_sample_deadline_moves_to_next_interval_after_small_overshoot() {
        let base = Instant::now();
        let interval = Duration::from_millis(1);
        let deadline = base + interval;
        let now = deadline + Duration::from_micros(250);

        let next = advance_sample_deadline(deadline, now, interval);

        assert_eq!(next.duration_since(base), Duration::from_millis(2));
    }

    #[test]
    fn advance_sample_deadline_skips_missed_intervals() {
        let base = Instant::now();
        let interval = Duration::from_millis(1);
        let deadline = base + interval;
        let now = deadline + Duration::from_micros(2_600);

        let next = advance_sample_deadline(deadline, now, interval);

        assert_eq!(next.duration_since(base), Duration::from_millis(4));
    }

    #[test]
    fn advance_sample_deadline_zero_interval_returns_now_without_looping() {
        let base = Instant::now();
        let deadline = base;
        let now = base + Duration::from_millis(1);

        let next = advance_sample_deadline(deadline, now, Duration::ZERO);

        assert_eq!(next, now);
    }

    #[test]
    fn sample_rate_display_keeps_precision_for_progress() {
        assert_eq!(SampleRateDisplay(999.95).to_string(), "1.000 kHz");
        assert_eq!(SampleRateDisplay(10_001.8).to_string(), "10.002 kHz");
        assert_eq!(SampleRateDisplay(999_999.5).to_string(), "1.000 MHz");
        assert_eq!(SampleRateDisplay(1_234_567.8).to_string(), "1.235 MHz");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn deferred_gap_reserves_the_current_sampling_tick() {
        let mut sample = DeferredSample {
            stop_id: 1,
            run: SampleRun {
                first_timestamp_us: 1_000,
                last_timestamp_us: 1_000,
                count: 1,
                status: chronon_unwind::ThreadStatus::empty(),
            },
            fallback_frames: chronon_unwind::FrameList::default(),
            syscall_frame: None,
        };

        extend_deferred(&mut sample, 251_001, Some(2_500), false);

        assert_eq!(sample.run.count, 100);
        assert_eq!(sample.run.last_timestamp_us, 248_500);
    }
}
