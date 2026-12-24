//! Subprocess tracking for profiling a whole process tree.
//!
//! Discovers every process below the profiled target and spawns a new
//! `chronon` instance for each eligible one.  One tracker follows the whole
//! tree: the spawned profilers only sample, so a Python process is found even
//! when the processes between it and the root are never profiled.

use std::process::{Child, ExitStatus};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use colored::Colorize;

use crate::cli::child_command::{spawn_profiler, subprocess_mode_tag, SubprocessConfig};
use crate::cli::output::{symbols, write_status_line, write_summary_line, write_warning_line};
use crate::cli::CaptureOptions;
use crate::profiler::subprocess::{
    python_readiness_grace_window, PendingPythonPollOutcome, PendingPythonSubprocesses,
    SubprocessSummary, SUBPROCESS_EXIT_ATTACH_FAILED, SUBPROCESS_EXIT_TARGET_GONE,
};

use chronon_process::children::ChildProcessMonitor;
use chronon_process::Pid;

pub(crate) const SHUTDOWN_POLL_INTERVAL: Duration = Duration::from_millis(100);
const MAX_CHILD_PROFILERS: usize = 100;
const CHILD_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);
/// Internal profiler processes and classification counts from one tracker run.
pub(crate) struct TrackerRun {
    children: Vec<(i32, Child)>,
    summary: SubprocessSummary,
}

/// Control directory shared by the root and all its worker profilers.
#[must_use]
pub(crate) fn child_control_dir() -> std::path::PathBuf {
    std::env::temp_dir().join(format!("chronon-ctl-{}", std::process::id()))
}

fn subprocess_tracker_mode_label(capture: CaptureOptions) -> String {
    let tag = subprocess_mode_tag(capture);
    if capture.native_only() || capture.native() {
        tag.to_string()
    } else {
        format!("{tag} attach")
    }
}

pub(crate) fn subprocess_tracking_enabled_message(config: &SubprocessConfig) -> String {
    let mode_name = config.opts.capture.mode().name();
    if config.opts.capture.native_only() {
        format!(
            "Subprocess tracking enabled ({}; --mode {}; all children; no Python readiness wait)",
            subprocess_tracker_mode_label(config.opts.capture),
            mode_name
        )
    } else {
        format!(
            "Subprocess tracking enabled ({}; --mode {}; Python children only; grace {:?})",
            subprocess_tracker_mode_label(config.opts.capture),
            mode_name,
            python_readiness_grace_window(config.startup_timeout)
        )
    }
}

fn running_profilers(run: &mut TrackerRun) -> usize {
    run.children
        .iter_mut()
        .map(|(_, child)| child.try_wait())
        .filter(|status| !matches!(status, Ok(Some(_))))
        .count()
}

fn format_subprocess_summary(summary: &SubprocessSummary) -> String {
    let mut segments = vec![
        format!("{} discovered", summary.discovered),
        format!("{} attached", summary.attached()),
        format!("{} exited before attach", summary.exited_before_attach),
    ];
    if summary.never_became_python > 0 {
        segments.push(format!(
            "{} never became Python",
            summary.never_became_python
        ));
    }
    if summary.failed_to_attach > 0 {
        segments.push(format!("{} failed to attach", summary.failed_to_attach));
    }
    format!("Subprocess summary: {}", segments.join(", "))
}

fn log_subprocess_summary(root_pid: i32, summary: &SubprocessSummary) {
    tracing::debug!(
        target: "chronon::subprocess",
        root_pid,
        discovered = summary.discovered,
        attached = summary.attached(),
        exited_before_attach = summary.exited_before_attach,
        never_became_python = summary.never_became_python,
        failed_to_attach = summary.failed_to_attach,
        "subprocess tracking summary"
    );
}

pub(crate) fn log_subprocess_warning(
    child_pid: i32,
    capture: CaptureOptions,
    message: impl std::fmt::Display,
) {
    write_warning_line(format_args!(
        "{} Subprocess {} {} ({})",
        symbols::WARNING.yellow(),
        child_pid.to_string().yellow().bold(),
        message,
        subprocess_mode_tag(capture)
    ));
}

fn classify_child_startup_exit(status: ExitStatus) -> Option<i32> {
    match status.code() {
        Some(SUBPROCESS_EXIT_TARGET_GONE) => Some(SUBPROCESS_EXIT_TARGET_GONE),
        Some(SUBPROCESS_EXIT_ATTACH_FAILED) => Some(SUBPROCESS_EXIT_ATTACH_FAILED),
        _ => None,
    }
}

