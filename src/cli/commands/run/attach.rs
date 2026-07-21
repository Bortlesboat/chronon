//! Attach-to-running-process path for the `run` command.
//!
//! Handles `chronon run --pid <PID>`: detects whether the target is Python,
//! creates the appropriate unwinder, and enters the profiling loop.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;
use std::{fmt, process};

#[cfg(feature = "native")]
use chronon::ThreadSelection;
use chronon_process::startup::ExecutableKind;
use chronon_process::state::process_exists;
use colored::Colorize;

#[cfg(not(feature = "native"))]
use crate::cli::output::native_feature_required_diagnostic;
#[cfg(feature = "native")]
use crate::cli::output::target_error_diagnostic;
use crate::cli::output::write_status_line;
use crate::cli::output::{
    detected_unsupported_python_runtime, ensure_process_exists, fatal_with,
    internal_subprocess_profiler_active, symbols, target_pid_diagnostic, write_ui_line,
    UiEventKind,
};
#[cfg(feature = "native")]
use crate::cli::unwinder::AnyUnwinder;
use crate::cli::unwinder::{InitializedAnyUnwinder, UninitUnwinder};
use crate::subprocess_tracker::{
    log_subprocess_warning, subprocess_mode_tag, SUBPROCESS_EXIT_ATTACH_FAILED,
    SUBPROCESS_EXIT_TARGET_GONE,
};
#[cfg(feature = "native")]
use chronon::ProfilingMode;

use super::config::ensure_native_only_mode_valid;
use super::lifecycle::ensure_exception_detection_supported;
use super::session::{print_profiling_banner, run_profiling_session, ProfilingSession};
use super::startup;
use super::RunConfig;

/// A parent waiting on our piped stderr cannot drain it while we suspend that
/// same parent. Give Chronon a private, non-blocking pipe endpoint so changing
/// its flags does not also change the inherited endpoint in the parent.
#[cfg(target_os = "linux")]
fn prevent_parent_stderr_deadlock(pid: i32, config: &RunConfig) {
    if nix::unistd::getppid().as_raw() != pid
        || !(config.opts.capture.blocking || config.opts.capture.native_enabled())
    {
        return;
    }
    let _ = replace_with_nonblocking_pipe(libc::STDERR_FILENO);
}

#[cfg(target_os = "linux")]
fn replace_with_nonblocking_pipe(fd: std::os::fd::RawFd) -> nix::Result<bool> {
    use nix::fcntl::{fcntl, open, FcntlArg, OFlag};
    use nix::sys::stat::{fstat, Mode, SFlag};
    use nix::unistd::{close, dup2};

    let kind = SFlag::from_bits_truncate(fstat(fd)?.st_mode) & SFlag::S_IFMT;
    if kind != SFlag::S_IFIFO {
        return Ok(false);
    }
    let flags = OFlag::from_bits_truncate(fcntl(fd, FcntlArg::F_GETFL)?);
    if flags.contains(OFlag::O_NONBLOCK) {
        return Ok(true);
    }

    // dup/dup2 alone would still share the same open file description, and
    // therefore the same status flags, with the parent. Reopening the pipe via
    // procfs creates a distinct open file description for Chronon.
    let access_mode = flags & OFlag::O_ACCMODE;
    let private_fd = open(
        format!("/proc/self/fd/{fd}").as_str(),
        access_mode | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
        Mode::empty(),
    )?;
    let replaced = dup2(private_fd, fd);
    let _ = close(private_fd);
    replaced?;
    Ok(true)
}

fn extract_cpython_version(text: &str) -> Option<&str> {
    let start = text.find("CPython ")? + "CPython ".len();
    let remainder = &text[start..];
    let end = remainder
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(remainder.len());
    let version = remainder[..end].trim_end_matches('.');
    (!version.is_empty()).then_some(version)
}

fn short_subprocess_attach_reason(pid: i32, err: &chronon::Error) -> String {
    if let Some(message) = detected_unsupported_python_runtime(pid) {
        if let Some(version) = extract_cpython_version(&message.summary)
            .or_else(|| extract_cpython_version(&message.cause))
        {
            return format!("unsupported Python runtime (CPython {version})");
        }
        return message.summary;
    }

    if err.is_not_python() {
        return "not a Python process".to_string();
    }

    err.to_string()
}

