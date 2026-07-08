//! Spawn-startup probing for the `run` command.
//!
//! After spawning a target process, the profiler needs to discover whether it
//! is Python before entering the sampling loop. This module drives that
//! startup probe: it polls for exec transitions and periodically attempts
//! unwinder creation, timing out with a user-facing error when the requested
//! profiling mode never becomes ready.

mod discovery;
mod error;
mod event;
mod probe;
mod types;

use std::process::Child;
use std::time::Instant;

use chronon_suspend::spawn_tracing::SpawnTraceSession;

use super::RunOptions;
use crate::cli::output::CliDiagnostic;
use crate::cli::unwinder::AnyUnwinder;
use chronon_suspend::ProcessExit;

pub(super) use discovery::{attached_pid_executable, is_benign_child_cleanup_error};
pub(super) use error::StartupError;
pub(super) use types::{ForkedChildPolicy, StartupProbeContext, StartupTarget};

use discovery::cleanup_failed_spawn_startup_child;
use error::attached_pid_startup_diagnostic;
use event::{AttachedPidStartupAdapter, TracedStartupAdapter, UntracedStartupAdapter};
use probe::{attach_traced_startup, finish_startup_probe, probe_startup, run_startup_loop};
use types::{StartupProbeDeadline, StartupResult};

/// Run traced startup probing: attach to the child via ptrace, poll for exec
/// transitions and Python readiness, and return an unwinder.
///
/// If probing fails, the child is killed and cleaned up before the error is
/// returned.
///
/// # Errors
///
/// Returns an error message if the child exits, the probe times out without
/// a viable fallback, or cleanup after a failure also fails.
pub(super) fn run_spawn_startup(
    child: &mut Child,
    context: StartupProbeContext<'_>,
) -> StartupResult<StartupTarget> {
    let pid = super::lifecycle::child_pid(child).map_err(|source| StartupError::Operation {
        step: "validate spawned process ID",
        source: Box::new(source),
    })?;
    tracing::debug!(
        target: "chronon::startup::probe",
        pid,
        executable = context.executable,
        launch_kind = ?context.launch_kind,
        direct_binary_launch = context.direct_binary_launch,
        mode = context.opts.capture.mode().name(),
        native = context.opts.capture.native(),
        native_only = context.opts.capture.native_only(),
        "spawn startup probing requested"
    );
    let (session, deadlines) =
        match attach_traced_startup(pid, context, SpawnTraceSession::attach_traceme_child) {
            Ok(parts) => parts,
            Err(err) => {
                if matches!(
                    err,
                    StartupError::TimedOut {
                        wait: chronon_suspend::spawn_tracing::SpawnTraceWait::InitialTraceStop
                    }
                ) {
                    if let Some(recovered) = context.recover_initial_attach_timeout(pid) {
                        return match recovered {
                            Ok(unwinder) => Ok(StartupTarget::new(pid, unwinder)),
                            Err(recovered_err) => cleanup_failed_spawn_startup_child(
                                child,
                                pid,
                                recovered_err,
                                context,
                            ),
                        };
                    }
                }
                return cleanup_failed_spawn_startup_child(child, pid, err, context);
            }
        };
    // Detach before the profiling loop tries to seize the same process.
    let mut adapter = TracedStartupAdapter { session };
    let probe = probe_startup(&mut adapter, context, &deadlines);
    let TracedStartupAdapter { session } = adapter;
    let (result, recorded_exit) = match (probe, session.detach_and_take_exit()) {
        (Ok(probe), Ok(recorded_exit)) => {
            (finish_startup_probe(pid, context, probe), recorded_exit)
        }
        (Ok(_), Err(error)) => (
            Err(StartupError::operation("detach startup tracer", error)),
            None,
        ),
        (Err(err), Ok(recorded_exit)) => (Err(err), recorded_exit),
        (Err(err), Err(error)) => (Err(err.with_cleanup(error)), None),
    };
    match result {
        Ok(mut target) => {
            tracing::debug!(
                target: "chronon::startup::probe",
                pid,
                ?recorded_exit,
                "spawn startup probing finished successfully"
            );
            target.recorded_startup_exit = recorded_exit;
            Ok(target)
        }
        Err(err) => {
            let err = upgrade_err_with_recorded_exit(err, recorded_exit);
            cleanup_failed_spawn_startup_child(child, pid, err, context)
        }
    }
}

fn upgrade_err_with_recorded_exit(
    err: StartupError,
    recorded_exit: Option<ProcessExit>,
) -> StartupError {
    if err.process_exit().is_some() {
        return err;
    }
    recorded_exit.map(StartupError::process_gone).unwrap_or(err)
}

/// Run untraced startup probing: poll for Python readiness without ptrace,
/// relying only on `try_wait` for liveness.
///
/// Used when traced startup is disabled (e.g. `--native` on non-Python binaries).
///
/// # Errors
///
/// Returns an error message if the child exits or the probe times out
/// without becoming ready for the requested profiling mode.
pub(super) fn run_untraced_spawn_startup(
    child: &mut Child,
    context: StartupProbeContext<'_>,
) -> StartupResult<StartupTarget> {
    let pid = super::lifecycle::child_pid(child).map_err(|source| StartupError::Operation {
        step: "validate spawned process ID",
        source: Box::new(source),
    })?;
    let deadlines = StartupProbeDeadline::from_deadline(Instant::now() + context.startup_timeout());
    let mut adapter = UntracedStartupAdapter { child, pid };
    run_startup_loop(&mut adapter, context, &deadlines)
}

pub(super) fn run_attached_pid_startup_raw(
    pid: i32,
    context: StartupProbeContext<'_>,
) -> StartupResult<AnyUnwinder> {
    tracing::debug!(
        target: "chronon::startup::probe",
        pid,
        executable = context.executable,
        mode = context.opts.capture.mode().name(),
        native = context.opts.capture.native(),
        native_only = context.opts.capture.native_only(),
        "attached pid startup probing requested"
    );

    let deadlines = StartupProbeDeadline::from_deadline(Instant::now() + context.startup_timeout());
    let mut adapter = AttachedPidStartupAdapter { pid };
    run_startup_loop(&mut adapter, context, &deadlines).map(|target| target.unwinder)
}

pub(super) fn run_attached_pid_startup(
    pid: i32,
    context: StartupProbeContext<'_>,
) -> Result<AnyUnwinder, CliDiagnostic> {
    run_attached_pid_startup_raw(pid, context).map_err(|err| {
        attached_pid_startup_diagnostic(pid, context.executable, context.startup_timeout(), err)
    })
}
