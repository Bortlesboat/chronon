//! Spawn-and-profile path for the `run` command.
//!
//! Handles `chronon run <command>`: spawns the target process (optionally with
//! ptrace tracing), waits for startup probing to complete, then enters the
//! profiling loop.

use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use chronon_process::startup::{classify_executable_path, resolve_executable, ExecutableKind};
use chronon_suspend::ProcessExit;
use colored::Colorize;

use crate::cli::output::{
    emit_diagnostic, fatal_with, symbols, target_error_diagnostic, write_status_line, CliDiagnostic,
};
use crate::cli::unwinder::AnyUnwinder;
use crate::cli::unwinder::InitializedAnyUnwinder;

use super::config::{ensure_native_only_mode_valid, SpawnStartup};
use super::lifecycle::{check_early_exit, child_pid};
use super::lifecycle::{
    ensure_exception_detection_supported, kill_child, shutdown_profiled_child,
    shutdown_profiled_child_with_reaped_root_exit, BootstrapFailure,
};
use super::session::{run_profiling_session, ProfilingSession};
use super::startup::{self, ForkedChildPolicy, StartupTarget};
use super::RunConfig;

struct SpawnRequest {
    executable: String,
    args: Vec<String>,
    launch_kind: ExecutableKind,
    startup: SpawnStartup,
}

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

impl SpawnRequest {
    fn new(command: &[String], config: &RunConfig) -> Self {
        debug_assert!(
            !command.is_empty(),
            "SpawnRequest requires at least one command element"
        );
        let executable = command[0].clone();
        let args = command[1..].to_vec();
        let startup = SpawnStartup::from_config(config);
        let launch_kind = if matches!(startup, SpawnStartup::Direct) {
            ExecutableKind::Unknown
        } else {
            match resolve_executable(&executable) {
                // Static executable classification is only a startup hint.
                // Scripts and console entry points are valid OS executables,
                // even though they are not ELF or Mach-O files themselves.
                Some(path) => classify_executable_path(&path).unwrap_or(ExecutableKind::Unknown),
                None => ExecutableKind::Unknown,
            }
        };

        Self {
            executable,
            args,
            launch_kind,
            startup,
        }
    }

    fn display_cmd(&self) -> String {
        super::format_command_parts(&self.executable, &self.args)
    }
}

struct BootstrappedTarget {
    pid: i32,
    unwinder: InitializedAnyUnwinder,
    child: Child,
}

impl BootstrappedTarget {
    fn finish_and_reap_child(mut self) -> chronon::Result<Option<ProcessExit>> {
        let detach_result = self.unwinder.detach_and_take_root_process_exit();
        drop(self.unwinder);
        match detach_result {
            Ok(reaped_root_exit) => Ok(shutdown_profiled_child_with_reaped_root_exit(
                &mut self.child,
                self.pid,
                reaped_root_exit,
            )),
            Err(error) => {
                shutdown_profiled_child_with_reaped_root_exit(&mut self.child, self.pid, None);
                Err(error)
            }
        }
    }
}

