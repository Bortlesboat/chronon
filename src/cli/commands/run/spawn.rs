//! Spawn-and-profile path for the `run` command.
//!
//! Handles `chronon run <command>`: spawns the target process (optionally with
//! ptrace tracing), waits for startup probing to complete, then enters the
//! profiling loop.

use std::process::{Child, Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use chronon::ThreadSelection;
use colored::Colorize;

#[cfg(not(feature = "native"))]
use crate::cli::output::native_feature_required_diagnostic;
use crate::cli::output::{fatal_with, symbols, target_error_diagnostic, CliDiagnostic};
use crate::cli::unwinder::{AnyUnwinder, InitializedAnyUnwinder, UninitUnwinder};

use super::config::{
    binary_has_python_marker, create_unwinder_config, get_profiling_mode, resolve_executable,
    should_use_traced_spawn_startup, validate_native_only_mode,
};
use super::lifecycle::{
    check_early_exit, ensure_exception_detection_supported, kill_child, start_subprocess_tracker,
};
use super::session::{run_profiling_loop, ProfilingSession};
use super::startup;
use super::RunConfig;

struct SpawnRequest {
    executable: String,
    args: Vec<String>,
    python_hint: bool,
    use_traced_startup: bool,
}

impl SpawnRequest {
    fn new(command: &[String], config: &RunConfig) -> Self {
        debug_assert!(
            !command.is_empty(),
            "SpawnRequest requires at least one command element"
        );
        let executable = command[0].clone();
        let args = command[1..].to_vec();
        let python_hint = if config.opts.capture.native_only {
            false
        } else {
            resolve_executable(&executable).is_some_and(|path| binary_has_python_marker(&path))
        };
        let use_traced_startup = should_use_traced_spawn_startup(&config.opts);

        Self {
            executable,
            args,
            python_hint,
            use_traced_startup,
        }
    }

    fn display_cmd(&self) -> String {
        if self.args.is_empty() {
            self.executable.clone()
        } else {
            format!("{} {}", self.executable, self.args.join(" "))
        }
    }
}

struct BootstrappedTarget {
    pid: i32,
    unwinder: InitializedAnyUnwinder,
    child: Child,
}

/// Spawn a command, bootstrap profiling through startup probing, and run
/// the profiling loop until the process exits or the user interrupts.
pub(super) fn run_spawn(
    command: &[String],
    target_rate: u64,
    running: Arc<AtomicBool>,
    config: &RunConfig,
) {
    if let Err(err) = validate_native_only_mode(&config.opts) {
        fatal_with(
            CliDiagnostic::error("`--native-only` cannot be combined with the requested profiling mode.")
                .cause(err)
                .fix("Use `--mode wall` or `--mode cpu` with `--native-only`, or point Chronon at a Python process."),
        );
    }

    let request = SpawnRequest::new(command, config);
    let mut target = bootstrap_spawn_target(&request, target_rate, config);

    println!(
        "{} {}",
        symbols::BULLET.green(),
        "Profiling (Ctrl-C to stop)...".green().bold()
    );

    let tracker_handle = if config.subprocesses {
        start_subprocess_tracker(target.pid, running.clone(), config)
    } else {
        None
    };
    let session = ProfilingSession::new(target.pid, target_rate, running, config);
    let result = run_profiling_loop(&mut target.unwinder, &session);

    drop(target.unwinder);
    kill_child(&mut target.child);
    drop(tracker_handle);

    if let Err(err) = result {
        fatal_with(
            CliDiagnostic::error("Profiling stopped before Chronon could finish cleanly.")
                .cause(err)
                .fix("Check the diagnostic above, then retry with a lower rate or a simpler output format if needed."),
        );
    }
}

fn bootstrap_spawn_target(
    request: &SpawnRequest,
    target_rate: u64,
    config: &RunConfig,
) -> BootstrappedTarget {
    tracing::debug!(
        executable = request.executable,
        args = ?request.args,
        target_rate,
        python_hint = request.python_hint,
        native = config.opts.capture.native,
        native_only = config.opts.capture.native_only,
        mode = config.opts.capture.mode.name(),
        "spawn profiling requested"
    );

    println!(
        "{} Running: {}",
        symbols::BULLET.cyan(),
        request.display_cmd().yellow().bold()
    );

    let mut cmd = Command::new(&request.executable);
    cmd.args(&request.args)
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if request.use_traced_startup {
        chronon_suspend::spawn_tracing::prepare_command_for_traced_startup(&mut cmd);
    }

    let mut child = cmd.spawn().unwrap_or_else(|err| {
        fatal_with(
            CliDiagnostic::error(format!("Chronon couldn't start `{}`.", request.executable))
                .cause(err.to_string())
                .fix(
                    "Check the command path, executable permissions, and any required environment.",
                ),
        )
    });
    let pid = child.id() as i32;
    tracing::debug!(
        pid,
        executable = request.executable,
        "spawned target process"
    );

    println!(
        "{} Attaching to process {}...",
        symbols::BULLET.cyan(),
        pid.to_string().yellow().bold()
    );

    let mode = get_profiling_mode(&config.format, &config.opts);
    let unwinder_config = create_unwinder_config(mode, &config.opts);
    tracing::debug!(pid, mode = ?mode, "spawn profiling mode resolved");

    let uninit_unwinder = if config.opts.capture.native_only {
        #[cfg(feature = "native")]
        {
            std::thread::sleep(Duration::from_millis(50));
            check_early_exit(&mut child, "immediately");
            tracing::debug!(pid, "creating native-only unwinder for spawned process");

            match AnyUnwinder::create_native_only(pid, mode) {
                Ok(unwinder) => unwinder,
                Err(err) => {
                    kill_child(&mut child);
                    fatal_with(
                        target_error_diagnostic(
                            format!(
                                "Chronon started process {pid}, but couldn't attach for native profiling."
                            ),
                            &err,
                        ),
                    );
                }
            }
        }

        #[cfg(not(feature = "native"))]
        {
            kill_child(&mut child);
            fatal_with(native_feature_required_diagnostic());
        }
    } else {
        let startup_timeout = Duration::from_millis(config.startup_timeout_ms);
        let startup_context = startup::StartupProbeContext::new(
            &request.executable,
            request.python_hint,
            mode,
            &config.opts,
            unwinder_config,
            startup_timeout,
        );
        if request.use_traced_startup {
            tracing::debug!(pid, "handoff to traced spawn startup sequence");
            startup::run_spawn_startup(&mut child, startup_context).unwrap_or_else(|err| {
                fatal_with(err.into_diagnostic(&request.display_cmd(), &request.executable))
            })
        } else {
            tracing::debug!(pid, "handoff to untraced spawn startup sequence");
            startup::run_untraced_spawn_startup(&mut child, startup_context).unwrap_or_else(|err| {
                fatal_with(err.into_diagnostic(&request.display_cmd(), &request.executable))
            })
        }
    };
    tracing::debug!(pid, "spawn startup returned an unwinder");

    let unwinder = match uninit_unwinder.init(ThreadSelection::AllThreads) {
        Ok(unwinder) => {
            tracing::debug!(pid, "spawn startup unwinder initialized for all threads");
            unwinder
        }
        Err(err) => match child.try_wait() {
            Ok(Some(status)) => {
                kill_child(&mut child);
                fatal_with(
                    CliDiagnostic::error("The spawned process exited before profiling could start.")
                        .cause(format!("The process exited with status {status}."))
                        .fix("Run a longer-lived command, or attach to an already-running process with `--pid`."),
                );
            }
            _ => {
                kill_child(&mut child);
                fatal_with(
                    target_error_diagnostic(
                        format!(
                            "Chronon attached to process {pid}, but profiling could not be initialized."
                        ),
                        &err,
                    ),
                );
            }
        },
    };

    if let Err(err) = ensure_exception_detection_supported(&config.opts.capture.mode, &unwinder) {
        tracing::debug!(
            pid,
            "spawn startup unwinder does not support requested exception mode"
        );
        kill_child(&mut child);
        fatal_with(err);
    }
    tracing::debug!(pid, "spawn startup complete; entering profiling loop");

    BootstrappedTarget {
        pid,
        unwinder,
        child,
    }
}
