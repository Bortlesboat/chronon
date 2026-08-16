//! Process introspection helpers and post-failure cleanup of spawned children.

use std::io::ErrorKind;
use std::process::Child;
use std::time::Duration;

use chronon_process::children::discover_children;
use chronon_process::state::{
    process_image_identity_with_options, process_liveness, ProcessLiveness,
};
use chronon_process::Pid;
use chronon_python_engine::runtime::{
    detect_live_python_version, detect_python_version_from_executable, DetectedPythonVersion,
};
#[cfg(target_os = "linux")]
pub(super) use chronon_python_engine::startup::linux::{
    classify_process_executable, process_has_loaded_libpython,
};
#[cfg(target_os = "macos")]
pub(super) use chronon_python_engine::startup::macos::{
    classify_process_executable, process_has_loaded_libpython,
};
use chronon_suspend::ProcessExit;

use super::super::lifecycle::{kill_descendants, kill_direct_children_best_effort};
use super::error::{multiple_python_children_error, StartupError};
use super::types::{ForkedChildPolicy, StartupProbeContext, StartupResult, StartupTarget};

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

pub(super) fn python_child_pids(
    root_pid: i32,
    attach: chronon_process::ProcessAttachOptions,
) -> StartupResult<Vec<i32>> {
    let mut python_children = Vec::new();
    for child in discover_children(Pid::from_raw(root_pid)).map_err(|source| {
        StartupError::ChildDiscovery {
            root_pid,
            source: source.into(),
        }
    })? {
        let pid = child.as_raw();
        match direct_child_looks_like_python(pid, attach) {
            Ok(true) => python_children.push(pid),
            Ok(false) => {}
            Err(error) => {
                let liveness = process_liveness(Pid::from_raw(pid)).ok();
                if should_skip_child_snapshot(&error, liveness) {
                    tracing::debug!(
                        target: "chronon::startup::children",
                        root_pid,
                        child_pid = pid,
                        "direct child changed or exited during startup classification; ignoring stale snapshot"
                    );
                } else {
                    return Err(error);
                }
            }
        }
    }
    Ok(python_children)
}

/// Decide whether an error belongs to a stale process-tree snapshot rather
/// than the currently running child. Snapshot-specific inspection failures
/// win even if the PID still appears alive because Linux exposes that exact
/// state while a child is in `exec`.
fn should_skip_child_snapshot(error: &StartupError, liveness: Option<ProcessLiveness>) -> bool {
    matches!(liveness, Some(ProcessLiveness::Gone))
        || matches!(
            error,
            StartupError::Classification { source, .. }
                if source.is_process_snapshot_unavailable()
        )
}

pub(super) fn direct_child_looks_like_python(
    pid: i32,
    attach: chronon_process::ProcessAttachOptions,
) -> StartupResult<bool> {
    let kind = classify_process_executable(pid)
        .map_err(|source| StartupError::Classification { pid, source })?;
    if kind.is_python_binary() {
        return Ok(true);
    }
    if process_has_loaded_libpython(pid)
        .map_err(|source| StartupError::Classification { pid, source })?
    {
        return Ok(true);
    }
    // Framework Python builds on macOS can have a native-looking Mach-O
    // executable and no separately mapped `libpython`, even though their
    // runtime is fully initialised and profileable. Use the same
    // authoritative PyRuntime probe as `chronon::is_python_process` so
    // wrapper child discovery does not discard those processes.
    chronon::is_python_process_with_options(pid, attach)
        .map_err(|source| StartupError::operation("Python runtime classification", source))
}

/// Outcome of probing a wrapper's direct children for an unwinder target.
pub(super) enum DirectChildProbe {
    /// Single Python child whose unwinder built successfully. Boxed because
    /// [`StartupTarget`] carries an `AnyUnwinder` that dwarfs the other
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
            Err(err) => match process_liveness(Pid::from_raw(child_pid)) {
                Ok(ProcessLiveness::Gone) => {
                    tracing::debug!(
                        target: "chronon::startup::children",
                        root_pid,
                        child_pid,
                        "single Python child exited before unwinder creation; reporting process_gone"
                    );
                    Err(StartupError::process_gone(ProcessExit::Disappeared))
                }
                Ok(ProcessLiveness::Alive) => Ok(DirectChildProbe::NotReady(err)),
                Err(source) => Err(StartupError::Operation {
                    step: "checking child liveness",
                    source: Box::new(source),
                }),
            },
        },
        _ => Err(multiple_python_children_error(context, candidates)),
    }
}

