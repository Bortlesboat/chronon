//! Process lifecycle helpers for profiling runs.
//!
//! Provides subprocess tracking, child cleanup, early-exit detection,
//! exec-transition monitoring, and process-gone confirmation used by both the
//! attach and spawn profiling paths.

use std::process::Child;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chronon_process::state::{
    confirm_exit_immediate, kill_process, process_image_changed,
    process_image_identity_with_options, process_liveness, ProcessExitState, ProcessExitWatcher,
    ProcessImageIdentity, ProcessLiveness,
};
use chronon_process::Error as ProcessError;
use chronon_process::Pid;
use chronon_suspend::ProcessExit;
use colored::Colorize;

use crate::cli::merge_bundle::ensure_bundle_dir;
use crate::cli::output::{
    internal_subprocess_profiler_active, warn_with, write_status_line, CliDiagnostic,
};
use crate::cli::unwinder::{InitUnwinder, InitializedAnyUnwinder};
use crate::cli::{OutputFormat, ProfileMode};
use crate::subprocess_tracker;

use super::startup::is_benign_child_cleanup_error;
use super::RunConfig;

#[must_use]
pub(super) struct TrackerGuard {
    root_pid: i32,
    handle: Option<std::thread::JoinHandle<subprocess_tracker::TrackerRun>>,
    shutdown_tx: Option<Sender<()>>,
}

impl TrackerGuard {
    fn new(
        root_pid: i32,
        handle: std::thread::JoinHandle<subprocess_tracker::TrackerRun>,
        shutdown_tx: Sender<()>,
    ) -> Self {
        Self {
            root_pid,
            handle: Some(handle),
            shutdown_tx: Some(shutdown_tx),
        }
    }

    pub(super) fn shutdown(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }

        let Some(handle) = self.handle.take() else {
            return;
        };

        match handle.join() {
            Ok(run) => subprocess_tracker::wait_for_children(self.root_pid, run),
            Err(_) => {
                warn_with(
                    CliDiagnostic::warning("The subprocess tracker thread panicked.")
                        .fix("Child processes may have continued running without being profiled."),
                );
            }
        }
    }
}

