//! Subprocess tracking for recursive profiling.
//!
//! Discovers child processes of the profiled target and spawns a new `chronon`
//! instance for each one.  Uses the library's [`ChildProcessMonitor`] for
//! polling and [`discover_children`] for platform-specific enumeration.

use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use colored::Colorize;

use crate::cli::output::symbols;
use crate::cli::{CaptureOptions, OutputFormat};

use chronon::children::{self, ChildProcessMonitor};

const CHILD_EXIT_POLL_INTERVAL: Duration = Duration::from_millis(100);
const CHILD_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);
const PYTHON_GRACE_WINDOW_MULTIPLIER: u64 = 3;
const PYTHON_GRACE_WINDOW_FLOOR_MS: u64 = 1_500;
pub(crate) const SUBPROCESS_PROFILER_ENV: &str = "CHRONON_SUBPROCESS_PROFILER";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingPythonSubprocess {
    pid: i32,
    first_seen_at: Instant,
}

#[derive(Debug, Default)]
struct PendingPythonSubprocesses {
    subprocesses: Vec<PendingPythonSubprocess>,
}

impl PendingPythonSubprocesses {
    fn observe(&mut self, pid: i32, now: Instant) {
        if self.subprocesses.iter().any(|pending| pending.pid == pid) {
            return;
        }

        self.subprocesses.push(PendingPythonSubprocess {
            pid,
            first_seen_at: now,
        });
    }

    fn take_ready(
        &mut self,
        now: Instant,
        grace_timeout: Duration,
        mut pid_exists: impl FnMut(i32) -> bool,
        mut is_python_process: impl FnMut(i32) -> bool,
    ) -> Vec<i32> {
        let mut ready = Vec::new();

        self.subprocesses.retain(|pending| {
            if !pid_exists(pending.pid) {
                tracing::debug!(
                    target: "chronon::subprocess",
                    child_pid = pending.pid,
                    "dropping disappeared subprocess before Python readiness"
                );
                return false;
            }

            if is_python_process(pending.pid) {
                tracing::debug!(
                    target: "chronon::subprocess",
                    child_pid = pending.pid,
                    elapsed_ms = now.saturating_duration_since(pending.first_seen_at).as_millis(),
                    "subprocess became Python within grace window"
                );
                ready.push(pending.pid);
                return false;
            }

            if now.saturating_duration_since(pending.first_seen_at) >= grace_timeout {
                tracing::debug!(
                    target: "chronon::subprocess",
                    child_pid = pending.pid,
                    grace_ms = grace_timeout.as_millis(),
                    "skipping subprocess that never became Python within grace window"
                );
                return false;
            }

            true
        });

        ready
    }
}

fn python_readiness_grace_window_ms(startup_timeout_ms: u64) -> u64 {
    startup_timeout_ms
        .saturating_mul(PYTHON_GRACE_WINDOW_MULTIPLIER)
        .max(PYTHON_GRACE_WINDOW_FLOOR_MS)
}

/// Configuration for subprocess tracking, mirroring the parent's CLI flags.
pub struct SubprocessConfig {
    /// Base output path (e.g., `profile.svg`).
    pub output: String,
    /// Output format for child profiles.
    pub format: OutputFormat,
    /// Sample rate string (e.g., `0`, `10k`).
    pub rate: String,
    /// Shared capture options copied from the parent profiling session.
    pub capture: CaptureOptions,
    /// Compress binary output with zstd (`--format binary` only).
    pub binary_compression: bool,
    /// Skip idle threads in Gecko output.
    pub gecko_skip_idle: bool,
    /// Show detailed error statistics.
    pub show_stats: bool,
    /// Polling interval for subprocess discovery in milliseconds.
    pub poll_interval_ms: u64,
    /// Startup attach/probe timeout in milliseconds.
    pub startup_timeout_ms: u64,
}

