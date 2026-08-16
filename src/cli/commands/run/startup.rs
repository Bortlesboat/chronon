//! CLI diagnostics for profiler-owned startup probing.

use std::time::Duration;

use chronon_suspend::ProcessExit;

use crate::cli::error_messages::program_display_name;
use crate::cli::output::{permission_error_diagnostic, source_error_diagnostic, CliDiagnostic};
use crate::profiler::run::startup::{
    detect_unsupported_python_runtime_from_executable, StartupCapture, StartupProbeContext,
};

pub(super) use crate::profiler::run::startup::{
    run_attached_pid_startup_raw, ForkedChildPolicy, StartupError,
};

impl StartupError {
    pub(crate) fn into_diagnostic(self, command: &str, executable: &str) -> CliDiagnostic {
        let permission_denied = self.is_permission_denied();
        match self {
            Self::ChildStatus { source } => source_error_diagnostic(
                "Chronon couldn't check whether the spawned process was still running.",
                "",
                &source,
                permission_denied,
                "Retry the command. If this keeps happening, capture the full diagnostic and report it.",
            ),
            Self::ProcessGone(exit) => process_gone_diagnostic(command, executable, exit),
            Self::Cleanup { startup, cleanup } => startup
                .into_diagnostic(command, executable)
                .note(format!(
                    "Cleanup after the failed startup also reported: {cleanup}"
                )),
            Self::TimedOut { wait } => CliDiagnostic::error(
                "Chronon couldn't make the spawned process ready for profiling in time.",
            )
            .cause(format!(
                "Startup probing timed out while waiting for {}.",
                wait.description()
            ))
            .fix("If the command is short-lived, use a longer-running workload or attach to an existing process with `--pid`."),
            Self::Direct {
                summary,
                detail,
                fix,
            } => CliDiagnostic::error(summary).cause(detail).fix(fix),
            Self::PermissionDenied { summary, detail } => permission_error_diagnostic(
                CliDiagnostic::error(summary),
                &chronon_process::Error::permission_denied(detail),
            ),
            Self::Operation { step, source } => source_error_diagnostic(
                "Chronon hit an operating-system error while preparing the spawned process for profiling.",
                format!("{step} failed"),
                source.as_ref(),
                permission_denied,
                "Retry the command. If this keeps happening, capture the full diagnostic and report it.",
            ),
            Self::Invariant { detail } => CliDiagnostic::error(
                "Chronon reached an invalid internal startup state.",
            )
            .cause(detail)
            .fix("Retry the command. If this keeps happening, capture the full diagnostic and report it."),
            Self::Trace(error) => source_error_diagnostic(
                "Chronon hit an operating-system error while tracing the spawned process.",
                "",
                &error,
                permission_denied,
                "Retry the command. If this keeps happening, capture the full diagnostic and report it.",
            ),
            Self::ChildDiscovery { root_pid, source } => source_error_diagnostic(
                "Chronon couldn't inspect the spawned process tree.",
                format!("Failed to discover children of process {root_pid}"),
                &source,
                permission_denied,
                "Retry the command. If this persists, check access to the target process tree.",
            ),
            Self::Classification { pid, source } => source_error_diagnostic(
                "Chronon couldn't classify the spawned process executable.",
                format!("Failed to classify process {pid}"),
                &source,
                permission_denied,
                "Check that the target executable is readable and is a valid native binary.",
            ),
        }
    }
}

