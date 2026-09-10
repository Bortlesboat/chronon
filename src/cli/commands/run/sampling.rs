//! Core sampling loop and progress display.
//!
//! Drives the tight collect-sleep-repeat loop that actually gathers stack
//! samples, handles control-channel commands, and renders a live progress
//! line on interactive terminals.

use std::borrow::Cow;
use std::fmt;
use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use colored::Colorize;

use crate::cli::commands::replay::{bundle_replay_diagnostic, CliMergeProgress};
use crate::cli::control_transport::{self as control, ControlChannel};
use crate::cli::output::{
    internal_subprocess_profiler_active, mark_progress_line_active, progress_ui_enabled,
    snapshot_write_error_diagnostic, symbols, warn_with, write_status_line, CliDiagnostic,
};
use crate::profiler::unwinder::{InitUnwinder, InitializedAnyUnwinder};

use crate::profiler::run::control::{SessionCommand, SessionControl};
use crate::profiler::run::lifecycle::{ProcessWatch, ProcessWatchError};
#[cfg(test)]
use crate::profiler::run::sampling::advance_sample_deadline;
use crate::profiler::run::sampling::{
    self as profiler_sampling, SampleCollection, SamplingCollector, SamplingError, SamplingProgress,
};
pub(super) use crate::profiler::run::sampling::{SampleLoopResult, SampleTiming};
use crate::profiler::run::snapshot::{write_direct_snapshot, write_spool_atomic, MergeSnapshotter};

/// Borrowed references the sampling loop needs from its caller.
pub(super) struct SampleLoopContext<'a> {
    pub(super) timing: &'a SampleTiming,
    pub(super) running: &'a AtomicBool,
    pub(super) show_stats: bool,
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

#[derive(Debug, thiserror::Error)]
enum SnapshotError {
    #[error("{0}")]
    Write(#[source] std::io::Error),
    #[error("no samples collected yet")]
    NoSamples,
    #[error("incomplete: {0} subprocess(es) unreachable")]
    SubprocessesUnreachable(usize),
    #[error("{0}")]
    Merge(String),
    #[error("snapshot sequence exhausted")]
    SequenceExhausted,
    #[error("local snapshots are unavailable for Pyroscope streaming")]
    Unsupported,
}

const STATUS_DOT: &str = "●";
const ANSI_RESET: &str = "\x1b[0m";
const KHZ_DISPLAY_THRESHOLD: f64 = 999.95;
const MHZ_DISPLAY_THRESHOLD: f64 = 999_999.5;
const CONTROL_POLL_INTERVAL: Duration = Duration::from_millis(10);

fn control_poll_due(next_poll: &mut Option<Instant>, now: Instant) -> bool {
    if next_poll.is_some_and(|deadline| now < deadline) {
        return false;
    }
    *next_poll = Some(now + CONTROL_POLL_INTERVAL);
    true
}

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

fn snapshot_merge<'a>(
    collector: &mut SamplingCollector,
    spool: &'a std::path::Path,
    root: Option<&MergeSnapshotter>,
    child_control_dir: Option<&std::path::Path>,
    session_control: &mut SessionControl,
) -> Result<Cow<'a, str>, SnapshotError> {
    // The root clears stale spools before any process writes this generation.
    if let Some(snapshotter) = root {
        snapshotter.begin();
    }
    if let Some(parent) = spool.parent() {
        std::fs::create_dir_all(parent).map_err(SnapshotError::Write)?;
    }
    if let Err(err) = write_spool_atomic(collector, spool) {
        warn_with(snapshot_write_error_diagnostic(
            &spool.to_string_lossy(),
            &err,
        ));
        return Err(SnapshotError::Write(err));
    }

    // Children refresh their own spools recursively.
    let (acked, failed) = child_control_dir.map_or((0, 0), |dir| {
        let bcast = control::broadcast_snapshot(dir);
        report_broadcast_summary(&bcast);
        (bcast.acked, bcast.failed)
    });

    let Some(snapshotter) = root else {
        if failed > 0 {
            return Err(SnapshotError::SubprocessesUnreachable(failed));
        }
        return Ok(spool.to_string_lossy());
    };

    // Keep a failed sequence available for retry. A successful prepare owns
    // the output path and commits the sequence when `finish` returns.
    let snapshot_sequence = session_control.reserve_snapshot_unchecked();
    let mut progress = CliMergeProgress(None);
    let merged = match snapshotter.prepare(
        snapshot_sequence,
        &mut |warning| warn_with(CliDiagnostic::warning(warning)),
        &mut progress,
    ) {
        Ok(prepared) => {
            progress.finish();
            prepared.finish().map_err(|error| {
                CliDiagnostic::error("Chronon couldn't write the merged snapshot.")
                    .cause(error.to_string())
                    .fix("Check the output path and available disk space, then retry.")
            })
        }
        Err(error) => Err(bundle_replay_diagnostic(&error)),
    };
    let merged = match merged {
        Ok(merged) => merged,
        Err(diag) => {
            let reply = diag.to_string();
            warn_with(diag);
            session_control.rollback_snapshot(snapshot_sequence);
            return Err(SnapshotError::Merge(reply));
        }
    };
    write_status_line(format_args!(
        "{} Merged snapshot #{} → {}",
        symbols::BULLET.cyan(),
        snapshot_sequence,
        merged
    ));
    let mut detail = merged;
    if acked > 0 {
        detail = format!("{detail} +{acked} subprocess");
    }
    if failed > 0 {
        detail = format!(
            "{detail} ({})",
            SnapshotError::SubprocessesUnreachable(failed)
        );
    }
    Ok(detail.into())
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