/// Spawn a `chronon run --pid <child_pid> --subprocesses …` process.
fn spawn_profiler(child_pid: i32, config: &SubprocessConfig) -> Option<Child> {
    let output = children::subprocess_output_path(&config.output, child_pid);
    tracing::debug!(
        target: "chronon::subprocess",
        child_pid,
        output = %output,
        "starting subprocess profiler"
    );
    eprintln!(
        "{} Tracking subprocess {} {} {}",
        symbols::BULLET.magenta(),
        child_pid.to_string().yellow().bold(),
        "->".bright_black(),
        output.cyan()
    );

    let chronon_exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => {
            eprintln!(
                "{} Failed to resolve chronon executable: {}",
                "Warning:".yellow().bold(),
                e
            );
            return None;
        }
    };

    let mut cmd = Command::new(chronon_exe);
    cmd.arg("run")
        .arg("--pid")
        .arg(child_pid.to_string())
        .arg("--output")
        .arg(&output)
        .arg("--format")
        .arg(config.format.cli_name())
        .arg("--rate")
        .arg(&config.rate)
        .arg("--subprocesses")
        .arg("--poll-interval")
        .arg(config.poll_interval_ms.to_string())
        .arg("--startup-timeout")
        .arg(config.startup_timeout_ms.to_string());

    config.capture.append_run_flags(&mut cmd);

    if config.binary_compression {
        cmd.arg("--binary-compression").arg("true");
    }
    if config.gecko_skip_idle {
        cmd.arg("--gecko-skip-idle");
    }
    if config.show_stats {
        cmd.arg("--show-stats");
    }

    cmd.env(SUBPROCESS_PROFILER_ENV, "1");
    cmd.stdin(Stdio::null()).stdout(Stdio::null());

    match cmd.spawn() {
        Ok(child) => Some(child),
        Err(e) => {
            eprintln!(
                "{} Failed to spawn chronon for subprocess {}: {}",
                "Warning:".yellow().bold(),
                child_pid,
                e
            );
            None
        }
    }
}

