//! Process introspection helpers and post-failure cleanup of spawned children.

use std::io::ErrorKind;
use std::process::Child;
use std::time::Duration;

use chronon_process::children::discover_children;
use chronon_process::startup::ExecutableKind;
use chronon_process::state::{process_exists, process_image_identity};
use chronon_suspend::ProcessExit;

use super::super::lifecycle::{kill_descendants, kill_direct_children_best_effort};
use super::error::{multiple_python_children_error, StartupError};
use super::types::{StartupProbeContext, StartupResult, StartupTarget};

/// Maximum retry attempts when killing a child after a failed startup probe.
///
/// Linux needs retries because ptrace-exit zombies can delay `waitpid`
/// reaping.
#[cfg(target_os = "linux")]
const FAILED_SPAWN_CLEANUP_MAX_RETRIES: usize = 25;
/// Delay between child-cleanup retry attempts on Linux.
#[cfg(target_os = "linux")]
const FAILED_SPAWN_CLEANUP_RETRY_INTERVAL: Duration = Duration::from_millis(10);
/// Maximum retry attempts when killing a child after a failed startup probe.
///
/// macOS does not have Linux's ptrace-exit zombie issue, but SIGKILL delivery
/// is still asynchronous. A short poll avoids false cleanup notes without
/// adding the larger Linux retry budget to every failed startup.
#[cfg(target_os = "macos")]
const FAILED_SPAWN_CLEANUP_MAX_RETRIES: usize = 5;
/// Delay between child-cleanup retry attempts on macOS.
#[cfg(target_os = "macos")]
const FAILED_SPAWN_CLEANUP_RETRY_INTERVAL: Duration = Duration::from_millis(5);

#[cfg(target_os = "linux")]
pub(super) fn process_has_loaded_libpython(pid: i32) -> bool {
    chronon_process::startup::linux::process_has_loaded_libpython(pid)
}

#[cfg(target_os = "macos")]
pub(super) fn process_has_loaded_libpython(pid: i32) -> bool {
    chronon_process::startup::macos::process_has_loaded_libpython(pid)
}

#[cfg(target_os = "linux")]
pub(super) fn classify_process_executable(pid: i32) -> ExecutableKind {
    chronon_process::startup::linux::classify_process_executable(pid)
}

#[cfg(target_os = "macos")]
pub(super) fn classify_process_executable(pid: i32) -> ExecutableKind {
    chronon_process::startup::macos::classify_process_executable(pid)
}

pub(super) fn python_child_pids(root_pid: i32) -> Vec<i32> {
    discover_children(root_pid)
        .into_iter()
        .filter(|pid| direct_child_looks_like_python(*pid))
        .collect()
}

pub(super) fn direct_child_looks_like_python(pid: i32) -> bool {
    classify_process_executable(pid).is_python_binary() || process_has_loaded_libpython(pid)
}

/// Outcome of probing a wrapper's direct children for an unwinder target.
pub(super) enum DirectChildProbe {
    /// Single Python child whose unwinder built successfully. Boxed because
    /// [`StartupTarget`] carries an [`AnyUnwinder`] that dwarfs the other
    /// variants.
    Selected(Box<StartupTarget>),
    /// Single Python child found, but unwinder creation failed (e.g. runtime
    /// not initialised yet, or the kernel denied memory access). The caller
    /// records the error so timeout-fallback classification matches the
    /// non-wrapper path, and retries on the next probe iteration.
    NotReady(chronon::Error),
    /// No Python child to commit to yet — keep probing.
    NoCandidates,
}

/// Look for a single obvious Python child of `root_pid`. Outcomes:
///
/// - exactly one Python child and we can build an unwinder for it →
///   [`DirectChildProbe::Selected`]
/// - exactly one Python child but unwinder creation failed →
///   [`DirectChildProbe::NotReady`] carrying the underlying error
/// - zero candidates → [`DirectChildProbe::NoCandidates`]
/// - more than one Python child → `Err` (chronon profiles one process per run)
/// - the single candidate vanished mid-probe → `Err(StartupError::ProcessGone)`
pub(super) fn try_create_direct_child_target(
    root_pid: i32,
    candidates: &[i32],
    context: StartupProbeContext<'_>,
) -> StartupResult<DirectChildProbe> {
    match candidates {
        [] => Ok(DirectChildProbe::NoCandidates),
        &[child_pid] => match context.create_unwinder(child_pid) {
            Ok(unwinder) => Ok(DirectChildProbe::Selected(Box::new(StartupTarget::new(
                child_pid, unwinder,
            )))),
            // The child was here when we scanned /proc but has already
            // exited. Surface that directly instead of grinding on through
            // the deadline and reporting a generic timeout.
            Err(_) if !process_exists(child_pid) => {
                tracing::debug!(
                    target: "chronon::startup::children",
                    root_pid,
                    child_pid,
                    "single Python child exited before unwinder creation; reporting process_gone"
                );
                Err(StartupError::process_gone(ProcessExit::Disappeared))
            }
            Err(err) => Ok(DirectChildProbe::NotReady(err)),
        },
        _ => Err(multiple_python_children_error(context, candidates)),
    }
}

pub(crate) fn attached_pid_executable(pid: i32) -> String {
    process_image_identity(pid)
        .map(|identity| identity.executable_path().to_owned())
        .unwrap_or_else(|| format!("pid {pid}"))
}