/// CLI state used by the shared sampling loop.
struct CliSamplingFrontend<'a> {
    control: Option<&'a mut ControlChannel>,
    next_control_poll: Option<Instant>,
    snapshot: SnapshotSink<'a>,
    child_control_dir: Option<&'a std::path::Path>,
    interactive: bool,
    show_stats: bool,
}

impl CliSamplingFrontend<'_> {
    fn wants_progress(&self) -> bool {
        self.interactive
    }

    fn poll_command(&mut self, now: Instant) -> std::io::Result<Option<SessionCommand>> {
        let Some(control) = self.control.as_deref_mut() else {
            return Ok(None);
        };
        if !control_poll_due(&mut self.next_control_poll, now) {
            return Ok(None);
        }
        control.try_recv()
    }

    fn progress(&mut self, progress: SamplingProgress, timing: &SampleTiming) {
        maybe_print_progress(timing, progress, self.show_stats);
    }
}

impl SnapshotSink<'_> {
    fn write(
        &self,
        session_control: &mut SessionControl,
        collector: &mut SamplingCollector,
        child_control_dir: Option<&std::path::Path>,
    ) -> Result<Cow<'_, str>, SnapshotError> {
        match self {
            SnapshotSink::Direct { output_base } => {
                // A failed or empty write releases its number for the next
                // request. A successful write commits the number.
                let sequence = session_control.reserve_snapshot_checked().ok_or_else(|| {
                    warn_with(CliDiagnostic::warning(
                        "Chronon exhausted the live snapshot sequence.",
                    ));
                    SnapshotError::SequenceExhausted
                })?;
                let mut output = control::snapshot_filename(output_base, sequence);
                write_status_line(format_args!(
                    "{} Snapshot #{} → {}",
                    symbols::BULLET.cyan(),
                    sequence,
                    output
                ));
                let reply_path = match write_direct_snapshot(collector, &mut output) {
                    Ok(Some(reply_path)) => reply_path,
                    Err(error) => {
                        warn_with(snapshot_write_error_diagnostic(&output, &error));
                        session_control.rollback_snapshot(sequence);
                        return Err(SnapshotError::Write(error));
                    }
                    Ok(None) => {
                        warn_with(
                            CliDiagnostic::warning(
                                "Chronon skipped the snapshot because no samples have been collected yet.",
                            )
                            .fix("Wait for the profiler to gather data, then request another snapshot."),
                        );
                        session_control.rollback_snapshot(sequence);
                        return Err(SnapshotError::NoSamples);
                    }
                };
                Ok(fan_out_snapshot(child_control_dir, reply_path).into())
            }
            SnapshotSink::Merge { spool, root } => {
                snapshot_merge(collector, spool, *root, child_control_dir, session_control)
            }
        }
    }
}

