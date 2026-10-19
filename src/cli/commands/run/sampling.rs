//! Core sampling loop and progress display.
//!
//! Drives the tight collect-sleep-repeat loop that actually gathers stack
//! samples, handles control-channel commands, and renders a live progress
//! line on interactive terminals.

use chronon::capture::run::sample_loop::{
    CommandPoll, LoopEvent, LoopPolicy, Pacing, SamplingFrontend, TargetPolicy,
};

use std::fmt;
use std::fmt::Write as _;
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
use crate::profiler::unwinder::InitializedAnyUnwinder;

use crate::profiler::run::control::{SessionCommand, SessionControl};
#[cfg(test)]
use crate::profiler::run::sampling::advance_sample_deadline;
pub(super) use crate::profiler::run::sampling::{SampleLoopResult, SampleTiming};
use crate::profiler::run::sampling::{SamplingCollector, SamplingError, SamplingProgress};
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
    #[error("{0}")]
    Merge(String),
    #[error("snapshot sequence exhausted")]
    SequenceExhausted,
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

fn sampling_rate_warning(requested: Duration, observed: Duration) -> CliDiagnostic {
    let achieved = observed.as_secs_f64().recip();
    let percent = 100.0 * requested.as_secs_f64() * achieved;
    let percent = if percent < 0.1 {
        "<0.1".to_owned()
    } else {
        format!("{percent:.1}")
    };
    let help = if achieved >= 1.0 {
        // Pacing adds wakeup delay, so recommend at most the default 100 Hz.
        let rate = (achieved * 0.8).clamp(1.0, 100.0) as u64;
        format!("Try --rate {rate} or lower to leave room below the measured rate.")
    } else {
        "The measured rate is below --rate 1, the lowest supported rate.".to_owned()
    };
    CliDiagnostic::warning(format!(
        "Sampling reached {percent}% of the requested rate."
    ))
    .detail(format!(
        "Requested {}; achieved {}.",
        SampleRateDisplay(requested.as_secs_f64().recip()),
        SampleRateDisplay(achieved)
    ))
    .detail("The profile has less timing detail. Duration estimates use the measured average.")
    .fix(help)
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

fn snapshot_merge(
    collector: &mut SamplingCollector,
    spool: &std::path::Path,
    root: Option<&MergeSnapshotter>,
    child_control_dir: Option<&std::path::Path>,
    session_control: &mut SessionControl,
) -> Result<String, SnapshotError> {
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

    let Some(snapshotter) = root else {
        return Ok(spool.to_string_lossy().into_owned());
    };
    let bcast = broadcast_command(child_control_dir, SessionCommand::Snapshot)
        .map_err(SnapshotError::Write)?;

    // Keep a failed sequence available for retry. A successful prepare owns
    // the output path and commits the sequence when `finish` returns.
    let snapshot_sequence = reserve_snapshot_sequence(session_control)?;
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
    Ok(broadcast_detail(merged, &bcast))
}

fn broadcast_detail(mut detail: String, bcast: &control::CommandBroadcast) -> String {
    if bcast.acked > 0 {
        if !detail.is_empty() {
            detail.push(' ');
        }
        let _ = write!(detail, "+{} subprocess", bcast.acked);
    }
    if bcast.failed > 0 {
        if !detail.is_empty() {
            detail.push(' ');
        }
        let _ = write!(
            detail,
            "(incomplete: {} subprocess(es) unreachable)",
            bcast.failed
        );
    }
    detail
}

fn reserve_snapshot_sequence(control: &mut SessionControl) -> Result<u32, SnapshotError> {
    control.reserve_snapshot_checked().ok_or_else(|| {
        warn_with(CliDiagnostic::warning(
            "Chronon exhausted the live snapshot sequence.",
        ));
        SnapshotError::SequenceExhausted
    })
}

fn broadcast_command(
    dir: Option<&std::path::Path>,
    command: SessionCommand,
) -> std::io::Result<control::CommandBroadcast> {
    let bcast = dir.map_or_else(
        || Ok(control::CommandBroadcast::default()),
        |dir| control::broadcast_command(dir, command),
    )?;
    if bcast.acked > 0 || bcast.failed > 0 {
        write_status_line(format_args!(
            "{} Subprocess {}: {} ok, {} unreachable",
            symbols::BULLET.cyan(),
            command.as_str(),
            bcast.acked,
            bcast.failed
        ));
    }
    Ok(bcast)
}

/// CLI state used by the shared sampling loop.
struct CliSamplingFrontend<'a> {
    control: Option<&'a mut ControlChannel>,
    next_control_poll: Option<Instant>,
    snapshot: SnapshotSink<'a>,
    child_control_dir: Option<&'a std::path::Path>,
    initial_command: Option<SessionCommand>,
    interactive: bool,
    show_stats: bool,
    running: &'a AtomicBool,
}

