//! Startup readiness polling.

mod discovery;
mod error;
mod probe;
mod types;

use std::process::Child;

use chronon_process::state::{process_liveness, ProcessLiveness};
use chronon_process::Pid;
use chronon_suspend::ProcessExit;

use crate::profiler::unwinder::AnyUnwinder;

pub use discovery::unsupported_python_runtime_message;
pub use discovery::{
    attached_pid_executable, detect_unsupported_python_runtime_from_executable,
    detected_unsupported_python_runtime, UnsupportedPythonRuntimeMessage,
};
pub use error::StartupError;
pub use probe::{mode_name, mode_requires_python};
pub use types::{ForkedChildPolicy, StartupCapture, StartupProbeContext, StartupTarget};

use super::lifecycle::{child_pid, try_reap_spawned_child};
use discovery::cleanup_failed_spawn_startup_child;
use probe::run_startup_loop;
use types::StartupResult;

pub fn run_spawn_startup(
    child: &mut Child,
    context: StartupProbeContext<'_>,
) -> StartupResult<StartupTarget> {
    let pid = child_pid(child)
        .map_err(|source| StartupError::operation("validate spawned process ID", source))?;
    run_startup_loop(pid, context, || match try_reap_spawned_child(child) {
        Ok(Some(status)) => Err(StartupError::process_gone(ProcessExit::from_exit_status(
            status,
        ))),
        Ok(None) => Ok(()),
        Err(source) => Err(StartupError::ChildStatus { source }),
    })
    .map_err(|error| cleanup_failed_spawn_startup_child(child, error))
}

pub fn run_attached_pid_startup_raw(
    pid: i32,
    context: StartupProbeContext<'_>,
) -> StartupResult<AnyUnwinder> {
    run_startup_loop(pid, context, || {
        match process_liveness(Pid::from_raw(pid)).map_err(|source| {
            StartupError::operation("checking attached process liveness", source)
        })? {
            ProcessLiveness::Alive => Ok(()),
            ProcessLiveness::Gone => Err(StartupError::process_gone(ProcessExit::Disappeared)),
        }
    })
    .map(|target| target.unwinder)
}
