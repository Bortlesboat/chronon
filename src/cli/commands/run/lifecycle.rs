//! Process lifecycle helpers for profiling runs.
//!
//! Provides subprocess tracking, child cleanup, early-exit detection,
//! exec-transition monitoring, and process-gone confirmation used by both the
//! attach and spawn profiling paths.

use chronon_suspend::ProcessExit;
use colored::Colorize;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::Sender;
use std::sync::Arc;

use crate::cli::output::{
    internal_subprocess_profiler_active, warn_with, write_status_line, CliDiagnostic,
};
use crate::cli::{OutputFormat, ProfileMode};
use crate::profiler::bundle::ensure_bundle_dir;
use crate::profiler::unwinder::InitializedAnyUnwinder;
use crate::subprocess_tracker;

use super::RunConfig;

#[cfg(all(test, target_os = "linux"))]
use crate::profiler::run::lifecycle::shutdown_profiled_child;
use crate::profiler::run::lifecycle::EarlyChildExitError;
#[cfg(test)]
use crate::profiler::run::lifecycle::{
    kill_direct_children_best_effort, kill_pid_best_effort, ProcessWatch,
    PROCESS_GONE_PROBE_INTERVAL,
};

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
        self.shutdown_while_waiting(|| {});
    }

    pub(super) fn shutdown_while_waiting(&mut self, mut on_wait: impl FnMut()) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }

        let Some(handle) = self.handle.take() else {
            return;
        };

        while !handle.is_finished() {
            on_wait();
            std::thread::sleep(subprocess_tracker::SHUTDOWN_POLL_INTERVAL);
        }
        match handle.join() {
            Ok(run) => subprocess_tracker::wait_for_children(self.root_pid, run, on_wait),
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
        pyroscope.service_name = Some(crate::profiler::collector::pyroscope_fallback_service_name(
            pid,
        ));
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

    let sub_config = crate::cli::child_command::SubprocessConfig {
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

pub(super) fn early_child_exit_failure(
    error: EarlyChildExitError,
    context: &str,
) -> BootstrapFailure {
    match error {
        EarlyChildExitError::ProcessId(error) => BootstrapFailure::new(
            CliDiagnostic::error("Chronon couldn't represent the spawned process ID.")
                .cause(error.to_string()),
        ),
        EarlyChildExitError::Inspect(error) => BootstrapFailure::new(
            CliDiagnostic::error("Chronon couldn't inspect the spawned process.")
                .cause(error.to_string())
                .fix("Check the child-process permissions and retry."),
        ),
        EarlyChildExitError::Wait(error) => BootstrapFailure::new(
            CliDiagnostic::error("Chronon couldn't read the spawned process exit status.")
                .cause(error.to_string())
                .fix("Check the child-process permissions and retry."),
        ),
        EarlyChildExitError::Exited { status, exit } => {
            let cause = match status {
                Some(status) => format!("The process exited {context} with status {status}."),
                None => format!("The process exited {context}."),
            };
            BootstrapFailure::with_exit(
                CliDiagnostic::error("The spawned process exited before profiling could start.")
                    .cause(cause)
                    .fix("Run a longer-lived command, or attach to an already-running process with `--pid`."),
                exit,
            )
        }
    }
}

pub(super) fn exception_detection_unsupported_diagnostic() -> CliDiagnostic {
    CliDiagnostic::error("Exception profiling requires Python 3.15 or later.")
        .detail("The target process does not expose the runtime support Chronon needs to detect active exceptions.")
        .fix("Use `--mode wall`, `--mode cpu`, or `--mode gil`, or profile a Python 3.15 process.")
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
    crate::profiler::run::attach::ensure_exception_detection_supported(
        mode.to_profiling_mode(),
        unwinder,
    )
    .map_err(|_| exception_detection_unsupported_diagnostic())
}

pub(super) fn bundle_dir_create_error(err: std::io::Error) -> CliDiagnostic {
    CliDiagnostic::error("Chronon couldn't create the merged replay bundle directory.")
        .cause(err.to_string())
        .fix("Check the output path and directory permissions, then retry.")
}

#[cfg(test)]
#[path = "lifecycle_tests.rs"]
mod tests;
