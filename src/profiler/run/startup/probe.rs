//! Core startup probe loop and the helpers it composes.
//!
//! The loop runs after we spawn a target process, before steady-state sampling
//! starts. The goal is to decide "is Python unwindable yet?" quickly and
//! reliably, then hand off to the normal sampling path.

use std::time::{Duration, Instant};

use chronon::{Error as ChrononError, ProfilingMode};
use chronon_process::state::{process_liveness, ProcessLiveness};
use chronon_process::Pid;
use chronon_python_engine::startup::ExecutableKind;

use crate::profiler::unwinder::AnyUnwinder;
use crate::profiler::StackMode;

use super::super::lifecycle::should_run_periodic_probe;
use super::discovery::{
    classify_process_executable, detected_unsupported_python_runtime, program_display_name,
    python_child_pids,
};
use super::error::{multiple_python_children_error, StartupError};
use super::types::{ForkedChildPolicy, StartupProbeContext, StartupResult, StartupTarget};

/// Interval between unwinder-creation attempts during startup probing.
const STARTUP_PROBE_RETRY_INTERVAL: Duration = Duration::from_millis(1);
const CHILD_PROBE_INTERVAL: Duration = Duration::from_millis(10);

const FIX_RETRY_PYTHON_OR_NATIVE: &str = "Retry with a Python process that stays alive long enough to sample, or use `--mode wall` / `--mode cpu` with `--native` for non-Python targets.";
const FIX_USE_NATIVE_MODE: &str =
    "Use `--mode wall` or `--mode cpu` with `--native`, or point Chronon at a Python process.";

impl<'a> StartupProbeContext<'a> {
    /// Attempt to create a Python-aware unwinder for `pid`.
    ///
    /// # Errors
    ///
    /// Returns an error if the process is not Python or the runtime is not
    /// yet initialized.
    pub(super) fn create_unwinder(self, pid: i32) -> chronon::Result<AnyUnwinder> {
        AnyUnwinder::create_deferred(pid, self.unwinder_config())
    }

    fn effective_executable_kind(self, pid: i32) -> StartupResult<ExecutableKind> {
        classify_process_executable(pid)
            .map_err(|source| StartupError::Classification { pid, source })
    }

    /// Return an error explaining why the target cannot be profiled with the
    /// requested mode.
    pub(super) fn timeout_diagnostic(
        self,
        pid: i32,
        last_python_err: Option<ChrononError>,
    ) -> StartupError {
        match self.effective_executable_kind(pid) {
            Ok(executable_kind) => {
                self.timeout_diagnostic_with_kind(pid, executable_kind, last_python_err)
            }
            Err(error) => error,
        }
    }

