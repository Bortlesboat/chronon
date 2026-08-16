//! Spawn-and-profile path for the `run` command.
//!
//! Handles `chronon run <command>`: spawns the target process (optionally with
//! ptrace tracing), waits for startup probing to complete, then enters the
//! profiling loop.

use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use chronon_suspend::ProcessExit;
use colored::Colorize;

use crate::cli::output::{
    emit_diagnostic, fatal_with, symbols, target_error_diagnostic, write_status_line, CliDiagnostic,
};
use crate::cli::unwinder::write_native_initialization_status;

use super::config::{ensure_native_only_mode_valid, spawn_startup};
use super::lifecycle::{
    early_child_exit_failure, exception_detection_unsupported_diagnostic, BootstrapFailure,
};
use super::session::{run_profiling_session, ProfilingSession};
use super::startup::{self, ForkedChildPolicy};
use super::RunConfig;
use crate::profiler::run::spawn::{
    bootstrap_spawn_target, SpawnBootstrapError, SpawnBootstrapEvent, SpawnRequest,
};

pub(super) fn validate_spawn_command(command: &[String]) -> Result<(), CliDiagnostic> {
    let (program, _) = command.split_first().ok_or_else(|| {
        command_start_diagnostic(
            "",
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing command"),
        )
    })?;
    chronon_process::command::preflight_command(program)
        .map_err(|err| command_start_diagnostic(program, err))
}

fn command_start_diagnostic(program: &str, cause: impl ToString) -> CliDiagnostic {
    CliDiagnostic::error(format!("Chronon couldn't start `{program}`."))
        .cause(cause.to_string())
        .fix("Check the command path, executable permissions, and any required environment.")
}

fn display_spawn_request(request: &SpawnRequest) -> String {
    super::format_command_parts(request.executable(), request.args())
}

/// Spawn a command, bootstrap profiling through startup probing, and run
/// the profiling loop until the process exits or the user interrupts.
pub(super) fn run_spawn(
    command: &[String],
    running: Arc<AtomicBool>,
    config: &RunConfig,
) -> ExitCode {
    ensure_native_only_mode_valid(&config.opts);

    let request = SpawnRequest::new(command, spawn_startup(config));
    tracing::debug!(
        target: "chronon::startup::spawn",
        executable = request.executable(),
        args = ?request.args(),
        target_rate = %config.rate,
        launch_kind = ?request.launch_kind(),
        native = config.opts.capture.native(),
        native_only = config.opts.capture.native_only(),
        mode = config.opts.capture.mode().name(),
        "spawn profiling requested"
    );
    write_status_line(format_args!(
        "{} Running: {}",
        symbols::BULLET.cyan(),
        display_spawn_request(&request).yellow().bold()
    ));

    let mut target = match bootstrap_spawn_target(
        &request,
        || {
            let mode = config
                .opts
                .capture
                .profiling_mode_for_output(config.primary_format());
            let unwinder_config = config.unwinder_config(mode);
            let startup_context = startup::context_from_capture(
                request.executable(),
                request.launch_kind(),
                config.opts.capture,
                unwinder_config,
                config.startup_timeout,
                ForkedChildPolicy::for_launch_kind(request.launch_kind()),
            );
            (
                unwinder_config,
                startup_context,
                config.opts.capture.mode().to_profiling_mode(),
                config.opts.capture.thread_selection(),
            )
        },
        render_bootstrap_event,
    ) {
        Ok(target) => target,
        Err(error) => {
            return exit_code_from_bootstrap_failure(bootstrap_failure(&request, error));
        }
    };

    write_status_line(format_args!(
        "{} {}",
        symbols::BULLET.green(),
        "Profiling (Ctrl-C to stop)...".green().bold()
    ));

    let session = ProfilingSession::new(target.pid(), running, config);
    let result = run_profiling_session(target.unwinder_mut(), &session);

    let exit_status = target.finish_and_reap_child().unwrap_or_else(|error| {
        fatal_with(
            CliDiagnostic::error("Chronon couldn't detach from the profiled process.")
                .cause(error.to_string())
                .fix("Check whether the target exited during cleanup."),
        )
    });

    if let Err(err) = result {
        fatal_with(err);
    }

    exit_status
        .and_then(exit_code_from_process_exit)
        .unwrap_or(ExitCode::SUCCESS)
}

fn exit_code_from_bootstrap_failure(failure: BootstrapFailure) -> ExitCode {
    emit_diagnostic(&failure.diagnostic);
    match failure.exit {
        Some(ProcessExit::Exited(0)) | None => ExitCode::FAILURE,
        Some(exit) => exit_code_from_process_exit(exit).unwrap_or(ExitCode::FAILURE),
    }
}

fn exit_code_from_process_exit(exit: ProcessExit) -> Option<ExitCode> {
    let code = match exit {
        ProcessExit::Exited(code) => code,
        ProcessExit::Signaled(signal) => 128 + signal,
        ProcessExit::Disappeared => return None,
    };
    Some(ExitCode::from(code as u8))
}

fn render_bootstrap_event(event: SpawnBootstrapEvent) {
    match event {
        SpawnBootstrapEvent::Attaching { pid } => write_status_line(format_args!(
            "{} Attaching to process {}...",
            symbols::BULLET.cyan(),
            pid.to_string().yellow().bold()
        )),
        SpawnBootstrapEvent::Following {
            target_pid,
            root_pid,
        } => write_status_line(format_args!(
            "{} Following Python child {} from wrapper {}...",
            symbols::BULLET.cyan(),
            target_pid.to_string().yellow().bold(),
            root_pid.to_string().yellow().bold()
        )),
        SpawnBootstrapEvent::InitializingNative => write_native_initialization_status(),
    }
}

