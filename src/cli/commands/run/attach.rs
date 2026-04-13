//! Attach-to-running-process path for the `run` command.
//!
//! Handles `chronon run --pid <PID>`: detects whether the target is Python,
//! creates the appropriate unwinder, and enters the profiling loop.

use std::process;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use chronon::ThreadSelection;
use chronon_process::startup::ExecutableKind;
use chronon_process::state::process_exists;
use colored::Colorize;

#[cfg(not(feature = "native"))]
use crate::cli::output::native_feature_required_diagnostic;
#[cfg(feature = "native")]
use crate::cli::output::target_error_diagnostic;
use crate::cli::output::{
    ensure_process_exists, fatal_with, symbols, target_pid_diagnostic, CliDiagnostic,
};
use crate::cli::unwinder::{AnyUnwinder, InitializedAnyUnwinder, UninitUnwinder};
use crate::subprocess_tracker::SUBPROCESS_PROFILER_ENV;
#[cfg(feature = "native")]
use chronon::ProfilingMode;

use super::config::{create_unwinder_config, ensure_native_only_mode_valid, get_profiling_mode};
use super::lifecycle::ensure_exception_detection_supported;
use super::session::{print_profiling_banner, run_profiling_session, ProfilingSession};
use super::startup;
use super::RunConfig;

struct SubprocessProfilerPolicy {
    pid: i32,
    enabled: bool,
}

enum SubprocessProfilerDisposition {
    Ignore(String),
    WarnAndExit {
        summary: String,
        debug_detail: String,
    },
}

impl SubprocessProfilerPolicy {
    fn new(pid: i32) -> Self {
        Self {
            pid,
            enabled: std::env::var_os(SUBPROCESS_PROFILER_ENV).is_some(),
        }
    }

    fn should_ignore_startup_failure_with(&self, mut pid_exists: impl FnMut(i32) -> bool) -> bool {
        self.enabled && !pid_exists(self.pid)
    }

    fn should_ignore_attach_error_with(
        &self,
        err: &chronon::Error,
        mut pid_exists: impl FnMut(i32) -> bool,
    ) -> bool {
        self.enabled
            && (err.is_process_gone()
                || err.os_error_code() == Some(libc::ENOENT)
                || !pid_exists(self.pid))
    }

    fn should_ignore_startup_failure(&self) -> bool {
        self.should_ignore_startup_failure_with(process_exists)
    }

    fn should_ignore_attach_error(&self, err: &chronon::Error) -> bool {
        self.should_ignore_attach_error_with(err, process_exists)
    }

    fn preflight_disposition(&self) -> Option<SubprocessProfilerDisposition> {
        if self.should_ignore_startup_failure() {
            Some(SubprocessProfilerDisposition::Ignore(
                "target exited before attach preflight".to_string(),
            ))
        } else {
            None
        }
    }

    fn startup_diagnostic_disposition(
        &self,
        diagnostic: &CliDiagnostic,
    ) -> Option<SubprocessProfilerDisposition> {
        if !self.enabled {
            return None;
        }

        if self.should_ignore_startup_failure() {
            return Some(SubprocessProfilerDisposition::Ignore(
                diagnostic.to_string(),
            ));
        }

        let msg = diagnostic.to_string();
        Some(SubprocessProfilerDisposition::WarnAndExit {
            summary: msg.clone(),
            debug_detail: msg,
        })
    }

    fn attach_error_disposition(
        &self,
        summary: String,
        err: &chronon::Error,
    ) -> Option<SubprocessProfilerDisposition> {
        if !self.enabled {
            return None;
        }

        if self.should_ignore_attach_error(err) {
            return Some(SubprocessProfilerDisposition::Ignore(err.to_string()));
        }

        Some(SubprocessProfilerDisposition::WarnAndExit {
            summary,
            debug_detail: err.to_string(),
        })
    }

    fn diagnostic_disposition(
        &self,
        diagnostic: &CliDiagnostic,
    ) -> Option<SubprocessProfilerDisposition> {
        if !self.enabled {
            return None;
        }

        let msg = diagnostic.to_string();
        Some(SubprocessProfilerDisposition::WarnAndExit {
            summary: msg.clone(),
            debug_detail: msg,
        })
    }
}

