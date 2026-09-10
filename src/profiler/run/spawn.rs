//! Command resolution, spawning, and startup bootstrapping for profiling targets.

use std::process::{Child, Command, Stdio};
use std::time::Duration;

use chronon_python_engine::startup::{
    classify_executable_path, resolve_executable, ExecutableKind,
};
use chronon_suspend::ProcessExit;

use crate::profiler::unwinder::{AnyUnwinder, InitializedAnyUnwinder};
use crate::profiler::StackMode;

use super::attach::{ensure_exception_detection_supported, ExceptionDetectionUnsupported};
use super::lifecycle::{
    check_early_child_exit, child_pid, kill_child, shutdown_profiled_child,
    shutdown_profiled_child_with_reaped_root_exit, EarlyChildExitError,
};
use super::startup::{run_spawn_startup, StartupError, StartupProbeContext, StartupTarget};

/// Resolved command parts and startup mode for a spawned target.
pub(crate) struct SpawnRequest<'a> {
    executable: &'a str,
    args: &'a [String],
    launch_kind: ExecutableKind,
    stack_mode: StackMode,
}

impl<'a> SpawnRequest<'a> {
    pub(crate) fn new(command: &'a [String], stack_mode: StackMode) -> Self {
        debug_assert!(
            !command.is_empty(),
            "SpawnRequest requires at least one command element"
        );
        let executable = command[0].as_str();
        let args = &command[1..];
        let launch_kind = if stack_mode == StackMode::NativeOnly {
            ExecutableKind::Unknown
        } else {
            match resolve_executable(executable) {
                Some(path) => classify_executable_path(&path).unwrap_or(ExecutableKind::Unknown),
                None => ExecutableKind::Unknown,
            }
        };
        Self {
            executable,
            args,
            launch_kind,
            stack_mode,
        }
    }

    pub(crate) fn executable(&self) -> &str {
        self.executable
    }

    pub(crate) fn args(&self) -> &[String] {
        self.args
    }

    pub(crate) fn launch_kind(&self) -> ExecutableKind {
        self.launch_kind
    }

    pub(crate) fn spawn(&self) -> std::io::Result<Child> {
        let mut command = Command::new(self.executable);
        command
            .args(self.args)
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());