fn process_gone_diagnostic(command: &str, executable: &str, exit: ProcessExit) -> CliDiagnostic {
    match exit {
        ProcessExit::Exited(0) => {
            let mut diagnostic = CliDiagnostic::error(
                "The target command finished before Chronon could collect its first sample.",
            )
            .detail(format!(
                "`{command}` exited successfully while Chronon was still attaching and probing startup state."
            ))
            .fix("Retry with a longer-lived workload, or start the target first and attach to it with `--pid`.");

            if let Some(message) = detect_unsupported_python_runtime_from_executable(executable) {
                diagnostic = diagnostic
                    .note(format!(
                        "{} Python stack collection would still have failed even if the process had stayed alive longer.",
                        message.cause
                    ))
                    .fix("Retry with a longer-lived workload, or start the target first and attach with `--pid`. If you need Python stacks, use upstream CPython 3.13+ or a Chronon-patched 3.12 runtime; for native-only data, use `--native-only`.");
            }

            diagnostic
        }
        ProcessExit::Exited(code) => CliDiagnostic::error(
            "The target command exited before Chronon could begin sampling.",
        )
        .cause(format!("`{command}` exited during startup with code {code}."))
        .fix("Inspect the command's own output above, then retry once it stays alive long enough to sample."),
        ref exit @ ProcessExit::Signaled(_) => CliDiagnostic::error(
            "The target command was terminated before Chronon could begin sampling.",
        )
        .cause(format!("`{command}` {exit} during startup."))
        .fix("Inspect the command's own output above and any external supervisor limits, then retry."),
        ProcessExit::Disappeared => CliDiagnostic::error(
            "The target command disappeared before Chronon could begin sampling.",
        )
        .detail(format!(
            "Chronon lost the spawned process `{command}` before startup probing completed."
        ))
        .fix("Retry with a longer-lived workload, or attach to an existing process with `--pid`."),
    }
}
pub(super) fn attached_pid_startup_diagnostic(
    pid: i32,
    executable: &str,
    startup_timeout: Duration,
    error: StartupError,
) -> CliDiagnostic {
    let permission_denied = error.is_permission_denied();
    match error {
        StartupError::ProcessGone(exit) => CliDiagnostic::error(
            "The target process exited before Chronon could begin sampling.",
        )
        .cause(format!("Process {pid} {exit} during startup probing."))
        .fix("Retry with a longer-lived workload, or attach after the target has become a stable Python process."),
        StartupError::TimedOut { .. } => CliDiagnostic::error(
            "Chronon couldn't make the target process ready for profiling in time.",
        )
        .cause(format!(
            "Process {pid} never became ready for profiling within {} ms.",
            startup_timeout.as_millis()
        ))
        .fix("If the process is a wrapper that will exec Python, increase `--startup-timeout` or attach once Python is running. Use `--native-only` if you only need native stacks."),
        StartupError::Direct {
            summary,
            detail,
            fix,
        } => CliDiagnostic::error(summary).cause(detail).fix(fix),
        StartupError::PermissionDenied { summary, detail } => permission_error_diagnostic(
            CliDiagnostic::error(summary),
            &chronon_process::Error::permission_denied(detail),
        ),
        StartupError::Operation { step, source } => source_error_diagnostic(
            "Chronon hit an operating-system error while probing the target process for startup readiness.",
            format!("{step} failed"),
            source.as_ref(),
            permission_denied,
            "Retry the attach. If this keeps happening, capture the diagnostic and report it.",
        ),
        StartupError::Trace(error) => source_error_diagnostic(
            "Chronon hit an operating-system error while tracing the target during startup.",
            "",
            &error,
            permission_denied,
            "Retry the attach. If this keeps happening, capture the diagnostic and report it.",
        ),
        StartupError::Invariant { detail } => CliDiagnostic::error(
            "Chronon reached an invalid internal startup state.",
        )
        .cause(detail)
        .fix("Retry the attach. If this keeps happening, capture the diagnostic and report it."),
        StartupError::ChildDiscovery { root_pid, source } => source_error_diagnostic(
            "Chronon couldn't inspect the target process tree.",
            format!("Failed to discover children of process {root_pid}"),
            &source,
            permission_denied,
            "Retry the attach. If this persists, check access to the target process tree.",
        ),
        StartupError::Classification {
            pid: classified_pid,
            source,
        } => source_error_diagnostic(
            "Chronon couldn't classify the target process executable.",
            format!("Failed to classify process {classified_pid}"),
            &source,
            permission_denied,
            "Check that the process executable and memory mappings are readable.",
        ),
        StartupError::ChildStatus { source } => source_error_diagnostic(
            "Chronon couldn't check whether the target process was still running.",
            "",
            &source,
            permission_denied,
            format!(
                "Retry the attach to `{}`. If this keeps happening, capture the full diagnostic and report it.",
                program_display_name(executable)
            ),
        ),
        StartupError::Cleanup { startup, .. } => {
            attached_pid_startup_diagnostic(pid, executable, startup_timeout, *startup)
        }
    }
}

pub(super) fn attached_pid_executable(pid: i32) -> String {
    crate::profiler::run::startup::attached_pid_executable(
        pid,
        crate::cli::config::attach_options_from_env(),
    )
}

pub(super) fn run_attached_pid_startup(
    pid: i32,
    context: StartupProbeContext<'_>,
) -> Result<crate::profiler::unwinder::AnyUnwinder, CliDiagnostic> {
    run_attached_pid_startup_raw(pid, context).map_err(|error| {
        attached_pid_startup_diagnostic(pid, context.executable, context.startup_timeout(), error)
    })
}

pub(super) fn context_from_capture<'a>(
    executable: &'a str,
    launch_kind: chronon_python_engine::startup::ExecutableKind,
    capture: crate::cli::CaptureOptions,
    unwinder: chronon::UnwinderConfig,
    startup_timeout: Duration,
    forked_child_policy: ForkedChildPolicy,
) -> StartupProbeContext<'a> {
    StartupProbeContext::new(
        executable,
        launch_kind,
        StartupCapture {
            mode: capture.mode().to_profiling_mode(),
            stack_mode: capture.stack_mode(),
        },
        unwinder,
        startup_timeout,
        forked_child_policy,
    )
}
