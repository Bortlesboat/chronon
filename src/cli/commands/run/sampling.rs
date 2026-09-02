//! Core sampling loop and progress display.
//!
//! Drives the tight collect-sleep-repeat loop that actually gathers stack
//! samples, handles control-channel commands, and renders a live progress
//! line on interactive terminals.

use std::fmt;
use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use colored::Colorize;

use crate::cli::commands::replay::{bundle_replay_diagnostic, CliMergeProgress};
use crate::cli::control_transport::{self as control, ControlChannel, ControlCommand};
use crate::cli::output::{
    internal_subprocess_profiler_active, mark_progress_line_active, progress_ui_enabled,
    snapshot_write_error_diagnostic, symbols, warn_with, write_status_line, CliDiagnostic,
};
use crate::profiler::unwinder::{InitUnwinder, InitializedAnyUnwinder};

use crate::profiler::run::control::{ControlTransition, SessionCommand, SessionControl};
use crate::profiler::run::lifecycle::{ProcessWatch, ProcessWatchError};
#[cfg(test)]
use crate::profiler::run::sampling::advance_sample_deadline;
use crate::profiler::run::sampling::{
    self as profiler_sampling, SampleCollection, SamplingCollector, SamplingError,
    SamplingProgress, SnapshotError, SnapshotFailure,
};
pub(super) use crate::profiler::run::sampling::{SampleLoopResult, SampleTiming};
use crate::profiler::run::snapshot::{write_direct_snapshot, write_spool_atomic, MergeSnapshotter};
#[cfg(target_os = "linux")]
use crate::profiler::run::DeferredSamples;

/// Borrowed references the sampling loop needs from its caller.
pub(super) struct SampleLoopContext<'a> {
    pub(super) timing: &'a SampleTiming,
    pub(super) running: &'a AtomicBool,
    pub(super) show_stats: bool,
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

/// Refresh this process's live spool, fan out, then let the root merge.
struct SnapshotMergeContext<'a> {
    collector: &'a mut SamplingCollector,
    spool: &'a std::path::Path,
    root: Option<&'a MergeSnapshotter>,
    child_control_dir: Option<&'a std::path::Path>,
    session_control: &'a mut crate::profiler::run::control::SessionControl,
}

fn snapshot_merge(
    ctl: &mut ControlChannel,
    cmd: ControlCommand,
    context: SnapshotMergeContext<'_>,
) -> Result<(), SnapshotFailure> {
    let SnapshotMergeContext {
        collector,
        spool,
        root,
        child_control_dir,
        session_control,
    } = context;
    // The root clears stale spools before any process writes this generation.
    if let Some(snapshotter) = root {
        snapshotter.begin();
    }
    if let Some(parent) = spool.parent() {
        if let Err(err) = std::fs::create_dir_all(parent) {
            ctl.respond_err(cmd, &err.to_string());
            return Err(SnapshotFailure::Preserve(SnapshotError::Write(err)));
        }
    }
    if let Err(err) = write_spool_atomic(collector, spool) {
        warn_with(snapshot_write_error_diagnostic(
            &spool.to_string_lossy(),
            &err,
        ));
        ctl.respond_err(cmd, &err.to_string());
        return Err(SnapshotFailure::Preserve(SnapshotError::Write(err)));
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
            return Err(SnapshotFailure::Preserve(
                SnapshotError::SubprocessesUnreachable(failed),
            ));
        } else {
            ctl.respond_ok(cmd, Some(&spool.to_string_lossy()));
        }
        return Ok(());
    };

    let snapshot_sequence = session_control.reserve_snapshot_unchecked();
    let mut progress = CliMergeProgress(None);
    let prepared = snapshotter.prepare(
        snapshot_sequence,
        &mut |warning| warn_with(CliDiagnostic::warning(warning)),
        &mut progress,
    );
    match prepared {
        Ok(prepared) => {
            progress.finish();
            match prepared.finish() {
                Ok(merged) => {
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
                        detail =
                            format!("{detail} ({})", format_incomplete_snapshot_message(failed));
                    }
                    ctl.respond_ok(cmd, Some(&detail));
                    Ok(())
                }
                Err(error) => {
                    let diag = CliDiagnostic::error("Chronon couldn't write the merged snapshot.")
                        .cause(error.to_string())
                        .fix("Check the output path and available disk space, then retry.");
                    let reply = diag.to_string();
                    warn_with(diag);
                    ctl.respond_err(cmd, &reply);
                    Err(SnapshotFailure::RollBack {
                        sequence: snapshot_sequence,
                        error: SnapshotError::Merge(reply),
                    })
                }
            }
        }
        Err(error) => {
            let diag = bundle_replay_diagnostic(&error);
            // Keep the control-wire reply to one line.
            let reply = diag.to_string();
            warn_with(diag);
            ctl.respond_err(cmd, &reply);
            Err(SnapshotFailure::RollBack {
                sequence: snapshot_sequence,
                error: SnapshotError::Merge(reply),
            })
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

struct CliSamplingFrontend<'a> {
    control: Option<&'a mut ControlChannel>,
    next_control_poll: Option<Instant>,
    snapshot: SnapshotSink<'a>,
    child_control_dir: Option<&'a std::path::Path>,
    pending_command: Option<ControlCommand>,
    interactive: bool,
    show_stats: bool,
}

