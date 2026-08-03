//! Subprocess tracking for recursive profiling.
//!
//! Discovers child processes of the profiled target and spawns a new `chronon`
//! instance for each one.  Uses the library's [`ChildProcessMonitor`] for
//! polling and `discover_children` for platform-specific enumeration.

use std::io;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use colored::Colorize;

use crate::cli::output::{
    symbols, write_status_line, write_summary_line, write_warning_line,
    INTERNAL_SUBPROCESS_PROFILER_ENV, MERGE_BUNDLE_DIR_ENV, PYROSCOPE_BASIC_AUTH_ENV,
    PYROSCOPE_BEARER_TOKEN_ENV, PYROSCOPE_HEADERS_ENV,
};
use crate::cli::{
    merge_bundle, CaptureOptions, LabelFromEnv, OutputFormat, ProfileLabel, ProfileMode,
};
use crate::pyroscope::{PyroscopeAuth, PyroscopeOptions};

use chronon_process::children::{self, ChildProcessMonitor};
use chronon_process::Pid;

const CHILD_EXIT_POLL_INTERVAL: Duration = Duration::from_millis(100);
const CHILD_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);
const PYTHON_GRACE_WINDOW_MULTIPLIER: u32 = 3;
const PYTHON_GRACE_WINDOW_FLOOR: Duration = Duration::from_millis(1_500);

pub(crate) const SUBPROCESS_EXIT_TARGET_GONE: i32 = 40;
pub(crate) const SUBPROCESS_EXIT_ATTACH_FAILED: i32 = 42;

#[derive(Default)]
pub(crate) struct SubprocessSummary {
    pub discovered: usize,
    pub exited_before_attach: usize,
    pub never_became_python: usize,
    pub failed_to_attach: usize,
}

impl SubprocessSummary {
    fn attached(&self) -> usize {
        self.discovered.saturating_sub(
            self.exited_before_attach + self.never_became_python + self.failed_to_attach,
        )
    }
}

pub(crate) struct TrackerRun {
    children: Vec<(i32, Child)>,
    summary: SubprocessSummary,
}

#[derive(Default)]
struct PendingPythonPollOutcome {
    ready: Vec<i32>,
    disappeared: Vec<i32>,
    timed_out: Vec<i32>,
}
struct PendingPythonSubprocess {
    pid: i32,
    first_seen_at: Instant,
}

#[derive(Default)]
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
        mut process_liveness: impl FnMut(
            i32,
        ) -> chronon_process::Result<
            chronon_process::state::ProcessLiveness,
        >,
        mut is_python_process: impl FnMut(i32) -> chronon_process::Result<bool>,
    ) -> PendingPythonPollOutcome {
        let mut outcome = PendingPythonPollOutcome::default();

        self.subprocesses.retain(|pending| {
            match process_liveness(pending.pid) {
                Ok(chronon_process::state::ProcessLiveness::Gone) => {
                    tracing::debug!(
                        target: "chronon::subprocess",
                        child_pid = pending.pid,
                        "dropping disappeared subprocess before Python readiness"
                    );
                    outcome.disappeared.push(pending.pid);
                    return false;
                }
                Ok(chronon_process::state::ProcessLiveness::Alive) => {}
                Err(error) => {
                    tracing::warn!(
                        target: "chronon::subprocess",
                        child_pid = pending.pid,
                        %error,
                        "could not determine subprocess liveness"
                    );
                }
            }

            match is_python_process(pending.pid) {
                Ok(true) => {
                    tracing::debug!(
                        target: "chronon::subprocess",
                        child_pid = pending.pid,
                        elapsed_ms = now.saturating_duration_since(pending.first_seen_at).as_millis(),
                        "subprocess became Python within grace window"
                    );
                    outcome.ready.push(pending.pid);
                    return false;
                }
                Err(err) => {
                    tracing::warn!(
                        target: "chronon::subprocess",
                        child_pid = pending.pid,
                        error = %err,
                        "could not probe subprocess for Python readiness"
                    );
                }
                Ok(false) => {}
            }

            if now.saturating_duration_since(pending.first_seen_at) >= grace_timeout {
                tracing::debug!(
                    target: "chronon::subprocess",
                    child_pid = pending.pid,
                    grace_ms = grace_timeout.as_millis(),
                    "skipping subprocess that never became Python within grace window"
                );
                outcome.timed_out.push(pending.pid);
                return false;
            }

            true
        });

        outcome
    }
}