impl Drop for TrackerGuard {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Rate-limit confirmation probes so suspicious steady-state runs do not turn
/// into watcher/process-existence syscalls on every iteration.
const PROCESS_GONE_PROBE_INTERVAL: Duration = Duration::from_millis(100);
const EXEC_TRANSITION_PROBE_INTERVAL: Duration = Duration::from_millis(100);
const CHILD_EXIT_GRACE_PERIOD: Duration = Duration::from_secs(1);
const FORCED_CHILD_EXIT_TIMEOUT: Duration = Duration::from_secs(1);
const CHILD_EXIT_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Spawn a background thread that discovers and profiles subprocesses of `pid`.
///
/// Returns a [`TrackerGuard`] that shuts down the tracker and waits for
/// child processes on drop. Returns `None` if the tracker thread fails to start.
#[must_use]
pub(super) fn start_subprocess_tracker(
    pid: i32,
    running: Arc<AtomicBool>,
    config: &RunConfig,
) -> Option<TrackerGuard> {
    if let Some(bundle) = config.bundle.as_ref() {
        if let Err(err) = ensure_bundle_dir(bundle.bundle_dir()) {
            if bundle.is_merge_root() {
                crate::cli::output::fatal_with(bundle_dir_create_error(err));
            } else {
                warn_with(
                    CliDiagnostic::warning(
                        "Chronon could not create the merged replay bundle directory.",
                    )
                    .cause(err.to_string())
                    .fix("Profiling will continue without subprocess merge artifacts."),
                );
                return None;
            }
        }
    }

    let mut pyroscope = config.opts.pyroscope.clone();
    if config.has_format(OutputFormat::Pyroscope) && pyroscope.service_name.is_none() {
        pyroscope.service_name =
            Some(crate::cli::collector_factory::pyroscope_fallback_service_name(pid));
    }

    // Children bind their fan-out sockets, so create the directory before spawn.
    let control_dir = config.control.as_ref().and_then(|_| {
        let dir = subprocess_tracker::child_control_dir();
        match std::fs::create_dir_all(&dir) {
            Ok(()) => Some(dir),
            Err(err) => {
                warn_with(
                    CliDiagnostic::warning(
                        "Chronon could not create the subprocess control directory.",
                    )
                    .cause(err.to_string())
                    .fix(
                        "`snapshot` will capture only the root process; subprocesses are excluded.",
                    ),
                );
                None
            }
        }
    });

    let sub_config = subprocess_tracker::SubprocessConfig {
        output: config.output.clone(),
        formats: config.formats.clone(),
        rate: config.rate,
        capture: config.opts.capture,
        binary_compression: config.opts.binary_compression_enabled(),
        gecko_skip_idle: config.opts.gecko_skip_idle,
        quiet: config.quiet,
        full_filenames: config.opts.full_filenames,
        labels: config.opts.labels.clone(),
        labels_from_env: config.opts.labels_from_env.clone(),
        pyroscope,
        poll_interval: config.poll_interval,
        startup_timeout: config.startup_timeout,
        bundle_dir: config
            .bundle
            .as_ref()
            .map(|bundle| bundle.bundle_dir().to_path_buf()),
        control_dir,
    };

    if !internal_subprocess_profiler_active() {
        write_status_line(format_args!(
            "{} {}",
            crate::cli::output::symbols::BULLET.magenta(),
            subprocess_tracker::subprocess_tracking_enabled_message(&sub_config)
                .magenta()
                .bold()
        ));
    }

    let (shutdown_tx, shutdown_rx) = std::sync::mpsc::channel();
    match subprocess_tracker::spawn_tracker(pid, running, shutdown_rx, sub_config) {
        Ok(handle) => Some(TrackerGuard::new(pid, handle, shutdown_tx)),
        Err(err) => {
            warn_with(
                CliDiagnostic::warning("Chronon could not start subprocess tracking.")
                    .cause(err.to_string())
                    .fix("Profiling will continue for the main process only."),
            );
            None
        }
    }
}

/// SIGKILL every descendant of `root_pid` (does not touch `root_pid` itself).
///
/// Without this, killing only the root leaves grandchildren behind when the
/// target is a wrapper script (e.g. `sh -c` that forks a real workload instead
/// of `exec`'ing it): the grandchild gets reparented to init and keeps running.
pub(super) fn kill_descendants(root_pid: i32) {
    // Collect first, then kill: if we killed parents inline during the walk,
    // their children would reparent to init and we'd lose them on the next
    // discover_children call (which looks them up by ppid).
    let descendants =
        match chronon_process::children::discover_all_descendants(Pid::from_raw(root_pid)) {
            Ok(descendants) => descendants,
            Err(error) => {
                tracing::warn!(
                    target: "chronon::session",
                    root_pid,
                    error = %error,
                    "failed to discover descendants during cleanup"
                );
                return;
            }
        };
    for &pid in &descendants {
        if let Err(error) = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGKILL) {
            tracing::debug!(
                target: "chronon::session",
                pid = pid.as_raw(),
                error = %error,
                "failed to kill descendant during cleanup"
            );
        }
    }
    if !descendants.is_empty() {
        tracing::debug!(
            target: "chronon::session",
            root_pid,
            killed = descendants.len(),
            "SIGKILL'd descendants of spawned target"
        );
    }
}

/// Return the spawned child's process identifier in the platform PID type.
pub(super) fn child_pid(child: &Child) -> chronon::Result<i32> {
    chronon_process::process_id_from_u32(child.id())
}

/// Kill and reap a spawned child process, including any descendants.
pub(super) fn kill_child(child: &mut Child) {
    if let Ok(pid) = child_pid(child) {
        kill_descendants(pid);
    }
    if let Err(error) = child.kill() {
        tracing::debug!(
            target: "chronon::session",
            pid = child.id(),
            error = %error,
            "failed to kill child during cleanup"
        );
    }
    reap_child(child);
}