#[derive(Clone, Copy)]
enum SamplingEvent {
    Interrupted,
    Paused,
    PauseUnchanged,
    Resumed,
    ResumeUnchanged,
    Stopped,
    SnapshotUnsupported,
    SnapshotSequenceExhausted,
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
        let Some(command) = control.try_recv()? else {
            return Ok(None);
        };
        self.pending_command = Some(command);
        Ok(Some(match command {
            ControlCommand::Snapshot => SessionCommand::Snapshot,
            ControlCommand::Enable => SessionCommand::Resume,
            ControlCommand::Disable => SessionCommand::Pause,
            ControlCommand::Stop => SessionCommand::Stop,
        }))
    }

    fn snapshot(
        &mut self,
        session_control: &mut crate::profiler::run::control::SessionControl,
        collector: &mut SamplingCollector,
    ) -> Result<(), SnapshotFailure> {
        let command = self
            .pending_command
            .expect("snapshot follows a received control command");
        match &self.snapshot {
            SnapshotSink::Direct { output_base } => {
                let Some(sequence) = session_control.reserve_snapshot_checked() else {
                    return Err(SnapshotFailure::SequenceExhausted);
                };
                self.pending_command = None;
                let control = self
                    .control
                    .as_deref_mut()
                    .expect("snapshot requires a control channel");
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
                        control.respond_err(command, &error.to_string());
                        return Err(SnapshotFailure::RollBack {
                            sequence,
                            error: SnapshotError::Write(error),
                        });
                    }
                    Ok(None) => {
                        warn_with(
                            CliDiagnostic::warning(
                                "Chronon skipped the snapshot because no samples have been collected yet.",
                            )
                            .fix("Wait for the profiler to gather data, then request another snapshot."),
                        );
                        control.respond_err(command, "no samples collected yet");
                        return Err(SnapshotFailure::RollBack {
                            sequence,
                            error: SnapshotError::NoSamples,
                        });
                    }
                };
                let detail = fan_out_snapshot(self.child_control_dir, reply_path);
                control.respond_ok(command, Some(&detail));
                Ok(())
            }
            SnapshotSink::Merge { spool, root } => {
                self.pending_command = None;
                let control = self
                    .control
                    .as_deref_mut()
                    .expect("snapshot requires a control channel");
                snapshot_merge(
                    control,
                    command,
                    SnapshotMergeContext {
                        collector,
                        spool,
                        root: *root,
                        child_control_dir: self.child_control_dir,
                        session_control,
                    },
                )
            }
        }
    }

    fn event(&mut self, event: SamplingEvent) {
        match event {
            SamplingEvent::Interrupted => {
                if !internal_subprocess_profiler_active() {
                    write_status_line(format_args!(
                        "{} Interrupted by user",
                        symbols::BULLET.yellow()
                    ));
                }
            }
            SamplingEvent::Paused => {
                write_status_line(format_args!(
                    "{} Collection paused",
                    symbols::BULLET.yellow()
                ));
                if let (Some(control), Some(command)) =
                    (self.control.as_deref_mut(), self.pending_command.take())
                {
                    control.respond_ok(command, None);
                }
            }
            SamplingEvent::PauseUnchanged => {
                if let (Some(control), Some(command)) =
                    (self.control.as_deref_mut(), self.pending_command.take())
                {
                    control.respond_ok(command, None);
                }
            }
            SamplingEvent::Resumed => {
                write_status_line(format_args!(
                    "{} Collection resumed",
                    symbols::BULLET.green()
                ));
                if let (Some(control), Some(command)) =
                    (self.control.as_deref_mut(), self.pending_command.take())
                {
                    control.respond_ok(command, None);
                }
            }
            SamplingEvent::ResumeUnchanged => {
                if let (Some(control), Some(command)) =
                    (self.control.as_deref_mut(), self.pending_command.take())
                {
                    control.respond_ok(command, None);
                }
            }
            SamplingEvent::Stopped => {
                self.pending_command = None;
                write_status_line(format_args!(
                    "{} Stopped via control channel",
                    symbols::BULLET.cyan()
                ));
            }
            SamplingEvent::SnapshotUnsupported => {
                warn_with(
                    CliDiagnostic::warning(
                        "Chronon can't create local snapshots for Pyroscope streaming output.",
                    )
                    .detail("Completed profile windows are already uploaded continuously.")
                    .fix("Query the running profile in Pyroscope or Grafana instead."),
                );
                if let (Some(control), Some(command)) =
                    (self.control.as_deref_mut(), self.pending_command.take())
                {
                    control.respond_err(
                        command,
                        "local snapshots are unavailable for Pyroscope streaming",
                    );
                }
            }
            SamplingEvent::SnapshotSequenceExhausted => {
                if matches!(self.snapshot, SnapshotSink::Direct { .. }) {
                    warn_with(CliDiagnostic::warning(
                        "Chronon exhausted the live snapshot sequence.",
                    ));
                }
                if let (Some(control), Some(command)) =
                    (self.control.as_deref_mut(), self.pending_command.take())
                {
                    control.respond_err(command, "snapshot sequence exhausted");
                }
            }
        }
    }

    fn progress(&mut self, progress: SamplingProgress, timing: &SampleTiming) {
        maybe_print_progress(timing, progress, self.show_stats);
    }
}