fn python_readiness_grace_window(startup_timeout: Duration) -> Duration {
    startup_timeout
        .saturating_mul(PYTHON_GRACE_WINDOW_MULTIPLIER)
        .max(PYTHON_GRACE_WINDOW_FLOOR)
}

/// Configuration for subprocess tracking, mirroring the parent's CLI flags.
pub(crate) struct SubprocessConfig {
    /// Base output path (e.g., `profile.svg`).
    pub(crate) output: String,
    /// Output formats for child profiles.
    pub(crate) formats: Vec<OutputFormat>,
    /// Target sample rate per captured thread.
    pub(crate) rate: crate::cli::commands::run::SampleRate,
    /// Shared capture options copied from the parent profiling session.
    pub(crate) capture: CaptureOptions,
    /// Compress binary output with zstd (`--format binary` only).
    pub(crate) binary_compression: bool,
    /// Skip idle threads in Gecko output.
    pub(crate) gecko_skip_idle: bool,
    /// Suppress status/progress output in spawned child profilers.
    pub(crate) quiet: bool,
    /// Show full file paths instead of basenames in output.
    pub(crate) full_filenames: bool,
    /// Invocation-level `KEY=VALUE` labels.
    pub(crate) labels: Vec<ProfileLabel>,
    /// `(label name, target env var)` pairs.
    pub(crate) labels_from_env: Vec<LabelFromEnv>,
    pub(crate) pyroscope: PyroscopeOptions,
    /// Polling interval for subprocess discovery.
    pub(crate) poll_interval: Duration,
    /// Startup attach/probe timeout.
    pub(crate) startup_timeout: Duration,
    /// Optional bundle directory for merged binary subprocess spools.
    pub(crate) bundle_dir: Option<std::path::PathBuf>,
    /// Directory where children bind snapshot fan-out sockets.
    pub(crate) control_dir: Option<std::path::PathBuf>,
}

/// Per-profiler child socket directory; nesting by parent PID avoids collisions.
#[must_use]
pub(crate) fn child_control_dir() -> std::path::PathBuf {
    std::env::temp_dir().join(format!("chronon-ctl-{}", std::process::id()))
}