fn record_profiler_spawn_result(run: &mut TrackerRun, child_pid: i32, config: &SubprocessConfig) {
    // `spawn_profiler` forwards Pyroscope options to the child. Credentials go
    // through the environment instead of world-readable argv.
    match spawn_profiler(child_pid, config) {
        Ok(child) => {
            tracing::debug!(
                target: "chronon::subprocess",
                child_pid,
                profiler_pid = child.id(),
                mode = subprocess_mode_tag(config.opts.capture),
                "spawned internal subprocess profiler"
            );
            run.children.push((child_pid, child));
        }
        Err(reason) => {
            tracing::debug!(
                target: "chronon::subprocess::startup",
                child_pid,
                error = %reason,
                mode = subprocess_mode_tag(config.opts.capture),
                "failed to start internal subprocess profiler"
            );
            run.summary.failed_to_attach += 1;
            log_subprocess_warning(
                child_pid,
                config.opts.capture,
                format!("attach failed: {reason}"),
            );
        }
    }
}

fn record_pre_attach_outcome(
    run: &mut TrackerRun,
    outcome: PendingPythonPollOutcome,
    grace_timeout: Duration,
    capture: CaptureOptions,
) -> Vec<i32> {
    for child_pid in &outcome.disappeared {
        run.summary.exited_before_attach += 1;
        log_subprocess_warning(*child_pid, capture, "exited before Chronon could attach");
    }

    for child_pid in &outcome.timed_out {
        run.summary.never_became_python += 1;
        log_subprocess_warning(
            *child_pid,
            capture,
            format!(
                "never became Python within {} ms",
                grace_timeout.as_millis()
            ),
        );
    }

    outcome.ready
}

fn record_python_poll_outcome(
    run: &mut TrackerRun,
    outcome: PendingPythonPollOutcome,
    config: &SubprocessConfig,
    grace_timeout: Duration,
) {
    for child_pid in record_pre_attach_outcome(run, outcome, grace_timeout, config.opts.capture) {
        record_profiler_spawn_result(run, child_pid, config);
    }
}

fn is_ready_python_process(
    pid: i32,
    config: &SubprocessConfig,
) -> chronon_python_engine::Result<bool> {
    let options = config.opts.capture.attach_options();
    #[cfg(target_os = "linux")]
    match chronon_process::children::shares_parent_memory(Pid::from_raw(pid))? {
        Some(true) => return Ok(false),
        Some(false) => {}
        None => return chronon_python_engine::forked_python_child_ready(pid, options),
    }
    chronon::is_python_process_with_options(pid, options)
}

fn finalize_pending_python(
    run: &mut TrackerRun,
    pending_python: &mut PendingPythonSubprocesses,
    root_pid: i32,
    config: &SubprocessConfig,
    grace_timeout: Duration,
) {
    let drained = pending_python.take_ready(
        Instant::now(),
        grace_timeout,
        |pid| chronon_process::state::process_liveness(Pid::from_raw(pid)),
        |pid| is_ready_python_process(pid, config),
    );
    let ready = record_pre_attach_outcome(run, drained, grace_timeout, config.opts.capture);
    let ready_on_shutdown = ready.len();

    if ready_on_shutdown > 0 {
        tracing::debug!(
            target: "chronon::subprocess",
            root_pid,
            count = ready_on_shutdown,
            "tracker stopped before ready subprocesses could be attached"
        );
        run.summary.failed_to_attach += ready_on_shutdown;
    }

    let unresolved_pending = pending_python.len();
    if unresolved_pending > 0 {
        tracing::debug!(
            target: "chronon::subprocess",
            root_pid,
            count = unresolved_pending,
            "tracker stopped with unresolved pending subprocesses"
        );
        run.summary.failed_to_attach += unresolved_pending;
    }
}

/// Suppresses repeated warnings while subprocess discovery remains broken.
#[derive(Default)]
struct SubprocessPollRecovery {
    failing: bool,
}

impl SubprocessPollRecovery {
    fn recover(&mut self, root_pid: i32, result: chronon_process::Result<Vec<Pid>>) -> Vec<Pid> {
        match result {
            Ok(pids) => {
                if std::mem::take(&mut self.failing) {
                    tracing::debug!(
                        target: "chronon::subprocess",
                        root_pid,
                        "subprocess discovery polling recovered"
                    );
                }
                pids
            }
            Err(error) => {
                if self.failing {
                    tracing::trace!(
                        target: "chronon::subprocess",
                        root_pid,
                        %error,
                        "subprocess discovery poll still failing"
                    );
                } else {
                    self.failing = true;
                    tracing::warn!(
                        target: "chronon::subprocess",
                        root_pid,
                        %error,
                        "subprocess discovery poll failed; retrying"
                    );
                }
                Vec::new()
            }
        }
    }
}

