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
use std::time::Duration;

use colored::Colorize;

use crate::cli::output::symbols;

use chronon::children::{self, ChildProcessMonitor};

const CHILD_EXIT_POLL_INTERVAL: Duration = Duration::from_millis(100);
const CHILD_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);

/// Configuration for subprocess tracking, mirroring the parent's CLI flags.
pub struct SubprocessConfig {
    /// Base output path (e.g., `profile.svg`).
    pub output: String,
    /// Output format CLI name (e.g., `flamegraph`).
    pub format_name: String,
    /// Sample rate string (e.g., `0`, `10k`).
    pub rate: String,
    /// Profiling mode CLI name (e.g., `wall`).
    pub mode_name: String,
    /// Enable native unwinding.
    pub native: bool,
    /// Native-only mode (skip Python detection).
    pub native_only: bool,
    /// Exclude GC frames.
    pub no_gc: bool,
    /// Blocking mode.
    pub blocking: bool,
    /// Insert synthetic opcode frames into stack output.
    pub opcodes: bool,
    /// Show Python runtime frames in native mode.
    pub show_python_runtime: bool,
    /// Compress binary output with zstd (`--format binary` only).
    pub binary_compression: bool,
    /// Skip idle threads in Gecko output.
    pub gecko_skip_idle: bool,
    /// Show detailed error statistics.
    pub show_stats: bool,
    /// Polling interval for subprocess discovery in milliseconds.
    pub poll_interval_ms: u64,
}

/// Spawn a `chronon run --pid <child_pid> --subprocesses …` process.
fn spawn_profiler(child_pid: i32, config: &SubprocessConfig) -> Option<Child> {
    let output = children::subprocess_output_path(&config.output, child_pid);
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
        .arg(&config.format_name)
        .arg("--rate")
        .arg(&config.rate)
        .arg("--mode")
        .arg(&config.mode_name)
        .arg("--subprocesses")
        .arg("--poll-interval")
        .arg(config.poll_interval_ms.to_string());

    if config.binary_compression {
        cmd.arg("--binary-compression").arg("true");
    }
    if config.native_only {
        cmd.arg("--native-only");
    } else if config.native {
        cmd.arg("--native");
    }
    if config.show_python_runtime {
        cmd.arg("--show-python-runtime");
    }
    if config.no_gc {
        cmd.arg("--no-gc");
    }
    if config.blocking {
        cmd.arg("--blocking");
    }
    if config.opcodes {
        cmd.arg("--opcodes");
    }
    if config.gecko_skip_idle {
        cmd.arg("--gecko-skip-idle");
    }
    if config.show_stats {
        cmd.arg("--show-stats");
    }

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
    let mut monitor = ChildProcessMonitor::new(root_pid, poll_interval);

    std::thread::Builder::new()
        .name(format!("subprocess-tracker-{root_pid}"))
        .spawn(move || {
            let mut chronon_children: Vec<(i32, Child)> = Vec::new();

            while running.load(Ordering::SeqCst) {
                let new_pids = monitor.poll();
                for child_pid in new_pids {
                    if !config.native_only && !chronon::is_python_process(child_pid) {
                        tracing::debug!(
                            "Skipping non-Python subprocess {} of {}",
                            child_pid,
                            root_pid
                        );
                        continue;
                    }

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
pub fn wait_for_children(children: Vec<(i32, Child)>) {
    if children.is_empty() {
        return;
    }

    eprintln!(
        "{} Waiting for {} subprocess profiler(s) to finish...",
        symbols::BULLET.magenta(),
        children.len().to_string().yellow().bold()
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
                "Skipping SIGINT for profiler of target pid {}: child pid out of range",
                target_pid
            );
            return;
        };

        if let Err(err) = chronon_process::state::interrupt_process(chronon_pid) {
            tracing::debug!(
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

    for profiler in &pending {
        send_sigint(&profiler.child, profiler.target_pid);
    }

    let deadline = std::time::Instant::now() + CHILD_SHUTDOWN_TIMEOUT;
    while !pending.is_empty() && std::time::Instant::now() < deadline {
        pending.retain_mut(|profiler| match profiler.child.try_wait() {
            Ok(Some(status)) => {
                tracing::debug!(
                    "Subprocess profiler for pid {} exited with {}",
                    profiler.target_pid,
                    status
                );
                false
            }
            Ok(None) => true,
            Err(error) => {
                tracing::debug!(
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

    for mut profiler in pending {
        eprintln!(
            "{} Subprocess profiler for pid {} did not exit in time, killing",
            "Warning:".yellow().bold(),
            profiler.target_pid
        );
        let _ = profiler.child.kill();
        let _ = profiler.child.wait();
    }
}