#[must_use]
pub(crate) fn subprocess_mode_tag(capture: CaptureOptions) -> &'static str {
    if capture.native_only() {
        "--native-only"
    } else if capture.native() {
        "--native"
    } else {
        "python"
    }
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
    let mode_name = config.capture.mode().name();
    if config.capture.native_only() {
        format!(
            "Subprocess tracking enabled ({}; --mode {}; all children; no Python readiness wait)",
            subprocess_tracker_mode_label(config.capture),
            mode_name
        )
    } else {
        format!(
            "Subprocess tracking enabled ({}; --mode {}; Python children only; grace {:?})",
            subprocess_tracker_mode_label(config.capture),
            mode_name,
            python_readiness_grace_window(config.startup_timeout)
        )
    }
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
    match spawn_profiler(child_pid, config) {
        Ok(child) => {
            tracing::debug!(
                target: "chronon::subprocess",
                child_pid,
                profiler_pid = child.id(),
                mode = subprocess_mode_tag(config.capture),
                "spawned internal subprocess profiler"
            );
            run.children.push((child_pid, child));
        }
        Err(reason) => {
            tracing::debug!(
                target: "chronon::subprocess::startup",
                child_pid,
                error = %reason,
                mode = subprocess_mode_tag(config.capture),
                "failed to start internal subprocess profiler"
            );
            run.summary.failed_to_attach += 1;
            log_subprocess_warning(
                child_pid,
                config.capture,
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
    for child_pid in record_pre_attach_outcome(run, outcome, grace_timeout, config.capture) {
        record_profiler_spawn_result(run, child_pid, config);
    }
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
        |pid| chronon::is_python_process_with_options(pid, config.capture.attach_options()),
    );
    let ready = record_pre_attach_outcome(run, drained, grace_timeout, config.capture);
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

    let unresolved_pending = pending_python.subprocesses.len();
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

/// Forwards the Pyroscope options to a spawned child `chronon run`. Credentials go
/// through the environment rather than argv, which is world-readable via
/// `/proc/<pid>/cmdline`.
fn label_selector(name: &str, variable: &str) -> String {
    if name == variable {
        variable.to_string()
    } else {
        format!("{name}={variable}")
    }
}

fn append_pyroscope_run_flags(opts: &PyroscopeOptions, cmd: &mut Command) {
    cmd.arg("--pyroscope-base-url").arg(&opts.url);
    if let Some(service_name) = &opts.service_name {
        cmd.arg("--pyroscope-service-name").arg(service_name);
    }
    for (name, value) in &opts.labels {
        cmd.arg("--pyroscope-label").arg(format!("{name}={value}"));
    }
    for (name, variable) in &opts.labels_from_env {
        cmd.arg("--pyroscope-label-from-env")
            .arg(label_selector(name, variable));
    }
    if let Some(tenant_id) = &opts.tenant_id {
        cmd.arg("--pyroscope-tenant-id").arg(tenant_id);
    }
    match &opts.auth {
        Some(PyroscopeAuth::Basic(auth)) => {
            cmd.env(
                PYROSCOPE_BASIC_AUTH_ENV,
                format!("{}:{}", auth.username(), auth.password()),
            );
            cmd.env_remove(PYROSCOPE_BEARER_TOKEN_ENV);
        }
        Some(PyroscopeAuth::Bearer(token)) => {
            cmd.env_remove(PYROSCOPE_BASIC_AUTH_ENV);
            cmd.env(PYROSCOPE_BEARER_TOKEN_ENV, token.expose());
        }
        None => {
            cmd.env_remove(PYROSCOPE_BASIC_AUTH_ENV);
            cmd.env_remove(PYROSCOPE_BEARER_TOKEN_ENV);
        }
    }
    if opts.headers.is_empty() {
        cmd.env_remove(PYROSCOPE_HEADERS_ENV);
    } else {
        let headers = opts
            .headers
            .iter()
            .map(|header| (header.name(), header.value()))
            .collect::<Vec<_>>();
        match serde_json::to_string(&headers) {
            Ok(headers) => {
                cmd.env(PYROSCOPE_HEADERS_ENV, headers);
            }
            Err(error) => {
                tracing::warn!(%error, "could not serialize Pyroscope headers for subprocess");
                cmd.env_remove(PYROSCOPE_HEADERS_ENV);
            }
        }
    }
    cmd.arg("--pyroscope-upload-interval")
        .arg(crate::cli::duration::format_for_round_trip(
            opts.upload_interval,
        ))
        .arg("--pyroscope-upload-timeout")
        .arg(crate::cli::duration::format_for_round_trip(
            opts.upload_timeout,
        ))
        .arg("--pyroscope-queue-size")
        .arg(opts.queue_size.to_string())
        .arg("--pyroscope-max-retries")
        .arg(opts.max_retries.to_string());
}

/// Spawn a `chronon run --pid <child_pid> --subprocesses …` process.
fn build_profiler_command(
    chronon_exe: &Path,
    child_pid: i32,
    output: &str,
    config: &SubprocessConfig,
) -> Command {
    let mut cmd = Command::new(chronon_exe);
    let bundle_dir = config.bundle_dir.as_ref();
    let (child_formats, child_capture) = match bundle_dir {
        Some(_) if config.formats.contains(&OutputFormat::Gecko) => {
            let mut capture = config.capture;
            capture.set_mode(ProfileMode::All);
            (vec![OutputFormat::Binary], capture)
        }
        Some(_) => (vec![OutputFormat::Binary], config.capture),
        None => (config.formats.clone(), config.capture),
    };

    cmd.arg("run")
        .arg("--pid")
        .arg(child_pid.to_string())
        .arg("--output")
        .arg(output)
        .arg("--rate")
        .arg(config.rate.cli_value())
        .arg("--subprocesses")
        .arg("--poll-interval")
        .arg(crate::cli::duration::format_for_round_trip(
            config.poll_interval,
        ))
        .arg("--startup-timeout")
        .arg(crate::cli::duration::format_for_round_trip(
            config.startup_timeout,
        ));

    for format in &child_formats {
        cmd.arg("--format").arg(format.cli_name());
    }

    child_capture.append_run_flags(&mut cmd);

    if let Some(control_dir) = config.control_dir.as_ref() {
        let socket = control_dir.join(format!("{child_pid}.sock"));
        cmd.arg("--control")
            .arg(format!("unix:{}", socket.display()));
    }

    if child_formats.contains(&OutputFormat::Binary) {
        cmd.arg("--binary-compression")
            .arg(config.binary_compression.to_string());
    }
    if config.gecko_skip_idle && child_formats.contains(&OutputFormat::Gecko) {
        cmd.arg("--gecko-skip-idle");
    }
    if config.full_filenames {
        cmd.arg("--full-filenames");
    }
    for label in &config.labels {
        cmd.arg("--label").arg(label.to_string());
    }
    for selector in &config.labels_from_env {
        cmd.arg("--label-from-env").arg(selector.to_string());
    }
    if child_formats.contains(&OutputFormat::Pyroscope) {
        append_pyroscope_run_flags(&config.pyroscope, &mut cmd);
    }
    if config.quiet {
        cmd.arg("--quiet");
    }

    cmd.env(INTERNAL_SUBPROCESS_PROFILER_ENV, "1");
    match bundle_dir {
        Some(bundle_dir) => {
            cmd.env(MERGE_BUNDLE_DIR_ENV, bundle_dir);
        }
        None => {
            cmd.env_remove(MERGE_BUNDLE_DIR_ENV);
        }
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::null());
    cmd
}

fn spawn_profiler(child_pid: i32, config: &SubprocessConfig) -> io::Result<Child> {
    let output = config.bundle_dir.as_ref().map_or_else(
        || children::subprocess_output_path(&config.output, Pid::from_raw(child_pid)),
        |bundle_dir| {
            merge_bundle::spool_path_for_process(bundle_dir, child_pid)
                .to_string_lossy()
                .into_owned()
        },
    );
    tracing::debug!(
        target: "chronon::subprocess",
        child_pid,
        output = %output,
        "starting subprocess profiler"
    );
    write_status_line(format_args!(
        "{} Tracking subprocess {} {} {}",
        symbols::BULLET.magenta(),
        child_pid.to_string().yellow().bold(),
        "->".bright_black(),
        output.cyan()
    ));

    let chronon_exe = std::env::current_exe().map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("couldn't resolve chronon executable: {error}"),
        )
    })?;

    let mut cmd = build_profiler_command(&chronon_exe, child_pid, &output, config);
    tracing::debug!(
        target: "chronon::subprocess",
        child_pid,
        output = %output,
        mode = subprocess_mode_tag(config.capture),
        "spawning internal subprocess profiler"
    );

    cmd.spawn().map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("couldn't start internal profiler: {error}"),
        )
    })
}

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
                let new_pids = poll_recovery.recover(root_pid, monitor.poll());
                for child_pid in new_pids {
                    let child_pid = child_pid.as_raw();
                    run.summary.discovered += 1;

                    if config.capture.native_only() {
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
                    |pid| {
                        chronon::is_python_process_with_options(
                            pid,
                            config.capture.attach_options(),
                        )
                    },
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
pub(crate) fn wait_for_children(root_pid: i32, mut run: TrackerRun) {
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
            std::thread::sleep(CHILD_EXIT_POLL_INTERVAL);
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
mod tests {
    use super::*;

    #[test]
    fn subprocess_poll_recovers_after_transient_error() {
        let mut recovery = SubprocessPollRecovery::default();
        let failed = recovery.recover(
            123,
            Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "transient").into()),
        );
        assert!(recovery.failing);
        let repeated = recovery.recover(
            123,
            Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "transient").into()),
        );
        let recovered = recovery.recover(123, Ok(vec![Pid::from_raw(456)]));

        assert!(failed.is_empty());
        assert!(repeated.is_empty());
        assert_eq!(recovered, vec![Pid::from_raw(456)]);
        assert!(!recovery.failing);
    }

    fn subprocess_config(format: OutputFormat) -> SubprocessConfig {
        let Ok(rate) = crate::cli::commands::run::parse_rate_arg("150") else {
            panic!("valid test rate was rejected");
        };
        SubprocessConfig {
            output: format.default_filename().to_string(),
            formats: vec![format],
            rate,
            capture: CaptureOptions::default(),
            binary_compression: false,
            gecko_skip_idle: false,
            quiet: false,
            full_filenames: false,
            labels: Vec::new(),
            labels_from_env: Vec::new(),
            pyroscope: PyroscopeOptions::default(),
            poll_interval: Duration::from_millis(100),
            startup_timeout: Duration::from_millis(500),
            bundle_dir: None,
            control_dir: None,
        }
    }

    #[test]
    fn spawn_tracker_rejects_zero_poll_interval() {
        let mut config = subprocess_config(OutputFormat::Binary);
        config.poll_interval = Duration::ZERO;
        let (_shutdown_tx, shutdown_rx) = std::sync::mpsc::channel();

        let error = spawn_tracker(1, Arc::new(AtomicBool::new(true)), shutdown_rx, config)
            .expect_err("zero poll interval should be rejected");

        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn pending_python_subprocess_becomes_ready_once() {
        let now = Instant::now();
        let mut pending = PendingPythonSubprocesses::default();
        pending.observe(42, now);

        let ready = pending.take_ready(
            now + Duration::from_millis(500),
            Duration::from_millis(1_500),
            |_pid| Ok(chronon_process::state::ProcessLiveness::Alive),
            |pid| {
                if pid == 42 {
                    Ok(true)
                } else {
                    Ok(false)
                }
            },
        );
        assert_eq!(ready.ready, vec![42]);
        assert!(ready.disappeared.is_empty());
        assert!(ready.timed_out.is_empty());

        let second = pending.take_ready(
            now + Duration::from_millis(600),
            Duration::from_millis(1_500),
            |_pid| Ok(chronon_process::state::ProcessLiveness::Alive),
            |_pid| Ok(true),
        );
        assert!(
            second.ready.is_empty(),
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
            |_pid| Ok(chronon_process::state::ProcessLiveness::Gone),
            |_pid| Ok(false),
        );

        assert!(ready.ready.is_empty());
        assert_eq!(ready.disappeared, vec![7]);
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
            |_pid| Ok(chronon_process::state::ProcessLiveness::Alive),
            |_pid| Ok(false),
        );

        assert!(ready.ready.is_empty());
        assert_eq!(ready.timed_out, vec![9]);
        assert!(pending.subprocesses.is_empty());
    }

    #[test]
    fn pending_python_subprocess_survives_probe_failure() {
        let now = Instant::now();
        let mut pending = PendingPythonSubprocesses::default();
        pending.observe(13, now);

        let outcome = pending.take_ready(
            now + Duration::from_millis(500),
            Duration::from_millis(1_500),
            |_pid| Ok(chronon_process::state::ProcessLiveness::Alive),
            |_pid| Err(chronon_process::Error::permission_denied("EACCES")),
        );

        assert!(outcome.ready.is_empty());
        assert!(outcome.disappeared.is_empty());
        assert!(outcome.timed_out.is_empty());
        assert_eq!(
            pending.subprocesses.len(),
            1,
            "probe failure inside grace window must keep the pid pending for re-poll",
        );
    }

    #[test]
    fn python_readiness_grace_window_respects_floor() {
        assert_eq!(
            python_readiness_grace_window(Duration::from_millis(500)),
            PYTHON_GRACE_WINDOW_FLOOR
        );
        assert_eq!(
            python_readiness_grace_window(Duration::from_millis(1_000)),
            Duration::from_millis(3_000)
        );
        assert_eq!(
            python_readiness_grace_window(Duration::from_millis(2_500)),
            Duration::from_millis(7_500)
        );
    }

    #[test]
    fn tracking_enabled_message_describes_default_python_attach() {
        let config = subprocess_config(OutputFormat::Flamegraph);

        assert_eq!(
            subprocess_tracking_enabled_message(&config),
            "Subprocess tracking enabled (python attach; --mode wall; Python children only; grace 1.5s)"
        );
    }

    #[test]
    fn tracking_enabled_message_describes_native_only_mode() {
        let mut config = subprocess_config(OutputFormat::Binary);
        let Ok(rate) = crate::cli::commands::run::parse_rate_arg("1000") else {
            panic!("valid test rate was rejected");
        };
        config.rate = rate;
        config.capture.enable_native_only();
        config.binary_compression = true;

        assert_eq!(
            subprocess_tracking_enabled_message(&config),
            "Subprocess tracking enabled (--native-only; --mode wall; all children; no Python readiness wait)"
        );
    }

    #[test]
    fn subprocess_summary_omits_zero_optional_categories() {
        let summary = SubprocessSummary {
            discovered: 24,
            exited_before_attach: 3,
            never_became_python: 0,
            failed_to_attach: 0,
        };

        assert_eq!(
            format_subprocess_summary(&summary),
            "Subprocess summary: 24 discovered, 21 attached, 3 exited before attach"
        );
    }

    #[test]
    fn profiler_command_inherits_quiet_mode() {
        let mut config = subprocess_config(OutputFormat::Flamegraph);
        config.quiet = true;

        let cmd =
            build_profiler_command(Path::new("/tmp/chronon"), 4242, "profile.4242.svg", &config);

        assert!(cmd.get_args().any(|arg| arg == "--quiet"));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn profiler_command_inherits_syscall_leaf_frames() {
        // GIVEN
        let mut config = subprocess_config(OutputFormat::Gecko);
        config.capture.enable_syscalls();

        // WHEN
        let cmd = build_profiler_command(
            Path::new("/tmp/chronon"),
            4242,
            "profile.4242.gecko.json",
            &config,
        );

        // THEN
        assert!(cmd.get_args().any(|arg| arg == "--syscalls"));
    }

    #[test]
    fn profiler_command_forwards_per_child_control_socket() {
        let mut config = subprocess_config(OutputFormat::Flamegraph);
        config.control_dir = Some("/tmp/chronon-ctl-99".into());

        let cmd =
            build_profiler_command(Path::new("/tmp/chronon"), 4242, "profile.4242.svg", &config);

        let args: Vec<_> = cmd.get_args().collect();

        assert!(args
            .windows(2)
            .any(|arg| arg[0] == "--control" && arg[1] == "unix:/tmp/chronon-ctl-99/4242.sock"));
    }

    #[test]
    fn profiler_command_inherits_disabled_binary_compression() {
        let config = subprocess_config(OutputFormat::Binary);

        let cmd =
            build_profiler_command(Path::new("/tmp/chronon"), 4242, "profile.4242.bin", &config);
        let args: Vec<_> = cmd.get_args().collect();

        assert!(args
            .windows(2)
            .any(|arg| arg[0] == "--binary-compression" && arg[1] == "false"));
    }

    #[test]
    fn profiler_command_omits_control_without_control_dir() {
        let config = subprocess_config(OutputFormat::Flamegraph);

        let cmd =
            build_profiler_command(Path::new("/tmp/chronon"), 4242, "profile.4242.svg", &config);

        assert!(!cmd.get_args().any(|arg| arg == "--control"));
    }

    #[test]
    fn profiler_command_clears_stale_merge_bundle_env_without_bundle() {
        let config = subprocess_config(OutputFormat::Flamegraph);

        let cmd =
            build_profiler_command(Path::new("/tmp/chronon"), 4242, "profile.4242.svg", &config);

        assert!(cmd
            .get_envs()
            .any(|(key, value)| { key == MERGE_BUNDLE_DIR_ENV && value.is_none() }));
    }

    #[test]
    fn profiler_command_keeps_pyroscope_headers_out_of_argv() {
        let mut config = subprocess_config(OutputFormat::Pyroscope);
        config.pyroscope.service_name = Some("shared-service".to_string());
        config.pyroscope.headers =
            vec![
                crate::pyroscope::PyroscopeHeader::new("Authorization", "Bearer secret-token")
                    .unwrap(),
            ];

        let cmd = build_profiler_command(
            Path::new("/tmp/chronon"),
            4242,
            "ignored.pyroscope",
            &config,
        );
        assert!(!cmd
            .get_args()
            .any(|arg| arg.to_string_lossy().contains("secret-token")));
        let args = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy())
            .collect::<Vec<_>>();
        assert!(args
            .windows(2)
            .any(|pair| { pair[0] == "--pyroscope-service-name" && pair[1] == "shared-service" }));
        let value = cmd
            .get_envs()
            .find_map(|(key, value)| {
                if key == PYROSCOPE_HEADERS_ENV {
                    value
                } else {
                    None
                }
            })
            .unwrap();
        let headers: Vec<(String, String)> = serde_json::from_str(value.to_str().unwrap()).unwrap();

        assert_eq!(
            headers,
            vec![(
                "authorization".to_string(),
                "Bearer secret-token".to_string()
            )]
        );
        assert!(cmd
            .get_envs()
            .any(|(key, value)| { key == PYROSCOPE_BASIC_AUTH_ENV && value.is_none() }));
        assert!(cmd
            .get_envs()
            .any(|(key, value)| { key == PYROSCOPE_BEARER_TOKEN_ENV && value.is_none() }));
    }

    #[test]
    fn profiler_command_forwards_all_output_formats() {
        let mut config = subprocess_config(OutputFormat::Flamegraph);
        config.formats.push(OutputFormat::Pyroscope);

        let cmd =
            build_profiler_command(Path::new("/tmp/chronon"), 4242, "profile.4242.svg", &config);
        let args = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy())
            .collect::<Vec<_>>();

        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "--format" && pair[1] == "flamegraph"));
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "--format" && pair[1] == "pyroscope"));
    }

    #[test]
    fn profiler_command_forwards_target_environment_label_selectors() {
        let mut config = subprocess_config(OutputFormat::Pyroscope);
        config.pyroscope.labels_from_env = vec![
            ("REGION".to_string(), "REGION".to_string()),
            (
                "deployment.environment".to_string(),
                "DEPLOYMENT".to_string(),
            ),
        ];

        let cmd = build_profiler_command(
            Path::new("/tmp/chronon"),
            4242,
            "ignored.pyroscope",
            &config,
        );
        let args = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy())
            .collect::<Vec<_>>();

        let selectors = args
            .windows(2)
            .filter(|pair| pair[0] == "--pyroscope-label-from-env")
            .map(|pair| pair[1].as_ref())
            .collect::<Vec<_>>();
        assert_eq!(selectors, ["REGION", "deployment.environment=DEPLOYMENT"]);
    }

    #[test]
    fn profiler_command_forwards_labels_to_children() {
        let mut config = subprocess_config(OutputFormat::Binary);
        config.labels = vec!["rank=0".parse().unwrap(), "run=nightly".parse().unwrap()];
        config.labels_from_env = vec![
            "SLURM_PROCID".parse().unwrap(),
            "rank=SLURM_PROCID".parse().unwrap(),
        ];

        let cmd = build_profiler_command(Path::new("/tmp/chronon"), 4242, "ignored.bin", &config);
        let args = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy())
            .collect::<Vec<_>>();

        let labels = args
            .windows(2)
            .filter(|pair| pair[0] == "--label")
            .map(|pair| pair[1].as_ref())
            .collect::<Vec<_>>();
        let env_labels = args
            .windows(2)
            .filter(|pair| pair[0] == "--label-from-env")
            .map(|pair| pair[1].as_ref())
            .collect::<Vec<_>>();
        assert_eq!(labels, ["rank=0", "run=nightly"]);
        assert_eq!(env_labels, ["SLURM_PROCID", "rank=SLURM_PROCID"]);
    }

    #[test]
    fn profiler_command_keeps_bearer_tokens_out_of_argv() {
        let mut config = subprocess_config(OutputFormat::Pyroscope);
        config.pyroscope.auth = Some(PyroscopeAuth::Bearer(
            crate::pyroscope::PyroscopeBearerToken::new("secret-token").unwrap(),
        ));

        let cmd = build_profiler_command(
            Path::new("/tmp/chronon"),
            4242,
            "ignored.pyroscope",
            &config,
        );

        assert!(!cmd
            .get_args()
            .any(|arg| arg.to_string_lossy().contains("secret-token")));
        assert!(cmd.get_envs().any(|(key, value)| {
            key == PYROSCOPE_BEARER_TOKEN_ENV && value.is_some_and(|value| value == "secret-token")
        }));
        assert!(cmd
            .get_envs()
            .any(|(key, value)| key == PYROSCOPE_BASIC_AUTH_ENV && value.is_none()));
    }

    #[test]
    fn profiler_command_preserves_gecko_capture_mode_for_bundle_spools() {
        let mut config = subprocess_config(OutputFormat::Gecko);
        config.bundle_dir = Some("/tmp/chronon-bundle".into());

        let cmd = build_profiler_command(
            Path::new("/tmp/chronon"),
            4242,
            "/tmp/chronon-bundle/4242.bin",
            &config,
        );
        let args: Vec<_> = cmd.get_args().collect();

        assert!(args
            .windows(2)
            .any(|arg| arg[0] == "--format" && arg[1] == "binary"));
        assert!(args
            .windows(2)
            .any(|arg| arg[0] == "--mode" && arg[1] == "all"));
    }
}
