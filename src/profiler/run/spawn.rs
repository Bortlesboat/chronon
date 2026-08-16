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
use super::startup::{
    run_spawn_startup, run_untraced_spawn_startup, StartupError, StartupProbeContext, StartupTarget,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum SpawnStartup {
    TraceExec,
    Poll,
    Direct,
}

impl SpawnStartup {
    #[must_use]
    pub(crate) fn for_stack_mode(self, stack_mode: StackMode) -> Self {
        if stack_mode == StackMode::NativeOnly {
            Self::Direct
        } else {
            self
        }
    }
}

pub(crate) struct SpawnRequest {
    executable: String,
    args: Vec<String>,
    launch_kind: ExecutableKind,
    startup: SpawnStartup,
}

impl SpawnRequest {
    pub(crate) fn new(command: &[String], startup: SpawnStartup) -> Self {
        debug_assert!(
            !command.is_empty(),
            "SpawnRequest requires at least one command element"
        );
        let executable = command[0].clone();
        let args = command[1..].to_vec();
        let launch_kind = if matches!(startup, SpawnStartup::Direct) {
            ExecutableKind::Unknown
        } else {
            match resolve_executable(&executable) {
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

    pub(crate) fn executable(&self) -> &str {
        &self.executable
    }

    pub(crate) fn args(&self) -> &[String] {
        &self.args
    }

    pub(crate) fn launch_kind(&self) -> ExecutableKind {
        self.launch_kind
    }

    pub(crate) fn startup(&self) -> SpawnStartup {
        self.startup
    }

    pub(crate) fn spawn(&self) -> std::io::Result<Child> {
        let mut command = Command::new(&self.executable);
        command
            .args(&self.args)
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());

        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if matches!(self.startup, SpawnStartup::TraceExec) {
            chronon_suspend::spawn_tracing::prepare_command_for_traced_startup(&mut command);
        }

        command.spawn()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SpawnBootstrapEvent {
    Attaching { pid: i32 },
    Following { target_pid: i32, root_pid: i32 },
    InitializingNative,
}

#[derive(Debug, thiserror::Error)]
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
        exit: Option<ProcessExit>,
    },
    #[error("the spawned process exited before profiling initialization completed")]
    InitializeAfterExit {
        #[source]
        source: chronon::Error,
        status: std::process::ExitStatus,
        exit: Option<ProcessExit>,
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
            Self::Startup { exit, .. }
            | Self::InitializeAfterExit { exit, .. }
            | Self::Initialize { exit, .. }
            | Self::InitializeWait { exit, .. } => *exit,
            Self::EarlyExit(EarlyChildExitError::Exited { exit, .. }) => *exit,
            Self::Spawn(_)
            | Self::ProcessId(_)
            | Self::EarlyExit(_)
            | Self::NativeAttach { .. }
            | Self::ExceptionDetectionUnsupported(_) => None,
        }
    }
}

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

pub(crate) fn bootstrap_spawn_target<'a>(
    request: &'a SpawnRequest,
    prepare: impl FnOnce() -> (
        chronon::UnwinderConfig,
        StartupProbeContext<'a>,
        chronon::ProfilingMode,
        chronon::ThreadSelection,
    ),
    mut on_event: impl FnMut(SpawnBootstrapEvent),
) -> Result<BootstrappedTarget, SpawnBootstrapError> {
    let use_traced_startup = matches!(request.startup(), SpawnStartup::TraceExec);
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
    let (unwinder_config, startup_context, requested_mode, thread_selection) = prepare();
    tracing::debug!(
        target: "chronon::startup::spawn",
        pid,
        mode = ?unwinder_config.profiling.mode,
        "spawn profiling mode resolved"
    );

    let startup_target = if matches!(request.startup(), SpawnStartup::Direct) {
        std::thread::sleep(Duration::from_millis(50));
        check_early_child_exit(&mut child)?;
        tracing::debug!(
            target: "chronon::startup::spawn",
            pid,
            "creating native-only unwinder for spawned process"
        );
        let unwinder = AnyUnwinder::create_native_only(pid, unwinder_config).map_err(|source| {
            kill_child(&mut child);
            SpawnBootstrapError::NativeAttach { pid, source }
        })?;
        StartupTarget::new(pid, unwinder)
    } else {
        let startup_result = if use_traced_startup {
            tracing::debug!(
                target: "chronon::startup::spawn",
                pid,
                "handoff to traced spawn startup sequence"
            );
            run_spawn_startup(&mut child, startup_context)
        } else {
            tracing::debug!(
                target: "chronon::startup::spawn",
                pid,
                "handoff to untraced spawn startup sequence"
            );
            run_untraced_spawn_startup(&mut child, startup_context)
        };
        startup_result.map_err(|source| {
            let exit = source.process_exit();
            SpawnBootstrapError::Startup { source, exit }
        })?
    };

    let StartupTarget {
        pid: target_pid,
        unwinder: uninit_unwinder,
        recorded_startup_exit,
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

    if uninit_unwinder.has_native() {
        on_event(SpawnBootstrapEvent::InitializingNative);
    }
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
            let failure = match child.try_wait() {
                Ok(Some(status)) => SpawnBootstrapError::InitializeAfterExit {
                    source,
                    status,
                    exit: None,
                },
                Ok(None) => SpawnBootstrapError::Initialize {
                    pid: target_pid,
                    source,
                    exit: None,
                },
                Err(wait_error) => SpawnBootstrapError::InitializeWait {
                    source: wait_error,
                    initialize: source,
                    exit: None,
                },
            };
            let shutdown_exit = shutdown_profiled_child(&mut child, target_pid);
            let recovered_exit = match &failure {
                SpawnBootstrapError::InitializeAfterExit { status, .. } => {
                    Some(ProcessExit::from_exit_status(*status))
                }
                _ => None,
            }
            .or(shutdown_exit)
            .or(recorded_startup_exit);
            return Err(match failure {
                SpawnBootstrapError::InitializeAfterExit { source, status, .. } => {
                    SpawnBootstrapError::InitializeAfterExit {
                        source,
                        status,
                        exit: recovered_exit,
                    }
                }
                SpawnBootstrapError::Initialize { pid, source, .. } => {
                    SpawnBootstrapError::Initialize {
                        pid,
                        source,
                        exit: recovered_exit,
                    }
                }
                SpawnBootstrapError::InitializeWait {
                    source, initialize, ..
                } => SpawnBootstrapError::InitializeWait {
                    source,
                    initialize,
                    exit: recovered_exit,
                },
                _ => unreachable!("initialization failure classification is exhaustive"),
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