#[allow(
    clippy::cognitive_complexity,
    reason = "sampling timing and control form one state machine"
)]
pub(super) fn sample_loop(
    unwinder: &mut InitializedAnyUnwinder,
    collector: &mut SamplingCollector,
    ctx: SampleLoopContext<'_>,
) -> Result<SampleLoopResult, CliDiagnostic> {
    let SampleLoopContext {
        timing,
        running,
        show_stats,
        #[cfg(target_os = "linux")]
        defer_weighted_samples,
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
        pending_command: None,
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
        #[cfg(target_os = "linux")]
        let sample_interval_us = timing
            .sample_interval
            .and_then(|interval| u64::try_from(interval.as_micros()).ok());
        #[cfg(target_os = "linux")]
        let mut deferred =
            DeferredSamples::new(unwinder.pid(), sample_interval_us, defer_weighted_samples);
        let mut next_sample_deadline = timing.sample_interval.map(|_| timing.start_time);

        loop {
            if timing
                .end_duration
                .is_some_and(|duration| timing.start_time.elapsed() >= duration)
            {
                tracing::debug!(target: "chronon::session", "sample_loop exit: duration limit reached");
                break;
            }
            if !running.load(Ordering::SeqCst) {
                tracing::debug!(target: "chronon::session", "sample_loop exit: interrupted");
                frontend.event(SamplingEvent::Interrupted);
                break;
            }

            if let Some(command) = frontend
                .poll_command(Instant::now())
                .map_err(SamplingError::Control)?
            {
                match command {
                    SessionCommand::Snapshot => {
                        if !collector.supports_snapshot() {
                            frontend.event(SamplingEvent::SnapshotUnsupported);
                        } else {
                            #[cfg(target_os = "linux")]
                            {
                                collector.clear_deferred(&mut deferred);
                                unwinder
                                    .release_outstanding_stops()
                                    .map_err(SamplingError::ReleaseStop)?;
                            }
                            if let Err(failure) = frontend.snapshot(&mut session_control, collector)
                            {
                                match failure {
                                    SnapshotFailure::RollBack { sequence, .. } => {
                                        session_control.rollback_snapshot(sequence);
                                    }
                                    SnapshotFailure::SequenceExhausted => {
                                        frontend.event(SamplingEvent::SnapshotSequenceExhausted);
                                    }
                                    SnapshotFailure::Preserve(_) => {}
                                }
                            }
                        }
                    }
                    SessionCommand::Resume => {
                        frontend.event(match session_control.apply(command) {
                            ControlTransition::Resumed => SamplingEvent::Resumed,
                            ControlTransition::AlreadyRunning => SamplingEvent::ResumeUnchanged,
                            _ => unreachable!("resume command returned a non-resume transition"),
                        });
                    }
                    SessionCommand::Pause => {
                        #[cfg(target_os = "linux")]
                        if session_control.collection_enabled() {
                            collector.clear_deferred(&mut deferred);
                        }
                        frontend.event(match session_control.apply(command) {
                            ControlTransition::Paused => SamplingEvent::Paused,
                            ControlTransition::AlreadyPaused => SamplingEvent::PauseUnchanged,
                            _ => unreachable!("pause command returned a non-pause transition"),
                        });
                    }
                    SessionCommand::Stop => {
                        let _ = session_control.apply(command);
                        tracing::debug!(target: "chronon::control", "sample_loop exit: stop via control channel");
                        frontend.event(SamplingEvent::Stopped);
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
                unwinder
                    .handle_exec_transition()
                    .map_err(SamplingError::ExecReset)?;
                #[cfg(target_os = "linux")]
                collector.clear_deferred(&mut deferred);
            }
            profiler_sampling::check_processor(collector, unwinder)?;
            if !session_control.collection_enabled() {
                #[cfg(target_os = "linux")]
                unwinder
                    .release_outstanding_stops()
                    .map_err(SamplingError::ReleaseStop)?;
                if process_watch.should_stop_while_paused() {
                    break;
                }
                continue;
            }

            let current_timestamp_us = profiler_sampling::current_profile_timestamp(timing)?;
            let work_start = Instant::now();
            let collection = collector.collect_iteration(
                unwinder,
                current_timestamp_us,
                #[cfg(target_os = "linux")]
                &mut deferred,
            );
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
            profiler_sampling::check_processor(collector, unwinder)?;

            if wants_progress && last_progress_update.elapsed() >= Duration::from_millis(100) {
                last_progress_update = Instant::now();
                let deferred_progress = collector.deferred_progress();
                let merge_errors = if show_stats {
                    if matches!(collector, SamplingCollector::Inline(_)) {
                        unwinder.get_stats().ok().map_or(0, |stats| {
                            stats
                                .error_stats
                                .get(chronon_unwind::SampleErrorKind::MergeMissingEntryFrame)
                                + stats
                                    .error_stats
                                    .get(chronon_unwind::SampleErrorKind::MergeUnmappedEntryFrame)
                        })
                    } else {
                        deferred_progress.merge_errors
                    }
                } else {
                    0
                };
                frontend.progress(
                    SamplingProgress {
                        elapsed_secs: timing.start_time.elapsed().as_secs_f64(),
                        sample_count: collector.sample_count(),
                        attempts: result.total_attempts,
                        errors: result
                            .error_count
                            .saturating_add(deferred_progress.failed_iterations),
                        dropped_iterations: result.dropped_iterations,
                        pending_processing: deferred_progress.pending_iterations,
                        thread_count: last_thread_count,
                        merge_errors,
                        tick: progress_tick,
                    },
                    timing,
                );
                progress_tick = progress_tick.wrapping_add(1);
            }
        }
        Ok(result)
    };
    run().map_err(sampling_error_diagnostic)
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
            pending_command: None,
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