/// Shut down a profiled spawned child after the unwinder has detached.
///
/// Give the child a short grace period to exit naturally (for example, from
/// terminal-delivered SIGINT). If it is still alive, force-kill it and reap it
/// as a normal child. If profiling followed a forked Python child, kill the
/// wrapper's direct children first so the wrapper can reap them and exit; if
/// the wrapper has already exited on its own, the promoted Python child has
/// been reparented to init and must be killed by PID directly.
pub(super) fn shutdown_profiled_child(child: &mut Child, profiled_pid: i32) -> Option<ProcessExit> {
    shutdown_profiled_child_with_reaped_root_exit(child, profiled_pid, None)
}

pub(super) fn shutdown_profiled_child_with_reaped_root_exit(
    child: &mut Child,
    profiled_pid: i32,
    reaped_root_exit: Option<ProcessExit>,
) -> Option<ProcessExit> {
    let root_pid = match child_pid(child) {
        Ok(pid) => pid,
        Err(error) => {
            tracing::warn!(
                target: "chronon::session",
                error = %error,
                "spawned child has an invalid process identifier"
            );
            let _ = child.kill();
            reap_child(child);
            return None;
        }
    };
    let following_forked_child = root_pid != profiled_pid;
    let mut exit_status: Option<ProcessExit> = if following_forked_child {
        None
    } else {
        reaped_root_exit
    };

    'shutdown: {
        if let Ok(waited_exit) = wait_for_child_exit(child, CHILD_EXIT_GRACE_PERIOD) {
            exit_status = waited_exit.or(exit_status);
            break 'shutdown;
        }

        if following_forked_child {
            tracing::debug!(
                target: "chronon::session",
                root_pid,
                profiled_pid,
                "wrapper outlived grace period; killing its direct children so it can reap them and exit"
            );
            kill_direct_children_best_effort(root_pid);
            if wait_for_child_exit(child, FORCED_CHILD_EXIT_TIMEOUT).is_ok() {
                break 'shutdown;
            }
        } else {
            // Bare-Python target: the wrapper *is* the profiled process, so
            // its descendants are subprocesses the script itself spawned
            // (multiprocessing pools, subprocess.Popen, os.fork). Killing the
            // wrapper alone reparents them to init and leaks them.
            tracing::debug!(
                target: "chronon::session",
                root_pid,
                "profiled child outlived grace period; killing descendant tree before forced kill"
            );
            kill_descendants(root_pid);
        }

        if let Err(err) = child.kill() {
            tracing::debug!(
                target: "chronon::session",
                error = %err,
                "failed to kill profiled child"
            );
        }
        if wait_for_child_exit(child, FORCED_CHILD_EXIT_TIMEOUT).is_err() {
            let pid = root_pid;
            tracing::warn!(
                target: "chronon::session",
                pid,
                "profiled child did not exit promptly after forced kill"
            );
        }
    }

    // The wrapper's death does not propagate to a promoted Python child that
    // got reparented to init (e.g. `python script.py &` then wrapper exit).
    // The existence check is for log accuracy.
    if following_forked_child
        && !matches!(
            process_liveness(Pid::from_raw(profiled_pid)),
            Ok(ProcessLiveness::Gone)
        )
    {
        tracing::debug!(
            target: "chronon::session",
            profiled_pid,
            "wrapper exited but promoted Python child still alive; killing directly"
        );
        kill_pid_best_effort(profiled_pid);
    }

    exit_status
}

pub(super) fn kill_direct_children_best_effort(root_pid: i32) {
    let children = match chronon_process::children::discover_children(Pid::from_raw(root_pid)) {
        Ok(children) => children,
        Err(error) => {
            tracing::debug!(
                target: "chronon::session",
                root_pid,
                error = %error,
                "failed to discover wrapper children during cleanup"
            );
            return;
        }
    };
    for child_pid in children {
        kill_pid_best_effort(child_pid.as_raw());
    }
}