/// Spawn a command, bootstrap profiling through startup probing, and run
/// the profiling loop until the process exits or the user interrupts.
pub(super) fn run_spawn(
    command: &[String],
    running: Arc<AtomicBool>,
    config: &RunConfig,
) -> ExitCode {
    ensure_native_only_mode_valid(&config.opts);

    let request = SpawnRequest::new(command, config);
    let mut target = match bootstrap_spawn_target(&request, config) {
        Ok(target) => target,
        Err(failure) => return exit_code_from_bootstrap_failure(failure),
    };

    write_status_line(format_args!(
        "{} {}",
        symbols::BULLET.green(),
        "Profiling (Ctrl-C to stop)...".green().bold()
    ));

    let session = ProfilingSession::new(target.pid, running, config);
    let result = run_profiling_session(&mut target.unwinder, &session);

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

fn bootstrap_spawn_target(
    request: &SpawnRequest,
    config: &RunConfig,
) -> Result<BootstrappedTarget, BootstrapFailure> {
    tracing::debug!(
        target: "chronon::startup::spawn",
        executable = request.executable,
        args = ?request.args,
        target_rate = %config.rate,
        launch_kind = ?request.launch_kind,
        native = config.opts.capture.native(),
        native_only = config.opts.capture.native_only(),
        mode = config.opts.capture.mode().name(),
        "spawn profiling requested"
    );

    write_status_line(format_args!(
        "{} Running: {}",
        symbols::BULLET.cyan(),
        request.display_cmd().yellow().bold()
    ));

    let mut cmd = Command::new(&request.executable);
    cmd.args(&request.args)
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());

    let use_traced_startup = matches!(request.startup, SpawnStartup::TraceExec);

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if use_traced_startup {
        chronon_suspend::spawn_tracing::prepare_command_for_traced_startup(&mut cmd);
    }

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            return Err(BootstrapFailure::new(
                CliDiagnostic::error(format!("Chronon couldn't start `{}`.", request.executable))
                    .cause(err.to_string())
                    .fix(
                        "Check the command path, executable permissions, and any required environment.",
                    ),
            ));
        }
    };
    let pid = child_pid(&child).map_err(|error| {
        kill_child(&mut child);
        BootstrapFailure::new(
            CliDiagnostic::error("Chronon couldn't represent the spawned process ID.")
                .cause(error.to_string()),
        )
    })?;
    tracing::debug!(
        target: "chronon::startup::spawn",
        pid,
        executable = request.executable,
        "spawned target process"
    );

    write_status_line(format_args!(
        "{} Attaching to process {}...",
        symbols::BULLET.cyan(),
        pid.to_string().yellow().bold()
    ));

    let mode = config
        .opts
        .capture
        .profiling_mode_for_output(config.primary_format());
    let unwinder_config = config.unwinder_config(mode);
    tracing::debug!(
        target: "chronon::startup::spawn",
        pid,
        mode = ?mode,
        "spawn profiling mode resolved"
    );

    let startup_target = if matches!(request.startup, SpawnStartup::Direct) {
        std::thread::sleep(Duration::from_millis(50));
        check_early_exit(&mut child, "immediately")?;
        tracing::debug!(
            target: "chronon::startup::spawn",
            pid,
            "creating native-only unwinder for spawned process"
        );

        let unwinder = match AnyUnwinder::create_native_only(pid, unwinder_config) {
            Ok(unwinder) => unwinder,
            Err(err) => {
                kill_child(&mut child);
                return Err(BootstrapFailure::new(target_error_diagnostic(
                    format!(
                        "Chronon started process {pid}, but couldn't attach for native profiling."
                    ),
                    &err,
                )));
            }
        };
        StartupTarget::new(pid, unwinder)
    } else {
        let forked_child_policy = ForkedChildPolicy::for_launch_kind(request.launch_kind);
        let startup_context = startup::StartupProbeContext::new(
            &request.executable,
            request.launch_kind,
            config.opts.capture,
            unwinder_config,
            config.startup_timeout,
            forked_child_policy,
        );
        let startup_result = if use_traced_startup {
            tracing::debug!(
                target: "chronon::startup::spawn",
                pid,
                "handoff to traced spawn startup sequence"
            );
            startup::run_spawn_startup(&mut child, startup_context)
        } else {
            tracing::debug!(
                target: "chronon::startup::spawn",
                pid,
                "handoff to untraced spawn startup sequence"
            );
            startup::run_untraced_spawn_startup(&mut child, startup_context)
        };
        match startup_result {
            Ok(target) => target,
            Err(err) => {
                let exit = err.process_exit();
                let diagnostic = err.into_diagnostic(&request.display_cmd(), &request.executable);
                return Err(BootstrapFailure::with_exit(diagnostic, exit));
            }
        }
    };
    let StartupTarget {
        pid: target_pid,
        unwinder: uninit_unwinder,
        recorded_startup_exit,
    } = startup_target;
    if target_pid != pid {
        write_status_line(format_args!(
            "{} Following Python child {} from wrapper {}...",
            symbols::BULLET.cyan(),
            target_pid.to_string().yellow().bold(),
            pid.to_string().yellow().bold()
        ));
    }
    tracing::debug!(
        target: "chronon::startup::spawn",
        pid = target_pid,
        root_pid = pid,
        "spawn startup returned an unwinder"
    );
    let thread_selection = config.opts.capture.thread_selection();
    let unwinder = match uninit_unwinder.init(thread_selection) {
        Ok(unwinder) => {
            tracing::debug!(
                target: "chronon::startup::spawn",
                pid = target_pid,
                ?thread_selection,
                "spawn startup unwinder initialized"
            );
            unwinder
        }
        Err(err) => {
            let (early_status, diagnostic) = match child.try_wait() {
                Ok(Some(status)) => {
                    let diagnostic = CliDiagnostic::error(
                        "The spawned process exited before profiling could start.",
                    )
                    .cause(format!("The process exited with status {status}."))
                    .fix("Run a longer-lived command, or attach to an already-running process with `--pid`.");
                    (Some(status), diagnostic)
                }
                Ok(None) => (
                    None,
                    target_error_diagnostic(
                        format!(
                            "Chronon attached to process {target_pid}, but profiling could not be initialized."
                        ),
                        &err,
                    ),
                ),
                Err(wait_error) => (
                    None,
                    CliDiagnostic::error(
                        "Chronon couldn't determine whether the spawned process was still running.",
                    )
                    .cause(wait_error.to_string())
                    .detail(format!("Profiling initialization also failed: {err}"))
                    .fix("Check the child-process permissions and retry."),
                ),
            };
            let shutdown_exit = shutdown_profiled_child(&mut child, target_pid);
            let exit = early_status
                .map(ProcessExit::from_exit_status)
                .or(shutdown_exit)
                .or(recorded_startup_exit);
            return Err(BootstrapFailure::with_exit(diagnostic, exit));
        }
    };

    if let Err(err) = ensure_exception_detection_supported(&config.opts.capture.mode(), &unwinder) {
        tracing::debug!(
            target: "chronon::startup::spawn",
            pid = target_pid,
            "spawn startup unwinder does not support requested exception mode"
        );
        shutdown_profiled_child(&mut child, target_pid);
        return Err(BootstrapFailure::new(err));
    }
    tracing::debug!(
        target: "chronon::startup::spawn",
        pid = target_pid,
        "spawn startup complete; entering profiling loop"
    );
    Ok(BootstrappedTarget {
        pid: target_pid,
        unwinder,
        child,
    })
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
