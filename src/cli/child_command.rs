//! Construction and launch of internal subprocess profiler commands.

use std::io;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use colored::Colorize;

#[cfg(target_os = "linux")]
use crate::cli::child_env::TARGET_MEMORY_ON_STDIN_ENV;
use crate::cli::child_env::{
    encode_pyroscope_headers, INTERNAL_SUBPROCESS_PROFILER_ENV, MERGE_BUNDLE_DIR_ENV,
    PYROSCOPE_BASIC_AUTH_ENV, PYROSCOPE_BEARER_TOKEN_ENV, PYROSCOPE_HEADERS_ENV,
    SUBPROCESS_CONTROL_DIR_ENV,
};
use crate::cli::commands::run::RunOptions;
use crate::cli::labels::LabelFromEnvArg;
use crate::cli::output::{symbols, write_status_line};
use crate::cli::{CaptureOptions, OutputFormat, ProfileMode};
use crate::profiler::bundle as merge_bundle;
use crate::pyroscope::{PyroscopeAuth, PyroscopeOptions};
use chronon_process::children;
use chronon_process::Pid;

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

/// Configuration for subprocess tracking, mirroring the parent's CLI flags.
pub(crate) struct SubprocessConfig {
    /// Base output path (e.g., `profile.svg`).
    pub(crate) output: String,
    /// Output formats for child profiles.
    pub(crate) formats: Vec<OutputFormat>,
    /// Target sample rate per captured thread.
    pub(crate) rate: crate::cli::commands::run::SampleRate,
    pub(crate) opts: RunOptions,
    /// Suppress status/progress output in spawned child profilers.
    pub(crate) quiet: bool,
    /// Polling interval for subprocess discovery.
    pub(crate) poll_interval: Duration,
    /// Startup attach/probe timeout.
    pub(crate) startup_timeout: Duration,
    /// Optional bundle directory for merged binary subprocess spools.
    pub(crate) bundle_dir: Option<std::path::PathBuf>,
    /// Directory where workers bind their control sockets.
    pub(crate) control_dir: Option<std::path::PathBuf>,
}

/// Copy Pyroscope options to a child command, keeping credentials out of argv.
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
            .arg(LabelFromEnvArg { name, variable }.to_string());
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
        match encode_pyroscope_headers(&opts.headers) {
            Ok(headers) => {
                cmd.env(PYROSCOPE_HEADERS_ENV, headers);
            }
            Err(error) => {
                tracing::warn!(target: "chronon::subprocess_tracker", %error, "could not serialize Pyroscope headers for subprocess");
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

/// Spawn a `chronon run --pid <child_pid> …` process. The root tracker follows
/// the whole tree, so the child profiler tracks nothing itself.
pub(crate) fn build_profiler_command(
    chronon_exe: &Path,
    child_pid: i32,
    output: &str,
    config: &SubprocessConfig,
) -> Command {
    let mut cmd = Command::new(chronon_exe);
    #[cfg(all(target_os = "linux", feature = "experimental-event-wait"))]
    chronon_suspend::configure_experimental_event_wait_child(&mut cmd);
    let bundle_dir = config.bundle_dir.as_ref();
    let (child_formats, child_capture): (&[OutputFormat], _) = match bundle_dir {
        Some(_) if config.formats.contains(&OutputFormat::Gecko) => {
            let mut capture = config.opts.capture;
            capture.set_mode(ProfileMode::All);
            (&[OutputFormat::Binary], capture)
        }
        Some(_) => (&[OutputFormat::Binary], config.opts.capture),
        None => (&config.formats, config.opts.capture),
    };

    cmd.arg("run")
        .arg("--pid")
        .arg(child_pid.to_string())
        .arg("--output")
        .arg(output)
        .arg("--rate")
        .arg(config.rate.cli_value())
        .arg("--startup-timeout")
        .arg(crate::cli::duration::format_for_round_trip(
            config.startup_timeout,
        ));

    for format in child_formats {
        cmd.arg("--format").arg(format.cli_name());
    }

    child_capture.append_run_flags(&mut cmd);

    if let Some(control_dir) = config.control_dir.as_ref() {
        let socket = control_dir.join(format!("{child_pid}.sock"));
        cmd.arg("--control")
            .arg(format!("unix:{}", socket.display()));
        cmd.env(SUBPROCESS_CONTROL_DIR_ENV, control_dir);
    } else {
        cmd.env_remove(SUBPROCESS_CONTROL_DIR_ENV);
    }

    if child_formats.contains(&OutputFormat::Binary) {
        cmd.arg("--binary-compression")
            .arg(config.opts.binary_compression_enabled().to_string());
    }
    if config.opts.gecko_skip_idle && child_formats.contains(&OutputFormat::Gecko) {
        cmd.arg("--gecko-skip-idle");
    }
    if config.opts.full_filenames {
        cmd.arg("--full-filenames");
    }
    for label in &config.opts.labels {
        cmd.arg("--label").arg(label.to_string());
    }
    for selector in &config.opts.labels_from_env {
        cmd.arg("--label-from-env").arg(selector.to_string());
    }
    if child_formats.contains(&OutputFormat::Pyroscope) {
        append_pyroscope_run_flags(&config.opts.pyroscope, &mut cmd);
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

/// Give the child profiler access to a target that only we may attach to.
///
/// With Yama's `ptrace_scope=1`, a process may only access its descendants. The
/// target descends from us but not from the child profiler, so we open the
/// target's memory and pass it on as stdin. That does not let the child profiler
/// stop threads or read their syscalls, so captures that do are left to fail.
#[cfg(target_os = "linux")]
pub(crate) fn pass_target_memory(cmd: &mut Command, child_pid: i32, capture: CaptureOptions) {
    if capture.blocking() || capture.native_enabled() || capture.syscalls() {
        return;
    }
    if let Ok(memory) = chronon_process::open_memory(child_pid) {
        cmd.stdin(memory).env(TARGET_MEMORY_ON_STDIN_ENV, "1");
    }
}

/// Start an internal profiler with the derived child output path.
pub(crate) fn spawn_profiler(child_pid: i32, config: &SubprocessConfig) -> io::Result<Child> {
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
    #[cfg(target_os = "linux")]
    {
        cmd.env_remove(TARGET_MEMORY_ON_STDIN_ENV);
        if !std::fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope")
            .is_ok_and(|scope| scope.trim() == "0")
        {
            pass_target_memory(&mut cmd, child_pid, config.opts.capture);
        }
    }
    tracing::debug!(
        target: "chronon::subprocess",
        child_pid,
        output = %output,
        mode = subprocess_mode_tag(config.opts.capture),
        "spawning internal subprocess profiler"
    );

    cmd.spawn().map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("couldn't start internal profiler: {error}"),
        )
    })
}