fn bootstrap_failure(request: &SpawnRequest, error: SpawnBootstrapError) -> BootstrapFailure {
    let exit = error.process_exit();
    match error {
        SpawnBootstrapError::Spawn(error) => BootstrapFailure::new(
            CliDiagnostic::error(format!(
                "Chronon couldn't start `{}`.",
                request.executable()
            ))
            .cause(error.to_string())
            .fix("Check the command path, executable permissions, and any required environment."),
        ),
        SpawnBootstrapError::ProcessId(error) => BootstrapFailure::new(
            CliDiagnostic::error("Chronon couldn't represent the spawned process ID.")
                .cause(error.to_string()),
        ),
        SpawnBootstrapError::EarlyExit(error) => {
            early_child_exit_failure(error, "immediately")
        }
        SpawnBootstrapError::NativeAttach { pid, source } => BootstrapFailure::new(
            target_error_diagnostic(
                format!(
                    "Chronon started process {pid}, but couldn't attach for native profiling."
                ),
                &source,
            ),
        ),
        SpawnBootstrapError::Startup { source, .. } => BootstrapFailure::with_exit(
            source.into_diagnostic(
                &display_spawn_request(request),
                request.executable(),
            ),
            exit,
        ),
        SpawnBootstrapError::InitializeAfterExit { status, .. } => {
            BootstrapFailure::with_exit(
                CliDiagnostic::error("The spawned process exited before profiling could start.")
                    .cause(format!("The process exited with status {status}."))
                    .fix("Run a longer-lived command, or attach to an already-running process with `--pid`."),
                exit,
            )
        }
        SpawnBootstrapError::Initialize { pid, source, .. } => BootstrapFailure::with_exit(
            target_error_diagnostic(
                format!(
                    "Chronon attached to process {pid}, but profiling could not be initialized."
                ),
                &source,
            ),
            exit,
        ),
        SpawnBootstrapError::InitializeWait {
            source,
            initialize,
            ..
        } => BootstrapFailure::with_exit(
            CliDiagnostic::error(
                "Chronon couldn't determine whether the spawned process was still running.",
            )
            .cause(source.to_string())
            .detail(format!("Profiling initialization also failed: {initialize}"))
            .fix("Check the child-process permissions and retry."),
            exit,
        ),
        SpawnBootstrapError::ExceptionDetectionUnsupported(_) => {
            BootstrapFailure::new(exception_detection_unsupported_diagnostic())
        }
    }
}

#[cfg(test)]
mod tests {
    use chronon_suspend::ProcessExit;

    use crate::cli::commands::run::lifecycle::BootstrapFailure;
    use crate::cli::output::CliDiagnostic;

    use super::{
        exit_code_from_bootstrap_failure, exit_code_from_process_exit, validate_spawn_command,
    };

    fn failure(exit: ProcessExit) -> BootstrapFailure {
        BootstrapFailure {
            diagnostic: CliDiagnostic::error("startup failed"),
            exit: Some(exit),
        }
    }

    #[test]
    fn bootstrap_failure_successful_early_exit_returns_failure() {
        assert_eq!(
            exit_code_from_bootstrap_failure(failure(ProcessExit::Exited(0))),
            std::process::ExitCode::FAILURE
        );
    }

    #[test]
    fn bootstrap_failure_preserves_nonzero_target_exit() {
        assert_eq!(
            exit_code_from_bootstrap_failure(failure(ProcessExit::Exited(42))),
            std::process::ExitCode::from(42)
        );
    }

    #[test]
    fn bootstrap_failure_preserves_signal_exit_code() {
        assert_eq!(
            exit_code_from_bootstrap_failure(failure(ProcessExit::Signaled(9))),
            std::process::ExitCode::from(137)
        );
    }

    #[test]
    fn profiled_spawn_exit_preserves_success_code() {
        assert_eq!(
            exit_code_from_process_exit(ProcessExit::Exited(0)),
            Some(std::process::ExitCode::SUCCESS)
        );
    }

    #[test]
    fn profiled_spawn_exit_preserves_nonzero_code() {
        assert_eq!(
            exit_code_from_process_exit(ProcessExit::Exited(42)),
            Some(std::process::ExitCode::from(42))
        );
    }

    #[test]
    fn profiled_spawn_exit_preserves_signal_code() {
        assert_eq!(
            exit_code_from_process_exit(ProcessExit::Signaled(15)),
            Some(std::process::ExitCode::from(143))
        );
    }

    #[test]
    fn spawn_preflight_reports_missing_target_as_command_error() {
        let command = vec!["/definitely/not/a/chronon-target".to_string()];
        let rendered = validate_spawn_command(&command).unwrap_err().render();

        assert!(rendered.contains("Chronon couldn't start `/definitely/not/a/chronon-target`."));
        assert!(rendered.contains("command path"));
    }

    #[cfg(unix)]
    #[test]
    fn spawn_preflight_reports_non_executable_target_as_command_error() {
        use std::os::unix::fs::PermissionsExt;

        let path = std::env::temp_dir().join(format!(
            "chronon-run-non-executable-command-{}",
            std::process::id()
        ));
        std::fs::write(&path, b"#!/bin/sh\nexit 0\n").unwrap();
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_mode(0o644);
        std::fs::set_permissions(&path, permissions).unwrap();

        let command = vec![path.to_string_lossy().into_owned()];
        let rendered = validate_spawn_command(&command).unwrap_err().render();
        let _ = std::fs::remove_file(&path);

        assert!(rendered.contains("Chronon couldn't start"));
        assert!(rendered.contains("permission denied"));
    }
}