impl SamplingFrontend for CliSamplingFrontend<'_> {
    fn interrupted(&self) -> bool {
        !self.running.load(Ordering::SeqCst)
    }
    fn show_stats(&self) -> bool {
        self.show_stats
    }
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
        if let Some(command) = self.initial_command.take() {
            // try_recv has not accepted a client yet, so this startup command
            // cannot send an unsolicited reply.
            return Ok(Some(command));
        }
        let command = control.try_recv()?;
        if let Some(command @ (SessionCommand::Pause | SessionCommand::Resume)) = command {
            if let Some(dir) = self.child_control_dir {
                if let Err(error) = control::write_collection_state(dir, command) {
                    control.respond_err(command, error);
                    return Ok(None);
                }
            }
        }
        Ok(command)
    }

    fn progress(&mut self, progress: SamplingProgress, timing: &SampleTiming) {
        maybe_print_progress(timing, progress, self.show_stats);
    }
    fn event(&mut self, event: LoopEvent) {
        match event {
            LoopEvent::SamplingRateLow { requested_interval, observed_interval } => warn_with(
                sampling_rate_warning(requested_interval, observed_interval),
            ),
            LoopEvent::Interrupted => {
                if !internal_subprocess_profiler_active() {
                    write_status_line(format_args!(
                        "{} Interrupted by user",
                        symbols::BULLET.yellow()
                    ));
                }
            }
            LoopEvent::Resumed => write_status_line(format_args!(
                "{} Collection resumed",
                symbols::BULLET.green()
            )),
            LoopEvent::Paused => write_status_line(format_args!(
                "{} Collection paused",
                symbols::BULLET.yellow()
            )),
            LoopEvent::StoppedViaControl => write_status_line(format_args!(
                "{} Stopped via control channel",
                symbols::BULLET.cyan()
            )),
            LoopEvent::ExecTransition { pid, previous, current } => warn_with(
                CliDiagnostic::warning(format!(
                    "Target process {pid} changed process image; writing the profile collected before exec."
                ))
                .detail(format!("'{previous}' -> '{current}'")),
            ),
            LoopEvent::SnapshotUnsupported => warn_with(
                CliDiagnostic::warning(
                    "Chronon can't create local snapshots for Pyroscope streaming output.",
                )
                .detail("Completed profile windows are already uploaded continuously.")
                .fix("Query the running profile in Pyroscope or Grafana instead."),
            ),
        }
    }
    fn snapshot(
        &mut self,
        control: &mut SessionControl,
        collector: &mut SamplingCollector,
    ) -> Result<String, String> {
        self.snapshot
            .write(control, collector, self.child_control_dir)
            .map_err(|e| e.to_string())
    }
    fn respond(
        &mut self,
        command: SessionCommand,
        outcome: Result<Option<&str>, &dyn fmt::Display>,
    ) {
        let Some(channel) = self.control.as_deref_mut() else {
            return;
        };
        match (outcome, command, self.child_control_dir) {
            (Ok(_), SessionCommand::Pause | SessionCommand::Resume, Some(dir)) => {
                match broadcast_command(Some(dir), command) {
                    Ok(bcast) => {
                        let detail = broadcast_detail(String::new(), &bcast);
                        channel
                            .respond_ok(command, (!detail.is_empty()).then_some(detail.as_str()));
                    }
                    Err(error) => channel.respond_err(command, error),
                }
            }
            (Ok(detail), _, _) => channel.respond_ok(command, detail),
            (Err(error), _, _) => channel.respond_err(command, error),
        }
    }
}