#[allow(
    clippy::cognitive_complexity,
    reason = "sampling timing and control form one state machine"
)]
/// Collect samples until the duration, process lifetime, or control state ends the run.
///
/// Control commands run before each wait. Process exit is checked on both sides
/// of a scheduled wait so a dead target does not trigger another capture pass.
pub(super) fn sample_loop(
    unwinder: &mut InitializedAnyUnwinder,
    collector: &mut SamplingCollector,
    ctx: SampleLoopContext<'_>,
) -> Result<SampleLoopResult, CliDiagnostic> {
    let SampleLoopContext {
        timing,
        running,
        show_stats,
        control,
        snapshot,
        child_control_dir,
        attach,
    } = ctx;
    let mut frontend = CliSamplingFrontend {
        control,
        next_control_poll: None,
        snapshot,
        child_control_dir,
        interactive: std::io::stderr().is_terminal() && progress_ui_enabled(),
        show_stats,
    };
    let mut run = || -> Result<SampleLoopResult, SamplingError> {
        let mut result = SampleLoopResult::default();
        let mut last_progress_update = Instant::now();
        let mut progress_tick = 0usize;
        let mut last_thread_count = 0u32;
        let mut session_control = SessionControl::default();
        let wants_progress = frontend.wants_progress();
        let mut process_watch =
            ProcessWatch::with_options(unwinder.pid(), unwinder.allows_exec_transitions(), attach);
        let mut next_sample_deadline = timing.sample_interval.map(|_| timing.clock.started_at);

        loop {
            if timing.clock.expired(timing.end_duration) {
                tracing::debug!(target: "chronon::session", "sample_loop exit: duration limit reached");
                break;
            }
            if !running.load(Ordering::SeqCst) {
                tracing::debug!(target: "chronon::session", "sample_loop exit: interrupted");
                if !internal_subprocess_profiler_active() {
                    write_status_line(format_args!(
                        "{} Interrupted by user",
                        symbols::BULLET.yellow()
                    ));
                }
                break;
            }

            // Apply pause, resume, snapshot, and stop before waiting for the
            // next capture deadline.
            if let Some(command) = frontend
                .poll_command(Instant::now())
                .map_err(SamplingError::Control)?
            {
                match command {
                    SessionCommand::Snapshot => {
                        let snapshot = if !collector.supports_snapshot() {
                            warn_with(
                                CliDiagnostic::warning(
                                    "Chronon can't create local snapshots for Pyroscope streaming output.",
                                )
                                .detail("Completed profile windows are already uploaded continuously.")
                                .fix("Query the running profile in Pyroscope or Grafana instead."),
                            );
                            Err(SnapshotError::Unsupported)
                        } else {
                            collector.prepare_snapshot(unwinder)?;
                            frontend.snapshot.write(
                                &mut session_control,
                                collector,
                                frontend.child_control_dir,
                            )
                        };
                        if let Some(control) = frontend.control.as_deref_mut() {
                            match snapshot {
                                Ok(detail) => control.respond_ok(command, Some(&detail)),
                                Err(error) => control.respond_err(command, error),
                            }
                        }
                    }
                    SessionCommand::Resume => {
                        if session_control.resume() {
                            write_status_line(format_args!(
                                "{} Collection resumed",
                                symbols::BULLET.green()
                            ));
                        }
                        if let Some(control) = frontend.control.as_deref_mut() {
                            control.respond_ok(command, None);
                        }
                    }
                    SessionCommand::Pause => {
                        if collector.pause_collection(&mut session_control) {
                            write_status_line(format_args!(
                                "{} Collection paused",
                                symbols::BULLET.yellow()
                            ));
                        }
                        if let Some(control) = frontend.control.as_deref_mut() {
                            control.respond_ok(command, None);
                        }
                    }
                    SessionCommand::Stop => {
                        tracing::debug!(target: "chronon::control", "sample_loop exit: stop via control channel");
                        write_status_line(format_args!(
                            "{} Stopped via control channel",
                            symbols::BULLET.cyan()
                        ));
                        result.stop_via_control = true;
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
            if let (Some(interval), Some(deadline)) = (timing.sample_interval, next_sample_deadline)
            {
                profiler_sampling::wait_until_deadline(deadline);
                next_sample_deadline = Some(profiler_sampling::advance_sample_deadline(
                    deadline,
                    Instant::now(),
                    interval,
                ));
                if check_authoritative_exit("post-sleep") {
                    break;
                }
            }

            if process_watch.check_exec_transition()? {
                collector.handle_exec_transition(unwinder)?;
            }
            collector.check_health(unwinder)?;
            if !session_control.collection_enabled() {
                // Deferred collectors can still hold stopped threads. Let the
                // collector release them while normal capture is paused.
                collector.while_paused(unwinder)?;
                if process_watch.should_stop_while_paused() {
                    break;
                }
                continue;
            }

            let current_timestamp_us = profiler_sampling::current_profile_timestamp(timing)?;
            let work_start = Instant::now();
            let collection = collector.collect_iteration(unwinder, current_timestamp_us);
            result.total_work_time_secs += work_start.elapsed().as_secs_f64();
            result.total_attempts += 1;
            let (sample_result, watch_thread_count) = match collection {
                SampleCollection::Captured(sample_result, thread_count) => {
                    if sample_result.is_ok() {
                        result.successful_attempts += 1;
                    }
                    if thread_count > 0 {
                        last_thread_count = thread_count;
                    }
                    (sample_result, thread_count)
                }
                SampleCollection::Dropped(sample_result) => {
                    result.dropped_iterations = result.dropped_iterations.saturating_add(1);
                    // A dropped iteration did not inspect the target's thread
                    // list. Keep the count nonzero so it cannot confirm exit.
                    (sample_result, 1)
                }
            };
            if process_watch.should_stop_after_sample_attempt(
                &sample_result,
                watch_thread_count,
                &mut result.error_count,
            ) {
                break;
            }
            collector.check_health(unwinder)?;

            if wants_progress && last_progress_update.elapsed() >= Duration::from_millis(100) {
                last_progress_update = Instant::now();
                let processing = collector.processing_progress(unwinder, show_stats);
                frontend.progress(
                    SamplingProgress {
                        elapsed_secs: timing.clock.started_at.elapsed().as_secs_f64(),
                        sample_count: collector.sample_count(),
                        attempts: result.total_attempts,
                        errors: result
                            .error_count
                            .saturating_add(processing.failed_iterations),
                        dropped_iterations: result.dropped_iterations,
                        pending_processing: processing.pending_iterations,
                        thread_count: last_thread_count,
                        merge_errors: processing.merge_errors,
                        tick: progress_tick,
                    },
                    timing,
                );
                progress_tick = progress_tick.wrapping_add(1);
            }
        }
        Ok(result)
    };
    let result = run();
    // Clear pending deferred work on both the success and error paths.
    collector.end_sampling();
    result.map_err(sampling_error_diagnostic)
}

fn sampling_error_diagnostic(error: SamplingError) -> CliDiagnostic {
    match error {
        SamplingError::Control(cause) => {
            CliDiagnostic::error("Chronon lost the profiling control channel.")
                .cause(cause.to_string())
                .fix("Check the control-channel endpoint and reconnect before retrying.")
        }
        SamplingError::ElapsedTimeOverflow => {
            CliDiagnostic::error("The profiling elapsed time exceeded the supported range.")
        }
        SamplingError::TimestampOverflow => {
            CliDiagnostic::error("The profiling timestamp exceeded the supported range.")
        }
        SamplingError::ProcessWatch(ProcessWatchError::ExecTransition {
            pid,
            previous,
            current,
        }) => CliDiagnostic::error(format!(
            "Target process {pid} changed process image during profiling."
        ))
        .cause(format!(
            "The process executed a new image: '{previous}' -> '{current}'."
        ))
        .fix("Start a new profiling session for the replacement process image."),
        SamplingError::ExecReset(cause) => {
            CliDiagnostic::error("Chronon couldn't reset native state after the target exec'd.")
                .cause(cause.to_string())
                .fix("Restart the profiling session for the replacement process image.")
        }
        SamplingError::NativeProcessor(cause) => {
            CliDiagnostic::error("Chronon lost the native sample processor.")
                .cause(cause.to_string())
                .fix("Check the output destination and retry.")
        }
        #[cfg(target_os = "linux")]
        SamplingError::ReleaseStop(cause) => {
            CliDiagnostic::error("Chronon could not release a delayed thread stop.")
                .cause(cause.to_string())
        }
    }
}

fn maybe_print_progress(timing: &SampleTiming, progress: SamplingProgress, show_stats: bool) {
    let elapsed = progress.elapsed_secs;
    let colorize = colored::control::SHOULD_COLORIZE.should_colorize();
    let mut stderr = std::io::stderr().lock();

    let _ = write!(stderr, "\r\x1b[2K");
    let _ = write_progress_fragment(
        &mut stderr,
        colorize,
        animated_status_dot_style(progress.tick),
        STATUS_DOT,
    );
    let _ = write!(stderr, " ");
    let _ = write_timing_segment(&mut stderr, colorize, timing, elapsed);
    let _ = write_labeled_segment(
        &mut stderr,
        colorize,
        "records",
        ProgressStyle::Cyan,
        progress.sample_count,
    );

    if show_stats {
        let collected_rate = progress.attempts as f64 / elapsed.max(0.001);
        let error_pct = if progress.attempts == 0 {
            0.0
        } else {
            progress.errors as f64 / progress.attempts as f64 * 100.0
        };

        let _ = write_labeled_segment(
            &mut stderr,
            colorize,
            "passes",
            ProgressStyle::Cyan,
            progress.attempts,
        );
        let _ = write!(stderr, " @ ");
        let _ = write_progress_fragment(
            &mut stderr,
            colorize,
            ProgressStyle::Cyan,
            SampleRateDisplay(collected_rate),
        );

        if progress.thread_count > 0 {
            let _ = write_labeled_segment(
                &mut stderr,
                colorize,
                "threads",
                ProgressStyle::Cyan,
                progress.thread_count,
            );
        }

        let _ = write_labeled_segment(
            &mut stderr,
            colorize,
            "failed attempts",
            ProgressStyle::Yellow,
            progress.errors,
        );
        let _ = write!(stderr, " ({error_pct:.1}%)");

        if progress.dropped_iterations > 0 {
            let _ = write_labeled_segment(
                &mut stderr,
                colorize,
                "dropped iterations",
                ProgressStyle::Yellow,
                progress.dropped_iterations,
            );
        }

        if progress.pending_processing > 0 {
            let _ = write_labeled_segment(
                &mut stderr,
                colorize,
                "pending processing",
                ProgressStyle::Yellow,
                progress.pending_processing,
            );
        }

        if progress.merge_errors > 0 {
            let _ = write_labeled_segment(
                &mut stderr,
                colorize,
                "failed merges",
                ProgressStyle::Yellow,
                progress.merge_errors,
            );
        }
    }
    let _ = stderr.flush();
    mark_progress_line_active();
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{
        advance_sample_deadline, control_poll_due, CliSamplingFrontend, SampleRateDisplay,
        SnapshotSink, CONTROL_POLL_INTERVAL,
    };

    #[test]
    fn absent_control_channel_does_not_schedule_polling() {
        let mut frontend = CliSamplingFrontend {
            control: None,
            next_control_poll: None,
            snapshot: SnapshotSink::Direct { output_base: "" },
            child_control_dir: None,
            interactive: false,
            show_stats: false,
        };

        assert!(frontend.poll_command(Instant::now()).unwrap().is_none());
        assert!(frontend.next_control_poll.is_none());
    }

    #[test]
    fn control_poll_is_rate_limited() {
        let now = Instant::now();
        let mut next_poll = None;

        assert!(control_poll_due(&mut next_poll, now));
        assert!(!control_poll_due(
            &mut next_poll,
            now + CONTROL_POLL_INTERVAL - Duration::from_nanos(1)
        ));
        assert!(control_poll_due(
            &mut next_poll,
            now + CONTROL_POLL_INTERVAL
        ));
    }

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
}