fn kill_pid_best_effort(pid: i32) {
    match kill_process(Pid::from_raw(pid)) {
        Ok(()) | Err(ProcessError::ProcessNotFound { .. }) => {}
        Err(err) => tracing::debug!(
            target: "chronon::session",
            pid,
            error = %err,
            "failed to force-kill wrapper child"
        ),
    }
}

/// Bootstrap failure plus any child exit status recovered while unwinding it.
pub(super) struct BootstrapFailure {
    pub(super) diagnostic: CliDiagnostic,
    pub(super) exit: Option<ProcessExit>,
}

impl BootstrapFailure {
    pub(super) fn new(diagnostic: CliDiagnostic) -> Self {
        Self {
            diagnostic,
            exit: None,
        }
    }

    pub(super) fn with_exit(diagnostic: CliDiagnostic, exit: Option<ProcessExit>) -> Self {
        Self { diagnostic, exit }
    }
}

/// Detect a spawned child that exited before profiling could start.
pub(super) fn check_early_exit(child: &mut Child, context: &str) -> Result<(), BootstrapFailure> {
    let pid = child_pid(child).map_err(|error| {
        BootstrapFailure::new(
            CliDiagnostic::error("Chronon couldn't represent the spawned process ID.")
                .cause(error.to_string()),
        )
    })?;
    match process_liveness(Pid::from_raw(pid)) {
        Ok(ProcessLiveness::Alive) => return Ok(()),
        Ok(ProcessLiveness::Gone) => {}
        Err(error) => {
            return Err(BootstrapFailure::new(
                CliDiagnostic::error("Chronon couldn't inspect the spawned process.")
                    .cause(error.to_string())
                    .fix("Check the child-process permissions and retry."),
            ));
        }
    }

    let status = match child.try_wait() {
        Ok(status) => status,
        Err(error) => {
            reap_child(child);
            return Err(BootstrapFailure::new(
                CliDiagnostic::error("Chronon couldn't read the spawned process exit status.")
                    .cause(error.to_string())
                    .fix("Check the child-process permissions and retry."),
            ));
        }
    };
    let exit = status.map(ProcessExit::from_exit_status);
    reap_child(child);
    let cause = match status {
        Some(status) => format!("The process exited {context} with status {status}."),
        None => format!("The process exited {context}."),
    };
    let diagnostic =
        CliDiagnostic::error("The spawned process exited before profiling could start.")
            .cause(cause)
            .fix(
                "Run a longer-lived command, or attach to an already-running process with `--pid`.",
            );
    Err(BootstrapFailure::with_exit(diagnostic, exit))
}

/// Verify that the unwinder supports exception detection when the profiling
/// mode requires it (Python 3.15).
///
/// # Errors
///
/// Returns an error message if exception profiling was requested but the
/// target's Python version does not support it.
pub(super) fn ensure_exception_detection_supported(
    mode: &ProfileMode,
    unwinder: &InitializedAnyUnwinder,
) -> Result<(), CliDiagnostic> {
    if mode.requires_exception_detection() && !unwinder.supports_exception_detection() {
        return Err(
            CliDiagnostic::error("Exception profiling requires Python 3.15 or later.")
                .detail("The target process does not expose the runtime support Chronon needs to detect active exceptions.")
                .fix("Use `--mode wall`, `--mode cpu`, or `--mode gil`, or profile a Python 3.15 process."),
        );
    }

    Ok(())
}

/// Rate-limited watcher that detects process exit and exec transitions
/// during the sampling loop.
///
/// Probes are throttled so that steady-state sampling does not turn into
/// a process-existence syscall on every iteration.
pub(super) struct ProcessWatch {
    pid: i32,
    allow_exec_transitions: bool,
    exit_watcher: Option<ProcessExitWatcher>,
    last_exit_probe: Option<Instant>,
    last_exec_probe: Option<Instant>,
    initial_process_image: Option<ProcessImageIdentity>,
    logged_process_image_unavailable: bool,
    attach: chronon_process::ProcessAttachOptions,
}

impl ProcessWatch {
    /// Create a new watcher, capturing the process's current image identity.
    #[cfg(test)]
    pub(super) fn new(pid: i32, allow_exec_transitions: bool) -> Self {
        Self::with_options(
            pid,
            allow_exec_transitions,
            chronon_process::ProcessAttachOptions::default(),
        )
    }