impl SnapshotSink<'_> {
    fn write(
        &self,
        session_control: &mut SessionControl,
        collector: &mut SamplingCollector,
        child_control_dir: Option<&std::path::Path>,
    ) -> Result<String, SnapshotError> {
        match self {
            SnapshotSink::Direct { output_base } => {
                // A failed or empty write releases its number for the next
                // request. A successful write commits the number.
                let sequence = reserve_snapshot_sequence(session_control)?;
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
                let bcast = broadcast_command(child_control_dir, SessionCommand::Snapshot)
                    .map_err(SnapshotError::Write)?;
                Ok(broadcast_detail(reply_path, &bcast))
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
    let initial_command = if internal_subprocess_profiler_active() {
        std::env::var_os(crate::cli::child_env::SUBPROCESS_CONTROL_DIR_ENV)
            .map(|dir| control::read_collection_state(std::path::Path::new(&dir)))
            .transpose()
            .map_err(|error| sampling_error_diagnostic(SamplingError::Control(error)))?
    } else {
        None
    };
    let mut frontend = CliSamplingFrontend {
        control,
        next_control_poll: None,
        snapshot,
        child_control_dir,
        initial_command,
        interactive: std::io::stderr().is_terminal() && progress_ui_enabled(),
        show_stats,
        running,
    };
    chronon::capture::run::sample_loop::sample_loop(
        unwinder,
        collector,
        timing,
        LoopPolicy {
            pacing: Pacing::Deadline,
            target: TargetPolicy::Watch(attach),
            commands: CommandPoll::BeforePacing,
        },
        &mut frontend,
    )
    .map_err(sampling_error_diagnostic)
}

fn sampling_error_diagnostic(error: SamplingError) -> CliDiagnostic {
    match error {
        SamplingError::Probe(cause) => CliDiagnostic::error(cause.to_string()),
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
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};

    use super::{
        advance_sample_deadline, control_poll_due, CliSamplingFrontend, SampleRateDisplay,
        SamplingFrontend, SnapshotSink, CONTROL_POLL_INTERVAL,
    };

    #[test]
    fn absent_control_channel_does_not_schedule_polling() {
        let mut frontend = CliSamplingFrontend {
            control: None,
            next_control_poll: None,
            snapshot: SnapshotSink::Direct { output_base: "" },
            child_control_dir: None,
            initial_command: None,
            interactive: false,
            show_stats: false,
            running: &std::sync::atomic::AtomicBool::new(true),
        };

        assert!(frontend.poll_command(Instant::now()).unwrap().is_none());
        assert!(frontend.next_control_poll.is_none());
    }

    #[test]
    fn collection_state_write_failure_does_not_reach_sampling_loop() {
        use super::{control, SessionCommand};

        for (current, requested) in [
            (SessionCommand::Resume, SessionCommand::Pause),
            (SessionCommand::Pause, SessionCommand::Resume),
        ] {
            let dir = tempfile::tempdir().unwrap();
            control::write_collection_state(dir.path(), current).unwrap();
            std::fs::create_dir(dir.path().join("collection.part")).unwrap();
            let path = dir.path().join("control.sock");
            let mut channel =
                control::parse_control_spec(&format!("unix:{}", path.display()), None).unwrap();
            let mut client = UnixStream::connect(path).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            writeln!(client, "{}", requested.as_str()).unwrap();
            let mut frontend = CliSamplingFrontend {
                control: Some(&mut channel),
                next_control_poll: None,
                snapshot: SnapshotSink::Direct { output_base: "" },
                child_control_dir: Some(dir.path()),
                initial_command: None,
                interactive: false,
                show_stats: false,
                running: &std::sync::atomic::AtomicBool::new(true),
            };

            assert_eq!(frontend.poll_command(Instant::now()).unwrap(), None);
            assert_eq!(control::read_collection_state(dir.path()).unwrap(), current);
            let mut reply = String::new();
            BufReader::new(&mut client).read_line(&mut reply).unwrap();
            assert!(
                reply.starts_with(&format!("err {} ", requested.as_str())),
                "{reply}"
            );

            std::fs::remove_dir(dir.path().join("collection.part")).unwrap();
            writeln!(client, "{}", requested.as_str()).unwrap();
            assert_eq!(
                frontend
                    .poll_command(Instant::now() + CONTROL_POLL_INTERVAL)
                    .unwrap(),
                Some(requested)
            );
            assert_eq!(
                control::read_collection_state(dir.path()).unwrap(),
                requested
            );
        }
    }

    #[test]
    fn collection_command_reply_reports_enumeration_failure() {
        use super::{control, SessionCommand};

        let dir = tempfile::tempdir().unwrap();
        let workers = dir.path().join("workers");
        std::fs::create_dir(&workers).unwrap();
        let path = dir.path().join("control.sock");
        let mut channel =
            control::parse_control_spec(&format!("unix:{}", path.display()), None).unwrap();
        let mut client = UnixStream::connect(path).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        writeln!(client, "disable").unwrap();
        let mut frontend = CliSamplingFrontend {
            control: Some(&mut channel),
            next_control_poll: None,
            snapshot: SnapshotSink::Direct { output_base: "" },
            child_control_dir: Some(&workers),
            initial_command: None,
            interactive: false,
            show_stats: false,
            running: &std::sync::atomic::AtomicBool::new(true),
        };
        assert_eq!(
            frontend.poll_command(Instant::now()).unwrap(),
            Some(SessionCommand::Pause)
        );
        std::fs::remove_dir_all(&workers).unwrap();

        frontend.respond(SessionCommand::Pause, Ok(None));

        let mut reply = String::new();
        BufReader::new(client).read_line(&mut reply).unwrap();
        assert!(reply.starts_with("err disable "), "{reply}");
        assert!(
            reply.contains("failed to enumerate worker control sockets"),
            "{reply}"
        );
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

    #[test]
    fn sampling_rate_warning_recommends_supported_rates_with_headroom() {
        for (requested, observed, percent, rate) in [
            (1_000_000, 5_000_000, "20.0%", Some("100")),
            (10_000_000, 50_000_000, "20.0%", Some("16")),
            (1, 12_293, "<0.1%", Some("100")),
            (1_000_000, 900_000_000, "0.1%", Some("1")),
            (1_000_000, 2_000_000_000, "<0.1%", None),
        ] {
            let message = super::sampling_rate_warning(
                Duration::from_nanos(requested),
                Duration::from_nanos(observed),
            )
            .render();
            assert!(message.contains(percent) && message.contains("measured average"));
            let recommendation = message
                .split_once("Try --rate ")
                .map(|(_, help)| help.split_whitespace().next().unwrap());
            assert_eq!(recommendation, rate);
            assert!(recommendation.is_none_or(|rate| super::super::parse_rate_arg(rate).is_ok()));
            assert!(recommendation.is_some() || message.contains("lowest supported rate"));
        }
    }
}