fn log_subprocess_profiler_skip(pid: i32, stage: &str, detail: impl std::fmt::Display) {
    tracing::debug!(
        target: "chronon::subprocess",
        child_pid = pid,
        stage,
        detail = %detail,
        "subprocess profiler skipped"
    );
}

fn warn_subprocess_profiler_skip(pid: i32, stage: &str, summary: impl std::fmt::Display) {
    eprintln!(
        "{} Skipping subprocess profiler for pid {} during {}: {}",
        "Warning:".yellow().bold(),
        pid.to_string().yellow().bold(),
        stage,
        summary
    );
}

/// Handle a subprocess profiler disposition decision.
///
/// Returns `true` if the caller should early-return (the `Ignore` case).
/// For `WarnAndExit`, this calls `process::exit(1)` and never returns.
/// For `None`, returns `false` (caller should proceed to `fatal_with`).
fn handle_subprocess_disposition(
    disposition: Option<SubprocessProfilerDisposition>,
    pid: i32,
    stage: &str,
) -> bool {
    match disposition {
        Some(SubprocessProfilerDisposition::Ignore(detail)) => {
            log_subprocess_profiler_skip(pid, stage, detail);
            true
        }
        Some(SubprocessProfilerDisposition::WarnAndExit {
            summary,
            debug_detail,
        }) => {
            tracing::debug!(
                target: "chronon::subprocess",
                child_pid = pid,
                stage,
                detail = %debug_detail,
                "subprocess profiler issue downgraded to warning"
            );
            warn_subprocess_profiler_skip(pid, stage, summary);
            process::exit(1);
        }
        None => false,
    }
}

/// Attach to a running process and profile it.
///
/// Probes the target until it becomes ready for the requested profiling mode,
/// then runs the profiling session until interrupted or the duration elapses.
pub(super) fn run_attach(pid: i32, target_rate: u64, running: Arc<AtomicBool>, config: &RunConfig) {
    let mode = get_profiling_mode(&config.format, &config.opts);
    let unwinder_config = create_unwinder_config(mode, &config.opts);
    let subprocess_policy = SubprocessProfilerPolicy::new(pid);

    if subprocess_policy.enabled {
        if handle_subprocess_disposition(
            subprocess_policy.preflight_disposition(),
            pid,
            "attach preflight",
        ) {
            return;
        }
    } else {
        ensure_process_exists(pid);
    }

    if config.opts.capture.native_only {
        ensure_native_only_mode_valid(&config.opts);

        #[cfg(feature = "native")]
        {
            let Some(mut unwinder) = attach_native_unwinder(
                &subprocess_policy,
                mode,
                unwinder_config.native,
                unwinder_config.collect_stats(),
                "native-only mode",
                "Successfully attached (native-only mode)!",
            ) else {
                return;
            };

            return run_attached_session(
                &subprocess_policy,
                target_rate,
                running,
                config,
                &mut unwinder,
            );
        }

        #[cfg(not(feature = "native"))]
        fatal_with(native_feature_required_diagnostic());
    }

    println!(
        "{} Attaching to process {}...",
        symbols::BULLET.cyan(),
        pid.to_string().yellow().bold()
    );

    let executable = startup::attached_pid_executable(pid);
    let startup_context = startup::StartupProbeContext::new(
        &executable,
        ExecutableKind::Unknown,
        false,
        &config.opts,
        unwinder_config,
        Duration::from_millis(config.startup_timeout_ms),
    );

    let unwinder = match startup::run_attached_pid_startup(pid, startup_context) {
        Ok(unwinder) => unwinder,
        Err(err) => {
            if handle_subprocess_disposition(
                subprocess_policy.startup_diagnostic_disposition(&err),
                pid,
                "attach startup",
            ) {
                return;
            }
            fatal_with(err);
        }
    };

    let mut unwinder = match unwinder.init(config.opts.capture.thread_selection()) {
        Ok(unwinder) => unwinder,
        Err(err) => {
            if handle_subprocess_disposition(
                subprocess_policy.attach_error_disposition(
                    format!(
                        "Chronon attached to process {pid}, but profiling could not be initialized."
                    ),
                    &err,
                ),
                pid,
                "attach initialization",
            ) {
                return;
            }
            fatal_with(target_pid_diagnostic(
                format!(
                    "Chronon attached to process {pid}, but profiling could not be initialized."
                ),
                &err,
                pid,
            ));
        }
    };

    if let Err(err) = ensure_exception_detection_supported(&config.opts.capture.mode, &unwinder) {
        if handle_subprocess_disposition(
            subprocess_policy.diagnostic_disposition(&err),
            pid,
            "capability check",
        ) {
            return;
        }
        fatal_with(err);
    }

    println!(
        "{} {}",
        symbols::BULLET.green(),
        "Successfully attached!".green().bold()
    );

    run_attached_session(
        &subprocess_policy,
        target_rate,
        running,
        config,
        &mut unwinder,
    );
}