pub(crate) fn attached_pid_executable(
    pid: i32,
    attach: chronon_process::ProcessAttachOptions,
) -> String {
    process_image_identity_with_options(Pid::from_raw(pid), attach)
        .ok()
        .flatten()
        .map(|identity| identity.executable_path().to_owned())
        .unwrap_or_else(|| format!("pid {pid}"))
}

pub(crate) fn detect_unsupported_python_runtime_from_executable(
    executable: &str,
) -> Option<UnsupportedPythonRuntimeMessage> {
    let version = detect_python_version_from_executable(executable)?;
    // Executable-only version probing cannot distinguish Chronon's patched 3.12
    // runtime from upstream 3.12, so only emit the fast-exit unsupported hint
    // when the version alone is enough to prove incompatibility.
    if !version_is_definitively_unsupported(&version) {
        return None;
    }
    Some(unsupported_python_runtime_message(&version))
}

#[derive(Debug)]
pub(crate) struct UnsupportedPythonRuntimeMessage {
    pub(crate) summary: String,
    pub(crate) cause: String,
    pub(crate) fix: &'static str,
}

pub(crate) fn detected_unsupported_python_runtime(
    pid: i32,
) -> Option<UnsupportedPythonRuntimeMessage> {
    let version = detect_live_python_version(pid)?;
    if !version_is_definitively_unsupported(&version) {
        return None;
    }
    Some(unsupported_python_runtime_message(&version))
}

pub(crate) fn unsupported_python_runtime_message(
    version: &DetectedPythonVersion,
) -> UnsupportedPythonRuntimeMessage {
    if version.is_upstream_312() {
        return UnsupportedPythonRuntimeMessage {
            summary: format!("Chronon can't profile Python stacks from upstream CPython {version}."),
            cause: format!(
                "Detected upstream CPython {version}. Upstream CPython 3.12 does not publish the debug-offset table Chronon uses to walk Python frames. Chronon supports upstream CPython 3.13+ and Chronon's patched 3.12 runtime."
            ),
            fix: "Retry with Python 3.13+ or a Chronon-patched 3.12 build. If you only need native frames, use `--native-only`.",
        };
    }
    if version.is_supported_upstream_runtime() {
        return UnsupportedPythonRuntimeMessage {
            summary: format!(
                "Chronon found CPython {version}, but this build does not expose a supported runtime layout."
            ),
            cause: format!(
                "Detected CPython {version}, but this process does not expose the upstream runtime layout Chronon expects. This usually means the interpreter is a custom build or its debug-offset data differs from upstream CPython."
            ),
            fix: "Retry with an upstream CPython build that exposes debug offsets, or use `--native-only` if you only need native frames.",
        };
    }
    UnsupportedPythonRuntimeMessage {
        summary: format!("Chronon can't profile Python stacks from CPython {version}."),
        cause: format!(
            "Detected CPython {version}. Chronon supports upstream CPython 3.13+ and Chronon's patched 3.12 runtime for Python stack collection. CPython 3.11 and older do not publish the debug-offset data this unwinder relies on."
        ),
        fix: "Retry with Python 3.13+ or use `--native-only` if you only need native frames.",
    }
}

pub(crate) fn version_is_definitively_unsupported(version: &DetectedPythonVersion) -> bool {
    !version.is_supported_upstream_runtime() && !version.is_upstream_312()
}

pub(super) fn program_display_name(executable: &str) -> String {
    std::path::Path::new(executable)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or(executable)
        .to_string()
}

pub(crate) fn is_benign_child_cleanup_error(err: &std::io::Error) -> bool {
    matches!(err.kind(), ErrorKind::InvalidInput | ErrorKind::NotFound)
        || matches!(err.raw_os_error(), Some(libc::ESRCH | libc::ECHILD))
}