fn short_subprocess_startup_reason(
    error: &startup::StartupError,
    startup_timeout: Duration,
) -> (i32, String) {
    match error {
        startup::StartupError::ProcessGone(_) => (
            SUBPROCESS_EXIT_TARGET_GONE,
            "exited before Chronon could attach".to_string(),
        ),
        startup::StartupError::TimedOut { .. } => (
            SUBPROCESS_EXIT_ATTACH_FAILED,
            format!("attach failed: startup timed out after {startup_timeout:?}"),
        ),
        startup::StartupError::Operation { step, detail } => (
            SUBPROCESS_EXIT_ATTACH_FAILED,
            format!("attach failed: {step} failed: {detail}"),
        ),
        startup::StartupError::Message(message) => (
            SUBPROCESS_EXIT_ATTACH_FAILED,
            format!("attach failed: {message}"),
        ),
        startup::StartupError::Direct { summary, .. } => {
            if let Some(version) = extract_cpython_version(summary) {
                return (
                    SUBPROCESS_EXIT_ATTACH_FAILED,
                    format!("attach failed: unsupported Python runtime (CPython {version})"),
                );
            }
            if summary.contains("not Python") {
                return (
                    SUBPROCESS_EXIT_ATTACH_FAILED,
                    "attach failed: not a Python process".to_string(),
                );
            }
            (
                SUBPROCESS_EXIT_ATTACH_FAILED,
                format!("attach failed: {summary}"),
            )
        }
        startup::StartupError::PermissionDenied { .. } => (
            SUBPROCESS_EXIT_ATTACH_FAILED,
            "attach failed: permission denied".to_string(),
        ),
        startup::StartupError::Cleanup { startup, .. } => {
            short_subprocess_startup_reason(startup, startup_timeout)
        }
    }
}

fn exit_internal_subprocess(
    pid: i32,
    capture: crate::cli::CaptureOptions,
    code: i32,
    message: impl fmt::Display,
) -> ! {
    let rendered = message.to_string();
    let mode = subprocess_mode_tag(capture);
    tracing::debug!(
        target: "chronon::subprocess::startup",
        child_pid = pid,
        exit_code = code,
        mode,
        message = %rendered,
        "internal subprocess attach failed"
    );
    log_subprocess_warning(pid, capture, &rendered);
    process::exit(code);
}

fn write_internal_subprocess_attached(pid: i32, capture: crate::cli::CaptureOptions) {
    let mode = subprocess_mode_tag(capture);
    tracing::debug!(
        target: "chronon::subprocess::startup",
        child_pid = pid,
        mode,
        "internal subprocess attach succeeded"
    );
    write_ui_line(
        UiEventKind::Info,
        format_args!(
            "{} Attached subprocess {} ({})",
            symbols::BULLET.green(),
            pid.to_string().yellow().bold(),
            mode
        ),
    );
}

#[cfg(feature = "native")]
fn internal_native_only_capture() -> crate::cli::CaptureOptions {
    crate::cli::CaptureOptions {
        native_only: true,
        ..crate::cli::CaptureOptions::default()
    }
}