fn run_attached_session(
    subprocess_policy: &SubprocessProfilerPolicy,
    target_rate: u64,
    running: Arc<AtomicBool>,
    config: &RunConfig,
    unwinder: &mut InitializedAnyUnwinder,
) {
    print_profiling_banner(config.duration, target_rate);
    let session = ProfilingSession::new(subprocess_policy.pid, target_rate, running, config);
    if let Err(err) = run_profiling_session(unwinder, &session) {
        if handle_subprocess_disposition(
            subprocess_policy.diagnostic_disposition(&err),
            subprocess_policy.pid,
            "profiling session",
        ) {
            return;
        }
        fatal_with(err);
    }
}

#[cfg(feature = "native")]
fn attach_native_unwinder(
    subprocess_policy: &SubprocessProfilerPolicy,
    mode: ProfilingMode,
    native_config: chronon::NativeUnwindConfig,
    collect_stats: bool,
    attach_mode: &str,
    success_message: &str,
) -> Option<InitializedAnyUnwinder> {
    let pid = subprocess_policy.pid;
    println!(
        "{} Attaching to process {} ({attach_mode})...",
        symbols::BULLET.cyan(),
        pid.to_string().yellow().bold()
    );

    let unwinder = match AnyUnwinder::create_native_only(pid, mode, native_config, collect_stats) {
        Ok(unwinder) => unwinder,
        Err(err) => {
            if handle_subprocess_disposition(
                subprocess_policy.attach_error_disposition(
                    format!("Chronon couldn't attach to process {pid} for native profiling."),
                    &err,
                ),
                pid,
                "native attach",
            ) {
                return None;
            }
            fatal_with(target_error_diagnostic(
                format!("Chronon couldn't attach to process {pid} for native profiling."),
                &err,
            ));
        }
    };

    let unwinder = match unwinder.init(ThreadSelection::AllThreads) {
        Ok(unwinder) => unwinder,
        Err(err) => {
            if handle_subprocess_disposition(
                subprocess_policy.attach_error_disposition(
                    format!(
                        "Chronon attached to process {pid}, but native profiling could not be initialized."
                    ),
                    &err,
                ),
                pid,
                "native attach initialization",
            ) {
                return None;
            }
            fatal_with(target_error_diagnostic(
                format!(
                    "Chronon attached to process {pid}, but native profiling could not be initialized."
                ),
                &err,
            ));
        }
    };

    println!(
        "{} {}",
        symbols::BULLET.green(),
        success_message.green().bold()
    );

    Some(unwinder)
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::*;

    #[test]
    fn suppresses_subprocess_attach_startup_failure_when_pid_is_gone() {
        let policy = SubprocessProfilerPolicy {
            pid: 42,
            enabled: true,
        };
        assert!(policy.should_ignore_startup_failure_with(|_pid| false));
    }

    #[test]
    fn does_not_suppress_top_level_attach_startup_failure() {
        let policy = SubprocessProfilerPolicy {
            pid: 42,
            enabled: false,
        };
        assert!(!policy.should_ignore_startup_failure_with(|_pid| false));
    }

    #[test]
    fn suppresses_subprocess_attach_errors_for_gone_pids() {
        let err = chronon::Error::memory_read(0x1234, 8, io::Error::from_raw_os_error(libc::ESRCH));
        let policy = SubprocessProfilerPolicy {
            pid: 42,
            enabled: true,
        };
        assert!(policy.should_ignore_attach_error_with(&err, |_pid| true));
    }

    #[test]
    fn keeps_permission_errors_visible_for_live_subprocess_pids() {
        let err = chronon::Error::memory_read(0x1234, 8, io::Error::from_raw_os_error(libc::EPERM));
        let policy = SubprocessProfilerPolicy {
            pid: 42,
            enabled: true,
        };
        assert!(!policy.should_ignore_attach_error_with(&err, |_pid| true));
    }
}