/// Spawn a background thread that continuously discovers children of `root_pid`
/// and starts a `chronon` profiler for each eligible subprocess.
///
/// Returns a join handle; when the thread completes (after `running` becomes
/// false) it yields the list of spawned `(target_pid, chronon Child)` pairs.
pub(crate) fn spawn_tracker(
    root_pid: i32,
    running: Arc<AtomicBool>,
    shutdown_rx: Receiver<()>,
    config: SubprocessConfig,
) -> std::io::Result<JoinHandle<TrackerRun>> {
    let poll_interval = config.poll_interval;
    if poll_interval.is_zero() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "poll interval must be greater than zero",
        ));
    }
    let subprocess_startup_timeout = python_readiness_grace_window(config.startup_timeout);
    let mut monitor = ChildProcessMonitor::new(Pid::from_raw(root_pid));

    std::thread::Builder::new()
        .name(format!("subprocess-tracker-{root_pid}"))
        .spawn(move || {
            let mut run = TrackerRun {
                children: Vec::new(),
                summary: SubprocessSummary::default(),
            };
            let mut pending_python = PendingPythonSubprocesses::default();
            let mut poll_recovery = SubprocessPollRecovery::default();

            while running.load(Ordering::SeqCst) {
                let now = Instant::now();
                let new_pids = if running_profilers(&mut run) >= MAX_CHILD_PROFILERS {
                    // Party's full. No more guests.
                    Vec::new()
                } else {
                    poll_recovery.recover(root_pid, monitor.poll())
                };
                for child_pid in new_pids {
                    let child_pid = child_pid.as_raw();
                    run.summary.discovered += 1;

                    if config.opts.capture.native_only() {
                        record_profiler_spawn_result(&mut run, child_pid, &config);
                        continue;
                    }

                    tracing::debug!(
                        target: "chronon::subprocess",
                        child_pid,
                        root_pid,
                        "tracking subprocess for Python readiness"
                    );
                    pending_python.observe(child_pid, now);
                }

                let outcome = pending_python.take_ready(
                    now,
                    subprocess_startup_timeout,
                    |pid| chronon_process::state::process_liveness(Pid::from_raw(pid)),
                    |pid| is_ready_python_process(pid, &config),
                );
                record_python_poll_outcome(&mut run, outcome, &config, subprocess_startup_timeout);

                match shutdown_rx.recv_timeout(poll_interval) {
                    Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) => {}
                }
            }

            finalize_pending_python(
                &mut run,
                &mut pending_python,
                root_pid,
                &config,
                subprocess_startup_timeout,
            );

            run
        })
}