/// Attach to a running process and profile it.
///
/// Probes the target until it becomes ready for the requested profiling mode,
/// then runs the profiling session until interrupted or the duration elapses.
pub(super) fn run_attach(pid: i32, target_rate: u64, running: Arc<AtomicBool>, config: &RunConfig) {
    #[cfg(target_os = "linux")]
    prevent_parent_stderr_deadlock(pid, config);

    let mode = config
        .opts
        .capture
        .profiling_mode_for_output(config.primary_format());
    let unwinder_config = config.opts.capture.to_unwinder_config(mode);
    let internal_subprocess = internal_subprocess_profiler_active();

    if internal_subprocess && !process_exists(pid) {
        exit_internal_subprocess(
            pid,
            config.opts.capture,
            SUBPROCESS_EXIT_TARGET_GONE,
            "exited before Chronon could attach",
        );
    }
    ensure_process_exists(pid);

    if config.opts.capture.native_only {
        ensure_native_only_mode_valid(&config.opts);

        #[cfg(feature = "native")]
        {
            let mut unwinder = attach_native_unwinder(
                pid,
                mode,
                unwinder_config.native,
                unwinder_config.collect_stats(),
                "native-only mode",
                "Successfully attached (native-only mode)!",
            );

            return run_attached_session(pid, target_rate, running, config, &mut unwinder);
        }

        #[cfg(not(feature = "native"))]
        fatal_with(native_feature_required_diagnostic());
    }

    if !internal_subprocess {
        write_status_line(format_args!(
            "{} Attaching to process {}...",
            symbols::BULLET.cyan(),
            pid.to_string().yellow().bold()
        ));
    }

    let executable = startup::attached_pid_executable(pid);
    let startup_context = startup::StartupProbeContext::new(
        &executable,
        ExecutableKind::Unknown,
        false,
        &config.opts,
        unwinder_config,
        config.startup_timeout,
        startup::ForkedChildPolicy::Ignore,
    );

    let unwinder = if internal_subprocess {
        match startup::run_attached_pid_startup_raw(pid, startup_context) {
            Ok(unwinder) => unwinder,
            Err(err) => {
                let (code, message) = short_subprocess_startup_reason(&err, config.startup_timeout);
                exit_internal_subprocess(pid, config.opts.capture, code, message);
            }
        }
    } else {
        match startup::run_attached_pid_startup(pid, startup_context) {
            Ok(unwinder) => unwinder,
            Err(err) => fatal_with(err),
        }
    };

    let mut unwinder = match unwinder.init(config.opts.capture.thread_selection()) {
        Ok(unwinder) => unwinder,
        Err(err) => {
            if internal_subprocess {
                exit_internal_subprocess(
                    pid,
                    config.opts.capture,
                    SUBPROCESS_EXIT_ATTACH_FAILED,
                    format!(
                        "attach failed: {}",
                        short_subprocess_attach_reason(pid, &err)
                    ),
                );
            }
            fatal_with(target_pid_diagnostic(
                format!(
                    "Chronon attached to process {pid}, but profiling could not be initialized."
                ),
                &err,
                pid,
            ));
        }
    };

    if let Err(err) = ensure_exception_detection_supported(&config.opts.capture.mode, &unwinder) {
        if internal_subprocess {
            exit_internal_subprocess(
                pid,
                config.opts.capture,
                SUBPROCESS_EXIT_ATTACH_FAILED,
                format!("attach failed: {}", err),
            );
        }
        fatal_with(err);
    }

    if internal_subprocess {
        write_internal_subprocess_attached(pid, config.opts.capture);
    } else {
        write_status_line(format_args!(
            "{} {}",
            symbols::BULLET.green(),
            "Successfully attached!".green().bold()
        ));
    }

    run_attached_session(pid, target_rate, running, config, &mut unwinder);
}

fn run_attached_session(
    pid: i32,
    target_rate: u64,
    running: Arc<AtomicBool>,
    config: &RunConfig,
    unwinder: &mut InitializedAnyUnwinder,
) {
    print_profiling_banner(config.duration, target_rate);
    let session = ProfilingSession::new(pid, target_rate, running, config);
    if let Err(err) = run_profiling_session(unwinder, &session) {
        fatal_with(err);
    }
}

#[cfg(feature = "native")]
fn attach_native_unwinder(
    pid: i32,
    mode: ProfilingMode,
    native_config: chronon::NativeUnwindConfig,
    collect_stats: bool,
    attach_mode: &str,
    success_message: &str,
) -> InitializedAnyUnwinder {
    let internal_subprocess = internal_subprocess_profiler_active();
    if !internal_subprocess {
        write_status_line(format_args!(
            "{} Attaching to process {} ({attach_mode})...",
            symbols::BULLET.cyan(),
            pid.to_string().yellow().bold()
        ));
    }

    let unwinder = match AnyUnwinder::create_native_only(pid, mode, native_config, collect_stats) {
        Ok(unwinder) => unwinder,
        Err(err) => {
            if internal_subprocess {
                exit_internal_subprocess(
                    pid,
                    internal_native_only_capture(),
                    SUBPROCESS_EXIT_ATTACH_FAILED,
                    format!("attach failed: {}", err),
                );
            }
            fatal_with(target_error_diagnostic(
                format!("Chronon couldn't attach to process {pid} for native profiling."),
                &err,
            ));
        }
    };

    let unwinder = match unwinder.init(ThreadSelection::AllThreads) {
        Ok(unwinder) => unwinder,
        Err(err) => {
            if internal_subprocess {
                exit_internal_subprocess(
                    pid,
                    internal_native_only_capture(),
                    SUBPROCESS_EXIT_ATTACH_FAILED,
                    format!(
                        "attach failed: {}",
                        short_subprocess_attach_reason(pid, &err)
                    ),
                );
            }
            fatal_with(target_error_diagnostic(
                format!(
                    "Chronon attached to process {pid}, but native profiling could not be initialized."
                ),
                &err,
            ));
        }
    };

    if internal_subprocess {
        write_internal_subprocess_attached(pid, internal_native_only_capture());
    } else {
        write_status_line(format_args!(
            "{} {}",
            symbols::BULLET.green(),
            success_message.green().bold()
        ));
    }

    unwinder
}