        command.spawn()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
/// User-visible milestones during spawned-target bootstrap.
pub(crate) enum SpawnBootstrapEvent {
    Attaching { pid: i32 },
    Following { target_pid: i32, root_pid: i32 },
}

#[derive(Debug, thiserror::Error)]
/// Failure to spawn, discover, attach, or initialize a target.
pub(crate) enum SpawnBootstrapError {
    #[error("could not start the spawned target")]
    Spawn(#[source] std::io::Error),
    #[error("could not represent the spawned process ID")]
    ProcessId(#[source] chronon::Error),
    #[error(transparent)]
    EarlyExit(#[from] EarlyChildExitError),
    #[error("could not attach to spawned process {pid} for native profiling")]
    NativeAttach {
        pid: i32,
        #[source]
        source: chronon::Error,
    },
    #[error("spawn startup probing failed")]
    Startup {
        #[source]
        source: StartupError,
    },
    #[error("the spawned process exited before profiling initialization completed")]
    InitializeAfterExit {
        #[source]
        source: chronon::Error,
        status: std::process::ExitStatus,
    },
    #[error("could not initialize profiling for process {pid}")]
    Initialize {
        pid: i32,
        #[source]
        source: chronon::Error,
        exit: Option<ProcessExit>,
    },
    #[error("could not determine whether the spawned process was still running")]
    InitializeWait {
        #[source]
        source: std::io::Error,
        initialize: chronon::Error,
        exit: Option<ProcessExit>,
    },
    #[error(transparent)]
    ExceptionDetectionUnsupported(#[from] ExceptionDetectionUnsupported),
}

impl SpawnBootstrapError {
    pub(crate) fn process_exit(&self) -> Option<ProcessExit> {
        match self {
            Self::Startup { source } => source.process_exit(),
            Self::InitializeAfterExit { status, .. } => {
                Some(ProcessExit::from_exit_status(*status))
            }
            Self::Initialize { exit, .. } | Self::InitializeWait { exit, .. } => *exit,
            Self::EarlyExit(EarlyChildExitError::Exited { exit, .. }) => *exit,
            Self::Spawn(_)
            | Self::ProcessId(_)
            | Self::EarlyExit(_)
            | Self::NativeAttach { .. }
            | Self::ExceptionDetectionUnsupported(_) => None,
        }
    }
}

/// Initialized target plus the root child that must be reaped at shutdown.
pub(crate) struct BootstrappedTarget {
    pid: i32,
    unwinder: InitializedAnyUnwinder,
    child: Child,
}

impl BootstrappedTarget {
    pub(crate) fn pid(&self) -> i32 {
        self.pid
    }

    pub(crate) fn unwinder_mut(&mut self) -> &mut InitializedAnyUnwinder {
        &mut self.unwinder
    }

    /// Detach the unwinder, then stop and reap the root spawn process.
    pub(crate) fn finish_and_reap_child(mut self) -> chronon::Result<Option<ProcessExit>> {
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

/// Spawn a command and return the initialized process selected for profiling.
///
/// Python startup may follow a child created by a wrapper, so the returned PID
/// can differ from the root child retained for cleanup.
pub(crate) fn bootstrap_spawn_target(
    request: &SpawnRequest<'_>,
    unwinder_config: chronon::UnwinderConfig,
    startup_context: StartupProbeContext<'_>,
    requested_mode: chronon::ProfilingMode,
    thread_selection: chronon::ThreadSelection,
    mut on_event: impl FnMut(SpawnBootstrapEvent),
) -> Result<BootstrappedTarget, SpawnBootstrapError> {
    let mut child = request.spawn().map_err(SpawnBootstrapError::Spawn)?;
    let pid = child_pid(&child).map_err(|error| {
        kill_child(&mut child);
        SpawnBootstrapError::ProcessId(error)
    })?;
    tracing::debug!(
        target: "chronon::startup::spawn",
        pid,
        executable = request.executable(),
        "spawned target process"
    );

    on_event(SpawnBootstrapEvent::Attaching { pid });
    tracing::debug!(
        target: "chronon::startup::spawn",
        pid,
        mode = ?unwinder_config.profiling.mode,
        "spawn profiling mode resolved"
    );

    let startup_target = if request.stack_mode == StackMode::NativeOnly {
        std::thread::sleep(Duration::from_millis(50));
        check_early_child_exit(&mut child)?;
        tracing::debug!(
            target: "chronon::startup::spawn",
            pid,
            "creating native-only unwinder for spawned process"
        );
        let unwinder =
            AnyUnwinder::create_native_only_deferred(pid, unwinder_config).map_err(|source| {
                kill_child(&mut child);
                SpawnBootstrapError::NativeAttach { pid, source }
            })?;
        StartupTarget::new(pid, unwinder)
    } else {
        run_spawn_startup(&mut child, startup_context)
            .map_err(|source| SpawnBootstrapError::Startup { source })?
    };

    let StartupTarget {
        pid: target_pid,
        unwinder: uninit_unwinder,
    } = startup_target;
    if target_pid != pid {
        on_event(SpawnBootstrapEvent::Following {
            target_pid,
            root_pid: pid,
        });
    }
    tracing::debug!(
        target: "chronon::startup::spawn",
        pid = target_pid,
        root_pid = pid,
        "spawn startup returned an unwinder"
    );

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
        Err(source) => {
            // Preserve an exit observed by try_wait. If the child is still
            // running, cleanup supplies the best available exit information.
            let wait_result = child.try_wait();
            let shutdown_exit = shutdown_profiled_child(&mut child, target_pid);
            return Err(match wait_result {
                Ok(Some(status)) => SpawnBootstrapError::InitializeAfterExit { source, status },
                Ok(None) => SpawnBootstrapError::Initialize {
                    pid: target_pid,
                    source,
                    exit: shutdown_exit,
                },
                Err(wait_error) => SpawnBootstrapError::InitializeWait {
                    source: wait_error,
                    initialize: source,
                    exit: shutdown_exit,
                },
            });
        }
    };

    if let Err(error) = ensure_exception_detection_supported(requested_mode, &unwinder) {
        tracing::debug!(
            target: "chronon::startup::spawn",
            pid = target_pid,
            "spawn startup unwinder does not support requested exception mode"
        );
        shutdown_profiled_child(&mut child, target_pid);
        return Err(error.into());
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