    pub(super) fn timeout_diagnostic_with_kind(
        self,
        pid: i32,
        executable_kind: ExecutableKind,
        last_python_err: Option<ChrononError>,
    ) -> StartupError {
        if let Some(err) = last_python_err
            .as_ref()
            .filter(|err| err.is_permission_denied())
        {
            let detail = err.to_string();
            return StartupError::permission_denied(
                "Chronon did not have permission to inspect the target process.",
                detail,
            );
        }
        let last_python_err = last_python_err.as_ref().map(ToString::to_string);
        let last_python_err = last_python_err.as_deref();
        if let Some(message) = detected_unsupported_python_runtime(pid) {
            return StartupError::unsupported_python(message);
        }

        if mode_requires_python(self.mode) {
            return match executable_kind {
                ExecutableKind::PythonBinary | ExecutableKind::Unknown => {
                    let summary = format!(
                        "The target process never became the Python runtime required by `--mode {}`.",
                        mode_name(self.mode)
                    );
                    let detail = match last_python_err {
                        Some(e) => format!(
                            "Chronon observed `{}`, but startup probing never found a Python runtime suitable for `--mode {}`. {e}",
                            self.executable,
                            mode_name(self.mode),
                        ),
                        None => format!(
                            "Chronon observed `{}`, but startup probing never found a Python runtime suitable for `--mode {}`.",
                            self.executable,
                            mode_name(self.mode)
                        ),
                    };
                    StartupError::direct(summary, detail, FIX_RETRY_PYTHON_OR_NATIVE)
                }
                ExecutableKind::NativeBinary => {
                    let detail = match last_python_err {
                        Some(e) => format!(
                            "`{}` did not expose a Python runtime for `--mode {}`. {e}",
                            self.executable,
                            mode_name(self.mode),
                        ),
                        None => format!(
                            "`{}` is a native executable, not a Python process, so `--mode {}` cannot work.",
                            self.executable,
                            mode_name(self.mode),
                        ),
                    };
                    StartupError::direct(
                        format!(
                            "The target process is not a Python process, so `--mode {}` cannot work.",
                            mode_name(self.mode)
                        ),
                        detail,
                        FIX_USE_NATIVE_MODE,
                    )
                }
            };
        }
        if self.stack_mode != StackMode::Hybrid {
            return match executable_kind {
                ExecutableKind::PythonBinary => StartupError::direct(
                    "The target process did not expose a supported Python runtime.",
                    format!(
                        "`{}` never exposed the Python runtime debug offsets Chronon needs for Python stack collection.",
                        self.executable
                    ),
                    "If the command is really non-Python, retry with `--native` or `--native-only`. If it is Python, use a supported runtime or attach to a longer-lived target with `--pid`.",
                ),
                ExecutableKind::NativeBinary => {
                    let program = program_display_name(self.executable);
                    StartupError::direct(
                        format!("The target process `{program}` is not a Python interpreter."),
                        format!(
                            "During Chronon's {} ms startup probe, `{program}` never loaded a Python runtime. It stayed a native process, so there were no Python frames to inspect.",
                            self.startup_timeout().as_millis(),
                        ),
                        "Retry with `--native` to collect native stacks too, or `--native-only` to skip Python detection entirely.",
                    )
                }
                ExecutableKind::Unknown => StartupError::direct(
                    "The target process did not expose a Python runtime.",
                    format!(
                        "Chronon could not confirm a Python runtime for `{}` before startup probing ended.",
                        self.executable
                    ),
                    "Retry with `--native` or `--native-only` if the command is not Python. If it is Python, use a supported runtime or attach to a longer-lived target with `--pid`.",
                ),
            };
        }
        let program = program_display_name(self.executable);
        let mut detail = match executable_kind {
            ExecutableKind::PythonBinary => format!(
                "`{program}` looked like Python, but it never exposed the runtime data Chronon needs before the {} ms startup timeout expired.",
                self.startup_timeout().as_millis()
            ),
            ExecutableKind::NativeBinary => {
                return StartupError::direct(
                    format!("`--native` requires a Python process, but `{program}` is native-only."),
                    format!(
                        "During Chronon's {} ms startup probe, `{program}` never loaded a Python runtime. If you want native-only profiling, use `--native-only` explicitly.",
                        self.startup_timeout().as_millis()
                    ),
                    "Use `--native-only` for native binaries, or point Chronon at a Python process for hybrid profiling.",
                );
            }
            ExecutableKind::Unknown => format!(
                "Chronon could not confirm a Python runtime for `{}` before the {} ms startup timeout expired.",
                self.executable,
                self.startup_timeout().as_millis()
            ),
        };
        if let Some(err) = last_python_err {
            detail.push(' ');
            detail.push_str(err);
        }
        StartupError::direct(
            "The target never became ready for `--native` hybrid profiling.",
            detail,
            "Retry with a Python process that stays alive long enough to expose its runtime, or use `--native-only` if you only need native stacks.",
        )
    }
}

pub(crate) const fn mode_name(mode: ProfilingMode) -> &'static str {
    match mode {
        ProfilingMode::Wall => "wall",
        ProfilingMode::Cpu => "cpu",
        ProfilingMode::Gil => "gil",
        ProfilingMode::All => "all",
        ProfilingMode::Exception => "exception",
    }
}

pub(crate) const fn mode_requires_python(mode: ProfilingMode) -> bool {
    matches!(mode, ProfilingMode::Gil | ProfilingMode::Exception)
}

fn record_probe_error(
    last_error: &mut Option<ChrononError>,
    error: ChrononError,
) -> StartupResult<()> {
    if let Some((major, minor)) = error.unsupported_python_version() {
        return Err(StartupError::direct(
            format!("Chronon doesn't support CPython {major}.{minor}."),
            format!("The target exposed an unsupported CPython {major}.{minor} runtime layout."),
            "Use a supported CPython version, or use `--native-only` if you only need native stacks.",
        ));
    }
    if !last_error
        .as_ref()
        .is_some_and(ChrononError::is_permission_denied)
    {
        *last_error = Some(error);
    }
    Ok(())
}