pub(crate) fn is_benign_child_cleanup_error(err: &std::io::Error) -> bool {
    matches!(err.kind(), ErrorKind::InvalidInput | ErrorKind::NotFound)
        || matches!(err.raw_os_error(), Some(libc::ESRCH | libc::ECHILD))
}

fn cleanup_failed_spawn_child_with_retries(
    child: &mut Child,
    max_retries: usize,
    retry_interval: Duration,
) -> Result<(), String> {
    let pid = child.id() as i32;
    tracing::debug!(
        target: "chronon::startup::cleanup",
        pid,
        max_retries,
        ?retry_interval,
        "cleaning up failed startup child"
    );
    match child.try_wait() {
        Ok(Some(_)) => {
            tracing::debug!(
                target: "chronon::startup::cleanup",
                pid,
                "startup child already exited before cleanup"
            );
            return Ok(());
        }
        // ECHILD: the child was already reaped (e.g. by SpawnTraceSession::poll_event
        // calling waitpid). This is not an error.
        Err(ref err) if is_benign_child_cleanup_error(err) => {
            tracing::debug!(
                target: "chronon::startup::cleanup",
                pid,
                "startup child already reaped before cleanup"
            );
            return Ok(());
        }
        _ => {}
    }

    kill_descendants(pid);
    let mut cleanup_error = match child.kill() {
        Ok(()) => None,
        // ESRCH: process is already gone, not an error.
        Err(ref err) if is_benign_child_cleanup_error(err) => {
            tracing::debug!(
                target: "chronon::startup::cleanup",
                pid,
                "startup child already gone when attempting kill"
            );
            return Ok(());
        }
        Err(err) => Some(format!("failed to kill child process: {err}")),
    };

    for _ in 0..max_retries {
        match child.try_wait() {
            Ok(Some(_)) => return Ok(()),
            Ok(None) => std::thread::sleep(retry_interval),
            Err(err) if is_benign_child_cleanup_error(&err) => return Ok(()),
            Err(err) => {
                let wait_err = format!("failed waiting for killed child: {err}");
                cleanup_error = Some(match cleanup_error {
                    Some(prev) => format!("{prev}; {wait_err}"),
                    None => wait_err,
                });
                break;
            }
        }
    }

    match child.try_wait() {
        Ok(Some(_)) => return Ok(()),
        Ok(None) => {
            // The child is still alive after SIGKILL and all retries. This
            // typically means a D-state (uninterruptible kernel sleep, e.g.
            // stuck NFS). An unbounded wait would hang the profiler, so we
            // give up and let the OS reap the zombie when the profiler exits.
            let wait_err = "child did not exit after SIGKILL; leaving for OS reap".to_string();
            cleanup_error = Some(match cleanup_error {
                Some(prev) => format!("{prev}; {wait_err}"),
                None => wait_err,
            });
        }
        Err(err) => {
            let wait_err = format!("final wait attempt failed: {err}");
            cleanup_error = Some(match cleanup_error {
                Some(prev) => format!("{prev}; {wait_err}"),
                None => wait_err,
            });
        }
    }

    let result = cleanup_error.map_or(Ok(()), Err);
    match &result {
        Ok(()) => tracing::debug!(
            target: "chronon::startup::cleanup",
            pid,
            "failed startup child cleanup finished"
        ),
        Err(err) => {
            tracing::debug!(
                target: "chronon::startup::cleanup",
                pid,
                error = %err,
                "failed startup child cleanup ended with errors"
            );
        }
    }
    result
}

pub(super) fn cleanup_failed_spawn_startup_child(
    child: &mut Child,
    pid: i32,
    err: StartupError,
    context: StartupProbeContext<'_>,
) -> StartupResult<StartupTarget> {
    if matches!(err, StartupError::ProcessGone(_)) {
        // A wrapper that backgrounded Python and then exited (`python … &`
        // with no `wait`) hits this branch before the throttled child probe
        // had a chance to promote the Python child. Best-effort kill any
        // direct children we can still see — by the time we get here the
        // wrapper may already be reaped and its children reparented to init,
        // in which case this is a no-op.
        if context.forked_child_policy().should_follow() {
            tracing::debug!(
                target: "chronon::startup::cleanup",
                pid,
                "wrapper exited before child probe promoted; sweeping any remaining direct children before bailing"
            );
            kill_direct_children_best_effort(pid);
        } else {
            tracing::debug!(
                target: "chronon::startup::cleanup",
                pid,
                "spawn startup already observed target exit; skipping redundant child cleanup"
            );
        }
        return Err(err);
    }

    tracing::debug!(
        target: "chronon::startup::cleanup",
        pid,
        error = %err,
        "spawn startup probing failed; cleaning up child"
    );
    if context.forked_child_policy().should_follow() {
        // Only wrappers have grandchildren we need to mop up. For a bare
        // Python target, those "children" are subprocesses Python itself
        // launched and are not ours to kill.
        kill_direct_children_best_effort(pid);
    }
    match cleanup_failed_spawn_child_with_retries(
        child,
        FAILED_SPAWN_CLEANUP_MAX_RETRIES,
        FAILED_SPAWN_CLEANUP_RETRY_INTERVAL,
    ) {
        Ok(()) => {
            tracing::debug!(
                target: "chronon::startup::cleanup",
                pid,
                "failed startup child cleanup completed"
            );
            Err(err)
        }
        Err(cleanup_err) => {
            tracing::debug!(
                target: "chronon::startup::cleanup",
                pid,
                cleanup_error = %cleanup_err,
                "failed startup child cleanup also failed"
            );
            Err(err.with_cleanup(cleanup_err))
        }
    }
}
