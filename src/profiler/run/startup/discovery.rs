//! Process introspection helpers and post-failure cleanup of spawned children.

use std::process::Child;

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

use super::super::lifecycle::{
    is_benign_child_cleanup_error, kill_descendants, wait_for_child_exit, FORCED_CHILD_EXIT_TIMEOUT,
};
use super::error::StartupError;
use super::types::StartupResult;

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
/// User-facing explanation for a detected but unsupported Python runtime.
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

pub(super) fn cleanup_failed_spawn_startup_child(
    child: &mut Child,
    pid: i32,
    error: StartupError,
) -> StartupError {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return error;
    }
    kill_descendants(pid);
    if let Err(source) = child.kill() {
        if !is_benign_child_cleanup_error(&source) {
            return error.with_cleanup(source);
        }
    }
    match wait_for_child_exit(child, FORCED_CHILD_EXIT_TIMEOUT) {
        Ok(_) => error,
        Err(source) => error.with_cleanup(source),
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
            &executable_error(libc::EIO),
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