/// Poll runtime readiness and an optional wrapper child until the deadline.
pub(super) fn run_startup_loop(
    pid: i32,
    context: StartupProbeContext<'_>,
    mut check_alive: impl FnMut() -> StartupResult<()>,
) -> StartupResult<StartupTarget> {
    let deadline = Instant::now() + context.startup_timeout();
    let mut last_error = None;
    let mut last_child_probe = None;
    let mut diagnostic_pid = pid;

    while Instant::now() < deadline {
        check_alive()?;
        match context.create_unwinder(pid) {
            Ok(unwinder) => return Ok(StartupTarget::new(pid, unwinder)),
            Err(error) => {
                tracing::trace!(pid, %error, "waiting for Python runtime");
                record_probe_error(&mut last_error, error)?;
            }
        }

        if context.forked_child_policy() == ForkedChildPolicy::Follow
            && should_run_periodic_probe(&mut last_child_probe, CHILD_PROBE_INTERVAL)
        {
            let candidates = python_child_pids(pid, context.attach_options())?;
            match candidates.as_slice() {
                [] => diagnostic_pid = pid,
                &[child_pid] => {
                    // A timeout should describe the wrapper's sole Python child.
                    // Ignore an attach error if that child exited during the probe.
                    diagnostic_pid = child_pid;
                    match context.create_unwinder(child_pid) {
                        Ok(unwinder) => return Ok(StartupTarget::new(child_pid, unwinder)),
                        Err(error) => {
                            if !matches!(
                                process_liveness(Pid::from_raw(child_pid)),
                                Ok(ProcessLiveness::Gone)
                            ) {
                                record_probe_error(&mut last_error, error)?;
                            }
                        }
                    }
                }
                _ => return Err(multiple_python_children_error(context, &candidates)),
            }
        }
        std::thread::sleep(
            STARTUP_PROBE_RETRY_INTERVAL.min(deadline.saturating_duration_since(Instant::now())),
        );
    }

    check_alive()?;
    Err(context.timeout_diagnostic(diagnostic_pid, last_error))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use chronon_python_engine::startup::ExecutableKind;
    use chronon_suspend::ProcessExit;

    use super::super::error::StartupError;
    use super::super::types::{ForkedChildPolicy, StartupCapture, StartupProbeContext};

    #[test]
    fn non_python_native_request_requires_native_only() {
        let capture = StartupCapture {
            mode: chronon::ProfilingMode::Wall,
            stack_mode: crate::profiler::StackMode::Hybrid,
        };
        let context = StartupProbeContext::new(
            "/usr/bin/sleep",
            capture,
            chronon::UnwinderConfig::default(),
            Duration::from_millis(500),
            ForkedChildPolicy::Ignore,
        );

        let err = context.timeout_diagnostic_with_kind(42, ExecutableKind::NativeBinary, None);

        let StartupError::Direct {
            summary,
            detail,
            fix,
        } = err
        else {
            panic!("expected direct startup diagnostic");
        };

        assert!(summary.contains("`--native` requires a Python process"));
        assert!(detail.contains("never loaded a Python runtime"));
        assert!(fix.contains("--native-only"));
    }

    fn assert_permission_fallback(capture: StartupCapture, mode: &str) {
        let context = StartupProbeContext::new(
            "/usr/bin/python3",
            capture,
            chronon::UnwinderConfig::default(),
            Duration::from_millis(500),
            ForkedChildPolicy::Ignore,
        );

        let err = context.timeout_diagnostic_with_kind(
            -1,
            ExecutableKind::PythonBinary,
            Some(chronon_process::Error::permission_denied("task_for_pid failed").into()),
        );

        let rendered = err
            .into_diagnostic("chronon top -- python3", "/usr/bin/python3")
            .render();
        assert!(
            rendered.contains("permission") || rendered.contains("Permission"),
            "{mode} diagnostic should mention permission: {rendered}"
        );
        assert!(
            rendered.contains("sudo") || rendered.contains("elevated privileges"),
            "{mode} diagnostic should include permission guidance: {rendered}"
        );
        assert!(
            !rendered.contains("did not expose a supported Python runtime"),
            "{mode} diagnostic must not pretend permission denied is missing Python runtime: {rendered}"
        );
        assert!(
            !rendered.contains("never exposed the Python runtime debug offsets"),
            "{mode} diagnostic must not pretend permission denied is missing debug offsets: {rendered}"
        );
    }

    #[test]
    fn python_startup_permission_denied_stays_permission_denied() {
        assert_permission_fallback(
            StartupCapture {
                mode: chronon::ProfilingMode::Wall,
                stack_mode: crate::profiler::StackMode::Python,
            },
            "python",
        );
    }

    #[test]
    fn native_startup_permission_denied_stays_permission_denied() {
        assert_permission_fallback(
            StartupCapture {
                mode: chronon::ProfilingMode::Wall,
                stack_mode: crate::profiler::StackMode::Hybrid,
            },
            "native",
        );
    }

    #[test]
    fn success_exit_produces_fast_finish_diagnostic() {
        let rendered = StartupError::process_gone(ProcessExit::Exited(0))
            .into_diagnostic("python -m test test_tokenize", "python")
            .render();

        assert!(rendered.contains("finished before Chronon could collect its first sample"));
        assert!(rendered.contains("exited successfully"));
    }
}