#[allow(clippy::result_large_err)]
fn cleanup_failed_spawn_child_with_retries(
    child: &mut Child,
    max_retries: usize,
    retry_interval: Duration,
) -> Result<(), ChildCleanupError> {
    let pid =
        chronon_process::process_id_from_u32(child.id()).map_err(|error| ChildCleanupError {
            process_id: Some(error.into()),
            kill: None,
            wait: None,
            timed_out: false,
        })?;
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
    let mut kill_error = match child.kill() {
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
        Err(err) => Some(err),
    };
    let mut wait_error = None;

    for _ in 0..max_retries {
        match child.try_wait() {
            Ok(Some(_)) => return Ok(()),
            Ok(None) => std::thread::sleep(retry_interval),
            Err(err) if is_benign_child_cleanup_error(&err) => return Ok(()),
            Err(err) => {
                wait_error = Some(err);
                break;
            }
        }
    }

    let timed_out = match child.try_wait() {
        Ok(Some(_)) => return Ok(()),
        Ok(None) => true,
        Err(err) => {
            wait_error = Some(err);
            false
        }
    };

    let result = if kill_error.is_none() && wait_error.is_none() && !timed_out {
        Ok(())
    } else {
        Err(ChildCleanupError {
            process_id: None,
            kill: kill_error.take(),
            wait: wait_error,
            timed_out,
        })
    };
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

#[derive(Debug)]
struct ChildCleanupError {
    process_id: Option<chronon::Error>,
    kill: Option<std::io::Error>,
    wait: Option<std::io::Error>,
    timed_out: bool,
}

impl std::fmt::Display for ChildCleanupError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut separator = "";
        if let Some(error) = &self.process_id {
            write!(formatter, "invalid child process identifier: {error}")?;
            separator = "; ";
        }
        if let Some(error) = &self.kill {
            write!(
                formatter,
                "{separator}failed to kill child process: {error}"
            )?;
            separator = "; ";
        }
        if let Some(error) = &self.wait {
            write!(
                formatter,
                "{separator}failed waiting for killed child: {error}"
            )?;
            separator = "; ";
        }
        if self.timed_out {
            write!(
                formatter,
                "{separator}child did not exit after SIGKILL; leaving for OS reap"
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for ChildCleanupError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.process_id
            .as_ref()
            .map(|error| error as &(dyn std::error::Error + 'static))
            .or_else(|| {
                self.wait
                    .as_ref()
                    .or(self.kill.as_ref())
                    .map(|error| error as &(dyn std::error::Error + 'static))
            })
    }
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
        if matches!(context.forked_child_policy(), ForkedChildPolicy::Follow) {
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
    if matches!(context.forked_child_policy(), ForkedChildPolicy::Follow) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use chronon_python_engine::startup::ExecutableClassificationError;

    #[cfg(target_os = "linux")]
    fn executable_error(code: i32) -> StartupError {
        StartupError::Classification {
            pid: 123,
            source: ExecutableClassificationError::ProcessExecutable {
                pid: 123,
                source: std::io::Error::from_raw_os_error(code),
            },
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn executable_enoent_is_skipped_even_while_pid_looks_alive() {
        assert!(should_skip_child_snapshot(
            &executable_error(libc::ENOENT),
            Some(ProcessLiveness::Alive),
        ));
        assert!(should_skip_child_snapshot(
            &executable_error(libc::ESRCH),
            None,
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn executable_permission_error_is_not_skipped_for_live_child() {
        assert!(!should_skip_child_snapshot(
            &executable_error(libc::EACCES),
            Some(ProcessLiveness::Alive),
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn any_error_is_skipped_for_gone_child() {
        assert!(should_skip_child_snapshot(
            &StartupError::Invariant { detail: "test" },
            Some(ProcessLiveness::Gone),
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn unavailable_executable_is_a_transient_snapshot_error() {
        let error = StartupError::Classification {
            pid: 123,
            source: ExecutableClassificationError::ProcessExecutableUnavailable { pid: 123 },
        };
        assert!(should_skip_child_snapshot(
            &error,
            Some(ProcessLiveness::Alive)
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn executable_permission_error_is_not_suppressed() {
        let error = StartupError::Classification {
            pid: 123,
            source: ExecutableClassificationError::ProcessExecutableInspection {
                pid: 123,
                source: chronon_process::Error::permission_denied("pid 123"),
            },
        };
        assert!(!should_skip_child_snapshot(
            &error,
            Some(ProcessLiveness::Alive)
        ));
    }
}