/// Spawn a background thread that continuously discovers children of `root_pid`
/// and starts a `chronon` profiler for each eligible subprocess.
///
/// Returns a join handle; when the thread completes (after `running` becomes
/// false) it yields the list of spawned `(target_pid, chronon Child)` pairs.
pub fn spawn_tracker(
    root_pid: i32,
    running: Arc<AtomicBool>,
    shutdown_rx: Receiver<()>,
    config: SubprocessConfig,
) -> std::io::Result<JoinHandle<Vec<(i32, Child)>>> {
    let poll_interval = Duration::from_millis(config.poll_interval_ms);
    let subprocess_startup_timeout =
        Duration::from_millis(python_readiness_grace_window_ms(config.startup_timeout_ms));
    let mut monitor = ChildProcessMonitor::new(root_pid, poll_interval);

    std::thread::Builder::new()
        .name(format!("subprocess-tracker-{root_pid}"))
        .spawn(move || {
            let mut chronon_children: Vec<(i32, Child)> = Vec::new();
            let mut pending_python = PendingPythonSubprocesses::default();

            while running.load(Ordering::SeqCst) {
                let now = Instant::now();
                let new_pids = monitor.poll();
                for child_pid in new_pids {
                    if config.capture.native_only {
                        if let Some(child) = spawn_profiler(child_pid, &config) {
                            chronon_children.push((child_pid, child));
                        }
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

                for child_pid in pending_python.take_ready(
                    now,
                    subprocess_startup_timeout,
                    chronon_process::state::process_exists,
                    chronon::is_python_process,
                ) {
                    if let Some(child) = spawn_profiler(child_pid, &config) {
                        chronon_children.push((child_pid, child));
                    }
                }

                match shutdown_rx.recv_timeout(poll_interval) {
                    Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) => {}
                }
            }

            chronon_children
        })
}

/// Signal all child `chronon` processes to shut down gracefully (SIGINT) and
/// wait for them to finish writing their output files.
pub fn wait_for_children(root_pid: i32, children: Vec<(i32, Child)>) {
    if children.is_empty() {
        return;
    }

    let total_children = children.len();
    eprintln!(
        "{} Waiting for {} subprocess profiler(s) to finish for target pid {}...",
        symbols::BULLET.magenta(),
        total_children.to_string().yellow().bold(),
        root_pid.to_string().yellow().bold()
    );

    struct PendingProfiler {
        target_pid: i32,
        child: Child,
    }

    fn child_pid_i32(child: &Child) -> Option<i32> {
        i32::try_from(child.id()).ok()
    }

    fn send_sigint(child: &Child, target_pid: i32) {
        let Some(chronon_pid) = child_pid_i32(child) else {
            tracing::debug!(
                target: "chronon::subprocess",
                "Skipping SIGINT for profiler of target pid {}: child pid out of range",
                target_pid
            );
            return;
        };

        if let Err(err) = chronon_process::state::interrupt_process(chronon_pid) {
            tracing::debug!(
                target: "chronon::subprocess",
                "Failed to send SIGINT to subprocess profiler {} for target pid {}: {}",
                chronon_pid,
                target_pid,
                err
            );
        }
    }

    let mut pending: Vec<PendingProfiler> = children
        .into_iter()
        .map(|(target_pid, child)| PendingProfiler { target_pid, child })
        .collect();
    let mut exited_with_errors = 0usize;
    let mut wait_failures = 0usize;

    for profiler in &pending {
        send_sigint(&profiler.child, profiler.target_pid);
    }

    let deadline = std::time::Instant::now() + CHILD_SHUTDOWN_TIMEOUT;
    while !pending.is_empty() && std::time::Instant::now() < deadline {
        pending.retain_mut(|profiler| match profiler.child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    exited_with_errors += 1;
                }
                tracing::debug!(
                    target: "chronon::subprocess",
                    "Subprocess profiler for pid {} exited with {}",
                    profiler.target_pid,
                    status
                );
                false
            }
            Ok(None) => true,
            Err(error) => {
                wait_failures += 1;
                tracing::debug!(
                    target: "chronon::subprocess",
                    "Error waiting for subprocess profiler (pid {}): {}",
                    profiler.target_pid,
                    error
                );
                false
            }
        });

        if !pending.is_empty() {
            std::thread::sleep(CHILD_EXIT_POLL_INTERVAL);
        }
    }

    let timed_out = pending.len();
    for mut profiler in pending {
        eprintln!(
            "{} Subprocess profiler for pid {} did not exit in time, killing",
            "Warning:".yellow().bold(),
            profiler.target_pid
        );
        let _ = profiler.child.kill();
        let _ = profiler.child.wait();
    }

    if timed_out == 0 && exited_with_errors == 0 && wait_failures == 0 {
        eprintln!(
            "{} All {} subprocess profiler(s) finished cleanly for target pid {}.",
            symbols::BULLET.green(),
            total_children.to_string().cyan().bold(),
            root_pid.to_string().yellow().bold()
        );
    } else if timed_out == 0 && wait_failures == 0 {
        eprintln!(
            "{} {} subprocess profiler(s) finished for target pid {}, but {} exited with errors.",
            "Warning:".yellow().bold(),
            total_children.to_string().yellow().bold(),
            root_pid.to_string().yellow().bold(),
            exited_with_errors.to_string().yellow().bold()
        );
    } else {
        eprintln!(
            "{} {} subprocess profiler(s) for target pid {} did not finish cleanly ({} exited with errors, {} wait operations failed, {} were killed after timeout).",
            "Warning:".yellow().bold(),
            total_children.to_string().yellow().bold(),
            root_pid.to_string().yellow().bold(),
            exited_with_errors.to_string().yellow().bold(),
            wait_failures.to_string().yellow().bold(),
            timed_out.to_string().yellow().bold()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_python_subprocess_becomes_ready_once() {
        let now = Instant::now();
        let mut pending = PendingPythonSubprocesses::default();
        pending.observe(42, now);

        let ready = pending.take_ready(
            now + Duration::from_millis(500),
            Duration::from_millis(1_500),
            |_pid| true,
            |pid| pid == 42,
        );
        assert_eq!(ready, vec![42]);

        let second = pending.take_ready(
            now + Duration::from_millis(600),
            Duration::from_millis(1_500),
            |_pid| true,
            |_pid| true,
        );
        assert!(
            second.is_empty(),
            "ready subprocess should not be returned twice"
        );
    }

    #[test]
    fn pending_python_subprocess_drops_when_process_exits() {
        let now = Instant::now();
        let mut pending = PendingPythonSubprocesses::default();
        pending.observe(7, now);

        let ready = pending.take_ready(
            now + Duration::from_millis(250),
            Duration::from_millis(1_500),
            |_pid| false,
            |_pid| false,
        );

        assert!(ready.is_empty());
        assert!(pending.subprocesses.is_empty());
    }

    #[test]
    fn pending_python_subprocess_times_out_after_grace_window() {
        let now = Instant::now();
        let mut pending = PendingPythonSubprocesses::default();
        pending.observe(9, now);

        let ready = pending.take_ready(
            now + Duration::from_millis(1_500),
            Duration::from_millis(1_500),
            |_pid| true,
            |_pid| false,
        );

        assert!(ready.is_empty());
        assert!(pending.subprocesses.is_empty());
    }

    #[test]
    fn python_readiness_grace_window_respects_floor() {
        assert_eq!(
            python_readiness_grace_window_ms(500),
            PYTHON_GRACE_WINDOW_FLOOR_MS
        );
        assert_eq!(python_readiness_grace_window_ms(1_000), 3_000);
        assert_eq!(python_readiness_grace_window_ms(2_500), 7_500);
    }
}