    pub(super) fn with_options(
        pid: i32,
        allow_exec_transitions: bool,
        attach: chronon_process::ProcessAttachOptions,
    ) -> Self {
        let exit_watcher = match ProcessExitWatcher::try_new(Pid::from_raw(pid)) {
            Ok(watcher) => Some(watcher),
            Err(error) => {
                tracing::debug!(pid, error = %error, "process exit watcher unavailable");
                None
            }
        };

        Self {
            pid,
            allow_exec_transitions,
            exit_watcher,
            last_exit_probe: None,
            last_exec_probe: None,
            initial_process_image: match process_image_identity_with_options(
                Pid::from_raw(pid),
                attach,
            ) {
                Ok(identity) => identity,
                Err(error) => {
                    tracing::debug!(pid, %error, "initial process image unavailable");
                    None
                }
            },
            logged_process_image_unavailable: false,
            attach,
        }
    }

    /// Poll the best available authoritative process-exit watcher.
    pub(super) fn poll_authoritative_exit(&mut self) -> bool {
        let Some(watcher) = self.exit_watcher.as_mut() else {
            return false;
        };
        match watcher.poll() {
            Ok(ProcessExitState::Exited) => true,
            Ok(ProcessExitState::RunningOrUnknown) => false,
            Err(error) => {
                tracing::debug!(pid = self.pid, error = %error, "process exit watcher failed");
                self.exit_watcher = None;
                false
            }
        }
    }

    /// Check whether the process has `exec`'d since profiling started.
    ///
    /// # Errors
    ///
    /// Returns a diagnostic describing the image change if an exec transition
    /// is detected.
    pub(super) fn check_exec_transition(&mut self) -> Result<bool, CliDiagnostic> {
        if !should_run_periodic_probe(&mut self.last_exec_probe, EXEC_TRANSITION_PROBE_INTERVAL) {
            return Ok(false);
        }

        let current =
            match process_image_identity_with_options(Pid::from_raw(self.pid), self.attach) {
                Ok(current) => current,
                Err(error) => {
                    if !self.logged_process_image_unavailable {
                        tracing::debug!(pid = self.pid, %error, "process image unavailable");
                        self.logged_process_image_unavailable = true;
                    }
                    return Ok(false);
                }
            };
        if let Some(current) = current {
            if let Some(initial) = self.initial_process_image.as_ref() {
                if process_image_changed(initial, &current) {
                    if self.allow_exec_transitions {
                        tracing::debug!(
                            target: "chronon::session",
                            pid = self.pid,
                            previous_image = %initial,
                            current_image = %current,
                            "continuing after exec transition in native-only profiling session"
                        );
                        self.initial_process_image = Some(current);
                        return Ok(true);
                    }
                    return Err(CliDiagnostic::error(format!(
                        "Target process {} changed process image during profiling.",
                        self.pid
                    ))
                    .cause(format!(
                        "The process executed a new image: '{initial}' -> '{current}'."
                    ))
                    .fix("Start a new profiling session for the replacement process image."));
                }

                if initial.image_marker().is_none() && current.image_marker().is_some() {
                    self.initial_process_image = Some(current);
                }
            } else {
                self.initial_process_image = Some(current);
            }

            return Ok(false);
        }

        if !self.logged_process_image_unavailable {
            tracing::debug!(
                target: "chronon::session",
                "exec detection unavailable for pid {} (process image unreadable); continuing without exec transition checks",
                self.pid
            );
            self.logged_process_image_unavailable = true;
        }

        Ok(false)
    }

