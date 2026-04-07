//! Spawn-and-profile path for the `run` command.
//!
//! Handles `chronon run <command>`: spawns the target process (optionally with
//! ptrace tracing), waits for startup probing to complete, then enters the
//! profiling loop.

use std::process::{Child, Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use chronon_process::startup::ExecutableKind;
use colored::Colorize;

#[cfg(not(feature = "native"))]
use crate::cli::output::native_feature_required_diagnostic;
use crate::cli::output::{fatal_with, symbols, target_error_diagnostic, CliDiagnostic};
#[cfg(feature = "native")]
use crate::cli::unwinder::AnyUnwinder;
use crate::cli::unwinder::{InitializedAnyUnwinder, UninitUnwinder};

use super::config::{
    classify_executable, create_unwinder_config, ensure_native_only_mode_valid, get_profiling_mode,
    resolve_executable, should_use_traced_spawn_startup,
};
#[cfg(feature = "native")]
use super::lifecycle::check_early_exit;
use super::lifecycle::{
    ensure_exception_detection_supported, kill_child, shutdown_profiled_child,
    start_subprocess_tracker,
};
use super::session::{run_profiling_loop, ProfilingSession};
use super::startup;
use super::RunConfig;

struct SpawnRequest {
    executable: String,
    args: Vec<String>,
    launch_kind: ExecutableKind,
    direct_binary_launch: bool,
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
        let launch_kind = if config.opts.capture.native_only {
            ExecutableKind::Unknown
        } else {
            resolve_executable(&executable)
                .map_or(ExecutableKind::Unknown, |path| classify_executable(&path))
        };
        let direct_binary_launch = args.is_empty();
        let use_traced_startup = should_use_traced_spawn_startup(&config.opts);

        Self {
            executable,
            args,
            launch_kind,
            direct_binary_launch,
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
    ensure_native_only_mode_valid(&config.opts);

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
    shutdown_profiled_child(&mut target.child);
    drop(tracker_handle);

    if let Err(err) = result {
        fatal_with(err);
    }
}

fn bootstrap_spawn_target(
    request: &SpawnRequest,
    target_rate: u64,
    config: &RunConfig,
) -> BootstrappedTarget {
    tracing::debug!(
        target: "chronon::startup::spawn",
        executable = request.executable,
        args = ?request.args,
        target_rate,
        launch_kind = ?request.launch_kind,
        direct_binary_launch = request.direct_binary_launch,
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
        target: "chronon::startup::spawn",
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
    tracing::debug!(
        target: "chronon::startup::spawn",
        pid,
        mode = ?mode,
        "spawn profiling mode resolved"
    );

    let uninit_unwinder = if config.opts.capture.native_only {
        #[cfg(feature = "native")]
        {
            std::thread::sleep(Duration::from_millis(50));
            check_early_exit(&mut child, "immediately");
            tracing::debug!(
                target: "chronon::startup::spawn",
                pid,
                "creating native-only unwinder for spawned process"
            );

            match AnyUnwinder::create_native_only(
                pid,
                mode,
                unwinder_config.native,
                unwinder_config.collect_stats(),
            ) {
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
            request.launch_kind,
            request.direct_binary_launch,
            &config.opts,
            unwinder_config,
            startup_timeout,
        );
        if request.use_traced_startup {
            tracing::debug!(
                target: "chronon::startup::spawn",
                pid,
                "handoff to traced spawn startup sequence"
            );
            startup::run_spawn_startup(&mut child, startup_context).unwrap_or_else(|err| {
                fatal_with(err.into_diagnostic(&request.display_cmd(), &request.executable))
            })
        } else {
            tracing::debug!(
                target: "chronon::startup::spawn",
                pid,
                "handoff to untraced spawn startup sequence"
            );
            startup::run_untraced_spawn_startup(&mut child, startup_context).unwrap_or_else(|err| {
                fatal_with(err.into_diagnostic(&request.display_cmd(), &request.executable))
            })
        }
    };
    tracing::debug!(
        target: "chronon::startup::spawn",
        pid,
        "spawn startup returned an unwinder"
    );
    let thread_selection = config.opts.capture.thread_selection();
    let unwinder = match uninit_unwinder.init(thread_selection) {
        Ok(unwinder) => {
            tracing::debug!(
                target: "chronon::startup::spawn",
                pid,
                ?thread_selection,
                "spawn startup unwinder initialized"
            );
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
            target: "chronon::startup::spawn",
            pid,
            "spawn startup unwinder does not support requested exception mode"
        );
        kill_child(&mut child);
        fatal_with(err);
    }
    tracing::debug!(
        target: "chronon::startup::spawn",
        pid,
        "spawn startup complete; entering profiling loop"
    );
    BootstrappedTarget {
        pid,
        unwinder,
        child,
    }
}