/// Signal all child `chronon` processes to shut down gracefully (SIGINT) and
/// wait for them to finish writing their output files.
pub(crate) fn wait_for_children(root_pid: i32, mut run: TrackerRun, mut on_wait: impl FnMut()) {
    if run.summary.discovered == 0 && run.children.is_empty() {
        return;
    }

    let total_children = run.children.len();
    if total_children > 0 {
        write_status_line(format_args!(
            "{} Shutting down {} subprocess profiler(s)...",
            symbols::BULLET.magenta(),
            total_children.to_string().yellow().bold()
        ));
    }

    struct PendingProfiler {
        target_pid: i32,
        child: Child,
    }

    fn child_pid_i32(child: &Child) -> Option<i32> {
        i32::try_from(child.id()).ok()
    }

    fn record_child_exit(
        run: &mut TrackerRun,
        target_pid: i32,
        status: ExitStatus,
        exited_with_errors: &mut usize,
    ) {
        match classify_child_startup_exit(status) {
            Some(SUBPROCESS_EXIT_TARGET_GONE) => {
                run.summary.exited_before_attach += 1;
            }
            Some(SUBPROCESS_EXIT_ATTACH_FAILED) => {
                run.summary.failed_to_attach += 1;
            }
            _ => {
                if !status.success() {
                    *exited_with_errors += 1;
                }
            }
        }
        tracing::debug!(
            target: "chronon::subprocess::shutdown",
            target_pid,
            exit_code = status.code(),
            status = %status,
            "subprocess profiler exited"
        );
    }

    fn send_sigint(child: &Child, target_pid: i32) {
        let Some(chronon_pid) = child_pid_i32(child) else {
            tracing::debug!(
                target: "chronon::subprocess::shutdown",
                "Skipping SIGINT for profiler of target pid {}: child pid out of range",
                target_pid
            );
            return;
        };

        if let Err(err) = chronon_process::state::interrupt_process(Pid::from_raw(chronon_pid)) {
            tracing::debug!(
                target: "chronon::subprocess::shutdown",
                "Failed to send SIGINT to subprocess profiler {} for target pid {}: {}",
                chronon_pid,
                target_pid,
                err
            );
        }
    }

    let children = std::mem::take(&mut run.children);
    let mut pending: Vec<PendingProfiler> = children
        .into_iter()
        .map(|(target_pid, child)| PendingProfiler { target_pid, child })
        .collect();
    let mut exited_with_errors = 0usize;
    let mut wait_failures = 0usize;
    let mut forced_cleanup_failures = 0usize;

    // Reap any already-exited profilers, recording their status and dropping
    // them from `pending`; live ones are retained.
    fn reap_exited(
        pending: &mut Vec<PendingProfiler>,
        run: &mut TrackerRun,
        exited_with_errors: &mut usize,
        wait_failures: &mut usize,
    ) {
        pending.retain_mut(|profiler| match profiler.child.try_wait() {
            Ok(Some(status)) => {
                record_child_exit(run, profiler.target_pid, status, exited_with_errors);
                false
            }
            Ok(None) => true,
            Err(error) => {
                *wait_failures += 1;
                tracing::debug!(
                    target: "chronon::subprocess::shutdown",
                    target_pid = profiler.target_pid,
                    error = %error,
                    "error waiting for subprocess profiler"
                );
                true
            }
        });
    }

    reap_exited(
        &mut pending,
        &mut run,
        &mut exited_with_errors,
        &mut wait_failures,
    );

    for profiler in &pending {
        send_sigint(&profiler.child, profiler.target_pid);
    }

    let deadline = std::time::Instant::now() + CHILD_SHUTDOWN_TIMEOUT;
    while !pending.is_empty() && std::time::Instant::now() < deadline {
        reap_exited(
            &mut pending,
            &mut run,
            &mut exited_with_errors,
            &mut wait_failures,
        );

        if !pending.is_empty() {
            on_wait();
            std::thread::sleep(SHUTDOWN_POLL_INTERVAL);
        }
    }

    let timed_out = pending.len();
    for mut profiler in pending {
        tracing::debug!(
            target: "chronon::subprocess::shutdown",
            target_pid = profiler.target_pid,
            "subprocess profiler timed out during shutdown; killing"
        );
        if let Err(error) = profiler.child.kill() {
            forced_cleanup_failures += 1;
            tracing::warn!(
                target: "chronon::subprocess::shutdown",
                target_pid = profiler.target_pid,
                %error,
                "failed to kill timed-out subprocess profiler"
            );
        }
        if let Err(error) = profiler.child.wait() {
            forced_cleanup_failures += 1;
            tracing::warn!(
                target: "chronon::subprocess::shutdown",
                target_pid = profiler.target_pid,
                %error,
                "failed to reap timed-out subprocess profiler"
            );
        }
    }

    if exited_with_errors > 0 {
        write_warning_line(format_args!(
            "{} {} attached subprocess profiler(s) exited with errors during shutdown",
            symbols::WARNING.yellow(),
            exited_with_errors.to_string().yellow().bold()
        ));
    }
    if wait_failures > 0 {
        write_warning_line(format_args!(
            "{} {} subprocess profiler wait operation(s) failed during shutdown",
            symbols::WARNING.yellow(),
            wait_failures.to_string().yellow().bold()
        ));
    }
    if timed_out > 0 {
        write_warning_line(format_args!(
            "{} {} subprocess profiler(s) did not exit in time and were killed",
            symbols::WARNING.yellow(),
            timed_out.to_string().yellow().bold()
        ));
    }
    if forced_cleanup_failures > 0 {
        write_warning_line(format_args!(
            "{} {} forced subprocess cleanup operation(s) failed",
            symbols::WARNING.yellow(),
            forced_cleanup_failures.to_string().yellow().bold()
        ));
    }

    if total_children > 0 {
        write_status_line(format_args!(
            "{} Subprocess shutdown complete",
            symbols::BULLET.green()
        ));
    }

    log_subprocess_summary(root_pid, &run.summary);
    write_summary_line(format_args!(
        "{} {}",
        symbols::BULLET.green(),
        format_subprocess_summary(&run.summary)
    ));
}

#[cfg(test)]
#[path = "subprocess_tracker_tests.rs"]
mod tests;