    /// Decide whether the sampling loop should exit after a sample attempt.
    ///
    /// Returns `true` if the process appears to have exited, based on
    /// error signals, zero-thread iterations, or periodic liveness probes.
    pub(super) fn should_stop_after_sample_attempt(
        &mut self,
        sample_result: &Result<(), chronon_process::Error>,
        thread_count: u32,
        error_count: &mut u64,
    ) -> bool {
        if let Err(error) = sample_result {
            let looks_like_exit = error_needs_exit_confirmation(error);
            let confirmed_source = if looks_like_exit {
                self.confirm_process_exit_immediate()
            } else {
                None
            };
            if let Some(source) = confirmed_source {
                tracing::debug!(
                    target: "chronon::session",
                    "sample_loop exit: confirmed process gone after sampler error via {} (pid={}): {}",
                    source,
                    self.pid,
                    error
                );
                return true;
            }

            if looks_like_exit {
                tracing::trace!(
                    "sample_loop: unconfirmed process-exit error (continuing): {}",
                    error
                );
            } else {
                tracing::trace!("sample_loop: sampling error (continuing): {}", error);
            }
            *error_count += 1;
        } else if let Some(source) = (thread_count == 0)
            .then(|| self.confirm_process_exit_immediate())
            .flatten()
        {
            tracing::debug!(
                target: "chronon::session",
                "sample_loop exit: confirmed process gone after empty iteration via {} (pid={})",
                source,
                self.pid
            );
            return true;
        }

        if let Some(source) = self.confirm_process_exit_periodic() {
            tracing::debug!(
                target: "chronon::session",
                "sample_loop exit: periodic probe confirmed process gone via {} (pid={})",
                source,
                self.pid
            );
            return true;
        }

        false
    }

    fn confirm_process_exit_immediate(&mut self) -> Option<&'static str> {
        match confirm_exit_immediate(&mut self.exit_watcher, Pid::from_raw(self.pid)) {
            Ok(confirmation) => confirmation,
            Err(error) => {
                tracing::debug!(pid = self.pid, error = %error, "process exit watcher failed");
                self.exit_watcher = None;
                match process_liveness(Pid::from_raw(self.pid)) {
                    Ok(ProcessLiveness::Gone) => Some("immediate process liveness fallback"),
                    Ok(ProcessLiveness::Alive) => None,
                    Err(error) => {
                        tracing::debug!(pid = self.pid, %error, "process liveness check failed");
                        None
                    }
                }
            }
        }
    }

    pub(super) fn should_stop_while_paused(&mut self) -> bool {
        if let Some(source) = self.confirm_process_exit_periodic() {
            tracing::debug!(
                target: "chronon::session",
                "sample_loop exit: periodic probe confirmed process gone while collection paused via {} (pid={})",
                source,
                self.pid
            );
            true
        } else {
            false
        }
    }

    fn confirm_process_exit_periodic(&mut self) -> Option<&'static str> {
        if !should_run_periodic_probe(&mut self.last_exit_probe, PROCESS_GONE_PROBE_INTERVAL) {
            return None;
        }

        if self.poll_authoritative_exit() {
            Some("authoritative watcher")
        } else {
            match process_liveness(Pid::from_raw(self.pid)) {
                Ok(ProcessLiveness::Gone) => Some("periodic process liveness fallback"),
                Ok(ProcessLiveness::Alive) => None,
                Err(error) => {
                    tracing::debug!(pid = self.pid, %error, "process liveness check failed");
                    None
                }
            }
        }
    }
}

fn should_run_periodic_probe(last_probe: &mut Option<Instant>, interval: Duration) -> bool {
    match last_probe {
        Some(last) if last.elapsed() < interval => false,
        _ => {
            *last_probe = Some(Instant::now());
            true
        }
    }
}

fn error_needs_exit_confirmation(error: &chronon_process::Error) -> bool {
    error.is_process_gone() || error.os_error_code() == Some(libc::ENOENT)
}

fn wait_for_child_exit(
    child: &mut Child,
    timeout: Duration,
) -> std::io::Result<Option<ProcessExit>> {
    let deadline = Instant::now() + timeout;

    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(Some(ProcessExit::from_exit_status(status))),
            Err(err) if is_benign_child_cleanup_error(&err) => return Ok(None),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(CHILD_EXIT_POLL_INTERVAL);
            }
            Ok(None) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "child did not exit before shutdown deadline",
                ));
            }
            Err(err) => {
                tracing::debug!(
                    target: "chronon::session",
                    error = %err,
                    "child try_wait failed during shutdown"
                );
                return Err(err);
            }
        }
    }
}

