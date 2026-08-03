use chronon_process::syscall::{
    ArgumentResolutionError, InspectorInitError, ReadErrorClass, ReadOperation, SyscallReadError,
};

use crate::cli::output::{permission_error_diagnostic, CliDiagnostic};

const DEGRADED_DETAIL: &str =
    "Chronon will continue, but this process's output may omit syscall details.";

pub(super) fn init_error_diagnostic(error: InspectorInitError) -> CliDiagnostic {
    let summary = format!(
        "Syscall details are unavailable for process {}.",
        error.pid()
    );
    if error.is_permission_denied() {
        return syscall_permission_diagnostic(summary, error.to_string()).detail(DEGRADED_DETAIL);
    }
    if error.is_internal() {
        return CliDiagnostic::warning(summary)
            .cause(error.to_string())
            .detail(DEGRADED_DETAIL)
            .fix("Capture this diagnostic and report it as a procfs or Chronon bug.");
    }
    CliDiagnostic::warning(summary)
        .cause(error.to_string())
        .detail(DEGRADED_DETAIL)
        .fix("Make sure procfs is mounted at `/proc`, or retry without `--syscalls`.")
}

pub(super) fn read_error_diagnostic(error: SyscallReadError) -> CliDiagnostic {
    let pid = error.pid();
    if error.class() == ReadErrorClass::PermissionDenied {
        return syscall_permission_diagnostic(
            format!("Chronon could not inspect blocked syscalls for process {pid}."),
            error.to_string(),
        )
        .detail(DEGRADED_DETAIL);
    }
    if error.class() == ReadErrorClass::Internal {
        return CliDiagnostic::warning(format!(
            "Chronon encountered an internal procfs error while reading syscall state for process {pid}."
        ))
        .cause(error.to_string())
        .detail(DEGRADED_DETAIL)
        .fix("Capture this diagnostic and report it as a procfs or Chronon bug.");
    }

    match error.operation() {
        ReadOperation::ConvertThreadId => CliDiagnostic::warning(
            "Chronon encountered an invalid Linux thread identifier while adding syscall details.",
        )
        .cause(error.to_string())
        .detail(DEGRADED_DETAIL)
        .fix("Capture this diagnostic and report it as a Chronon bug."),
        ReadOperation::ParseSnapshot => CliDiagnostic::warning(format!(
            "Chronon could not decode the syscall snapshot for thread {} in process {pid}.",
            error.thread_id()
        ))
        .cause(error.to_string())
        .detail(DEGRADED_DETAIL)
        .fix("Retry once. If this persists on the same kernel, capture this diagnostic and report it."),
        ReadOperation::OpenThread | ReadOperation::OpenSnapshot => CliDiagnostic::warning(format!(
            "Chronon could not read syscall state for process {pid}."
        ))
        .cause(error.to_string())
        .detail(DEGRADED_DETAIL)
        .fix("Check that procfs is mounted and the target process is still running, or retry without `--syscalls`."),
    }
}

pub(super) fn argument_error_diagnostic(error: ArgumentResolutionError) -> CliDiagnostic {
    syscall_permission_diagnostic(
        format!(
            "Chronon cannot resolve pathname arguments for syscalls in process {}.",
            error.pid()
        ),
        error.to_string(),
    )
    .detail(
        "Syscall names and file descriptors remain available; unreadable pathnames will be omitted.",
    )
}

fn syscall_permission_diagnostic(summary: String, cause: String) -> CliDiagnostic {
    permission_error_diagnostic(
        CliDiagnostic::warning(summary),
        &chronon::Error::permission_denied(cause),
    )
}

#[cfg(test)]
mod tests {
    use super::read_error_diagnostic;
    use chronon_process::syscall::{SnapshotError, SyscallReadError};
    use chronon_process::NativeThreadId;
    use std::num::NonZeroU64;

    fn thread_id(id: u64) -> NativeThreadId {
        NativeThreadId::new(NonZeroU64::new(id).unwrap())
    }

    #[test]
    fn snapshot_errors_name_the_exact_procfs_entry() {
        // GIVEN
        let error = SyscallReadError::ParseSnapshot {
            pid: 42,
            thread_id: thread_id(43),
            source: SnapshotError::Read(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "denied",
            )),
        };

        // WHEN
        let diagnostic = read_error_diagnostic(error);
        let summary = diagnostic.to_string();
        let rendered = diagnostic.render();

        // THEN
        assert_eq!(
            summary,
            "Chronon could not inspect blocked syscalls for process 42."
        );
        assert!(rendered.contains("could not parse `/proc/42/task/43/syscall`"));
        assert!(rendered.contains("CAP_SYS_PTRACE"));
    }

    #[test]
    fn invalid_thread_id_has_bug_report_guidance() {
        // GIVEN
        let value = i32::MAX as u64 + 1;
        let error = SyscallReadError::InvalidThreadId {
            pid: 42,
            thread_id: thread_id(value),
            source: i32::try_from(value).unwrap_err(),
        };

        // WHEN
        let diagnostic = read_error_diagnostic(error);
        let summary = diagnostic.to_string();
        let rendered = diagnostic.render();

        // THEN
        assert_eq!(
            summary,
            "Chronon encountered an invalid Linux thread identifier while adding syscall details."
        );
        assert!(rendered.contains("native thread ID 2147483648"));
        assert!(rendered.contains("report it as a Chronon bug"));
    }
}