pub(super) fn bundle_dir_create_error(err: std::io::Error) -> CliDiagnostic {
    CliDiagnostic::error("Chronon couldn't create the merged replay bundle directory.")
        .cause(err.to_string())
        .fix("Check the output path and directory permissions, then retry.")
}

/// Reap a spawned child process after profiling.
///
/// Uses `chronon_suspend::reap_process` on Linux to handle residual ptrace-exit
/// zombies via `__WALL`. Falls back to `Child::wait()` on other platforms.
fn reap_child(child: &mut Child) {
    #[cfg(target_os = "linux")]
    {
        let pid = match child_pid(child) {
            Ok(pid) => pid,
            Err(error) => {
                tracing::warn!(
                    target: "chronon::session",
                    error = %error,
                    "spawned child has an invalid process identifier"
                );
                return;
            }
        };
        match chronon_suspend::reap_process(pid, Duration::from_secs(5)) {
            Ok(chronon_suspend::ReapProcessOutcome::Reaped) => {}
            Ok(chronon_suspend::ReapProcessOutcome::TimedOut) => tracing::warn!(
                target: "chronon::session",
                pid,
                "timed out while reaping profiled child"
            ),
            Err(error) => tracing::warn!(
                target: "chronon::session",
                pid,
                %error,
                "failed to reap profiled child"
            ),
        }
    }

    #[cfg(not(target_os = "linux"))]
    {
        if let Err(error) = child.wait() {
            tracing::warn!(
                target: "chronon::session",
                pid = child.id(),
                %error,
                "failed to reap profiled child"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    use super::shutdown_profiled_child;
    use super::{kill_direct_children_best_effort, kill_pid_best_effort, ProcessWatch};
    use chronon_process::state::{process_liveness, ProcessLiveness};
    use chronon_process::Pid;
    use std::process::{Command, Stdio};
    use std::thread;
    use std::time::{Duration, Instant};

    fn process_is_alive(pid: i32) -> bool {
        matches!(
            process_liveness(Pid::from_raw(pid)),
            Ok(ProcessLiveness::Alive)
        )
    }

    fn wait_until_all_gone(pids: &[i32], timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline && pids.iter().any(|&pid| process_is_alive(pid)) {
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn kill_pid_best_effort_swallows_already_gone_process() {
        // PID well above any plausibly-allocated value.
        kill_pid_best_effort(999_999_999);
    }

    #[test]
    #[cfg(unix)]
    fn kill_pid_best_effort_kills_live_process() {
        let mut child = Command::new("sh")
            .arg("-c")
            .arg("sleep 30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep child");
        let pid = child.id() as i32;
        assert!(process_is_alive(pid));

        kill_pid_best_effort(pid);
        wait_until_all_gone(&[pid], Duration::from_secs(5));

        assert!(
            !process_is_alive(pid),
            "kill_pid_best_effort should kill {pid}"
        );
        let _ = child.wait();
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn kill_direct_children_best_effort_kills_wrapper_children() {
        use std::io::{BufRead, BufReader};

        // A wrapper that forks two children, prints both PIDs in a single
        // line, then waits for them. Killing direct children of the wrapper
        // should take both down.
        let mut wrapper = Command::new("sh")
            .arg("-c")
            .arg("sleep 30 & C1=$! ; sleep 30 & C2=$! ; printf '%d %d\\n' \"$C1\" \"$C2\" ; wait")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn wrapper");

        let stdout = wrapper.stdout.take().expect("wrapper stdout");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader.read_line(&mut line).expect("read child pids line");
        let child_pids: Vec<i32> = line
            .split_whitespace()
            .map(|s| s.parse::<i32>().expect("parse child pid"))
            .collect();
        assert_eq!(child_pids.len(), 2, "expected two child pids, got {line:?}");
        for &pid in &child_pids {
            assert!(process_is_alive(pid), "child {pid} should be alive");
        }

        kill_direct_children_best_effort(wrapper.id() as i32);
        wait_until_all_gone(&child_pids, Duration::from_secs(5));

        for pid in child_pids {
            assert!(
                !process_is_alive(pid),
                "child {pid} should have been killed by kill_direct_children_best_effort"
            );
        }

        let _ = wrapper.kill();
        let _ = wrapper.wait();
    }

    #[test]
    fn kill_direct_children_best_effort_no_op_for_dead_root() {
        kill_direct_children_best_effort(999_999_999);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn shutdown_profiled_child_kills_reparented_python_child() {
        use std::io::{BufRead, BufReader};

        // Wrapper backgrounds a long-lived child and exits without waiting.
        // The child gets reparented to init, mirroring `python script.py &`
        // wrappers in the wild. The integration tests can't reach this
        // branch because their wrappers all `wait`.
        let mut wrapper = Command::new("sh")
            .arg("-c")
            .arg("sleep 60 & C=$! ; printf '%d\\n' \"$C\"")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn wrapper");

        let stdout = wrapper.stdout.take().expect("wrapper stdout");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader.read_line(&mut line).expect("read child pid");
        let child_pid: i32 = line.trim().parse().expect("parse child pid");

        wrapper.wait().expect("wrapper exits on its own");
        assert!(
            process_is_alive(child_pid),
            "backgrounded child {child_pid} should outlive the wrapper"
        );

        shutdown_profiled_child(&mut wrapper, child_pid);
        // SIGKILL delivery to the reparented child is async, so poll briefly.
        wait_until_all_gone(&[child_pid], Duration::from_secs(5));

        assert!(
            !process_is_alive(child_pid),
            "shutdown_profiled_child should kill the reparented child {child_pid}"
        );
    }

    #[test]
    fn immediate_exit_confirmation_detects_child_exit() {
        let mut child = Command::new("sh")
            .arg("-c")
            .arg("sleep 30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep child");

        let mut watch = ProcessWatch::new(child.id() as i32, false);
        assert!(!watch.poll_authoritative_exit());

        child.kill().expect("kill child");

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_exit = false;
        while Instant::now() < deadline {
            if watch.confirm_process_exit_immediate().is_some() {
                saw_exit = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }

        let _ = child.wait();
        assert!(saw_exit, "process watch should confirm child exit promptly");
    }

    #[test]
    fn immediate_exit_confirmation_uses_process_exists_fallback_without_watcher() {
        let mut watch = ProcessWatch::new(999_999_999, false);
        assert_eq!(
            watch.confirm_process_exit_immediate(),
            Some("immediate process liveness fallback")
        );
    }

    #[test]
    fn periodic_exit_confirmation_detects_child_exit_on_probe() {
        let mut child = Command::new("sh")
            .arg("-c")
            .arg("sleep 30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep child");

        let mut watch = ProcessWatch::new(child.id() as i32, false);

        child.kill().expect("kill child");

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut source = None;
        while Instant::now() < deadline {
            source = watch.confirm_process_exit_periodic();
            if source.is_some() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }

        let _ = child.wait();
        assert!(
            source.is_some(),
            "periodic confirmation should detect child exit"
        );
    }

    #[test]
    fn periodic_exit_confirmation_throttles_process_exists_fallback() {
        let mut watch = ProcessWatch::new(999_999_999, false);
        watch.exit_watcher = None;

        assert_eq!(
            watch.confirm_process_exit_periodic(),
            Some("periodic process liveness fallback")
        );
        assert_eq!(
            watch.confirm_process_exit_periodic(),
            None,
            "periodic fallback should respect the probe interval"
        );

        watch.last_exit_probe = Some(
            Instant::now()
                .checked_sub(super::PROCESS_GONE_PROBE_INTERVAL + Duration::from_millis(1))
                .expect("construct elapsed instant"),
        );
        assert_eq!(
            watch.confirm_process_exit_periodic(),
            Some("periodic process liveness fallback")
        );
    }
}
