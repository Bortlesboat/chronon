//! Configuration types and data structures for spawn-startup probing.
//!
//! [`StartupProbeContext`] captures everything the probe loop needs to
//! create unwinders and decide on fallback behavior. [`StartupTarget`] is
//! what a successful probe returns.

use std::sync::Arc;
use std::time::{Duration, Instant};

use chronon::error_messages::program_display_name;
use chronon::UnwinderConfig;
use chronon_process::startup::ExecutableKind;
use chronon_suspend::ProcessExit;

use crate::cli::output::{
    detected_unsupported_python_runtime, unsupported_python_runtime_message,
    version_is_definitively_unsupported,
};
use crate::cli::unwinder::AnyUnwinder;
use chronon_python_engine::runtime::detect_python_version_from_executable;

use super::discovery::classify_process_executable;
use super::error::StartupError;
use super::RunOptions;

const FIX_RETRY_PYTHON_OR_NATIVE: &str = "Retry with a Python process that stays alive long enough to sample, or use `--mode wall` / `--mode cpu` with `--native` for non-Python targets.";
const FIX_USE_NATIVE_MODE: &str =
    "Use `--mode wall` or `--mode cpu` with `--native`, or point Chronon at a Python process.";
/// Give the initial traced startup stop its own minimum budget.
///
/// The first `PTRACE_TRACEME` / `PT_TRACE_ME` stop is an OS-level spawn
/// handshake, not the Python-readiness probe itself. If we charge both phases
/// against the same tiny default budget, direct spawned binaries can time out
/// before startup probing even begins.
const MIN_INITIAL_ATTACH_TIMEOUT: Duration = Duration::from_secs(2);

/// Convenience alias for startup-probing operations.
pub(super) type StartupResult<T> = Result<T, StartupError>;

pub(super) enum StartupProbeFailure {
    Unwinder(Arc<chronon::Error>),
    RuntimeNotReady,
}

impl StartupProbeFailure {
    fn message(&self) -> String {
        match self {
            Self::Unwinder(error) => error.to_string(),
            Self::RuntimeNotReady => "detected loaded libpython, but Python unwinder initialization did not succeed before startup timeout".to_string(),
        }
    }
}

pub(crate) struct StartupTarget {
    pub(crate) pid: i32,
    pub(crate) unwinder: AnyUnwinder,
    /// Exit status consumed by traced-startup cleanup, if any.
    pub(crate) recorded_startup_exit: Option<ProcessExit>,
}

impl StartupTarget {
    pub(crate) fn new(pid: i32, unwinder: AnyUnwinder) -> Self {
        Self {
            pid,
            unwinder,
            recorded_startup_exit: None,
        }
    }
}

/// Whether to follow into a forked Python child of a non-Python wrapper.
///
/// Chronon supports the obvious case only: the wrapper has exactly one Python
/// child. Multi-child wrappers error out (see `multiple_python_children_error`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ForkedChildPolicy {
    Ignore,
    Follow,
}

impl ForkedChildPolicy {
    pub(crate) fn for_launch_kind(launch_kind: ExecutableKind) -> Self {
        if matches!(launch_kind, ExecutableKind::PythonBinary) {
            Self::Ignore
        } else {
            Self::Follow
        }
    }
}

/// Configuration snapshot passed into the startup probe loop.
///
/// Captures everything the loop needs to create unwinders and decide on
/// fallback behavior, without holding mutable references to the child.
#[derive(Clone, Copy)]
pub(crate) struct StartupProbeContext<'a> {
    pub(super) executable: &'a str,
    pub(super) launch_kind: ExecutableKind,
    pub(super) direct_binary_launch: bool,
    pub(super) opts: &'a RunOptions,
    unwinder_config: UnwinderConfig,
    startup_timeout: Duration,
    forked_child_policy: ForkedChildPolicy,
}

impl<'a> StartupProbeContext<'a> {
    /// Build a context from the spawn request parameters.
    pub(crate) fn new(
        executable: &'a str,
        launch_kind: ExecutableKind,
        direct_binary_launch: bool,
        opts: &'a RunOptions,
        unwinder_config: UnwinderConfig,
        startup_timeout: Duration,
        forked_child_policy: ForkedChildPolicy,
    ) -> Self {
        Self {
            executable,
            launch_kind,
            direct_binary_launch,
            opts,
            unwinder_config,
            startup_timeout,
            forked_child_policy,
        }
    }
    pub(super) fn startup_timeout(self) -> Duration {
        self.startup_timeout
    }

    pub(super) fn forked_child_policy(self) -> ForkedChildPolicy {
        self.forked_child_policy
    }

    pub(super) fn initial_attach_timeout(self) -> Duration {
        self.startup_timeout().max(MIN_INITIAL_ATTACH_TIMEOUT)
    }

    /// Attempt to create a Python-aware unwinder for `pid`.
    ///
    /// # Errors
    ///
    /// Returns an error if the process is not Python or the runtime is not
    /// yet initialized.
    pub(super) fn create_unwinder(self, pid: i32) -> chronon::Result<AnyUnwinder> {
        AnyUnwinder::create(pid, self.unwinder_config)
    }

    fn effective_executable_kind(self, pid: i32) -> StartupResult<ExecutableKind> {
        let kind = classify_process_executable(pid)
            .map_err(|source| StartupError::Classification { pid, source })?;
        Ok(match kind {
            ExecutableKind::Unknown if self.direct_binary_launch => self.launch_kind,
            kind => kind,
        })
    }

    pub(super) fn recover_initial_attach_timeout(
        self,
        pid: i32,
    ) -> Option<StartupResult<AnyUnwinder>> {
        if !self.direct_binary_launch {
            return None;
        }
        let executable_kind = match classify_process_executable(pid) {
            Err(source) => return Some(Err(StartupError::Classification { pid, source })),
            Ok(ExecutableKind::Unknown) => self.launch_kind,
            Ok(kind) => kind,
        };
        matches!(executable_kind, ExecutableKind::NativeBinary)
            .then(|| self.fallback_with_kind(pid, executable_kind, None))
    }

    /// Return an error explaining why the target cannot be profiled with the
    /// requested mode.
    ///
    /// # Errors
    ///
    /// Returns a [`StartupError`] if the profiling mode requires Python but
    /// the target never becomes Python-ready within the startup window.
    pub(super) fn fallback(
        self,
        pid: i32,
        last_python_err: Option<StartupProbeFailure>,
    ) -> StartupResult<AnyUnwinder> {
        let executable_kind = self.effective_executable_kind(pid)?;
        self.fallback_with_kind(pid, executable_kind, last_python_err)
    }

    pub(super) fn fallback_with_kind(
        self,
        pid: i32,
        executable_kind: ExecutableKind,
        last_python_err: Option<StartupProbeFailure>,
    ) -> StartupResult<AnyUnwinder> {
        if let Some(err) = last_python_err.as_ref().filter(|err| {
            matches!(err, StartupProbeFailure::Unwinder(error) if error.is_permission_denied())
        })
        {
            let detail = err.message();
            return Err(StartupError::permission_denied(
                "Chronon did not have permission to inspect the target process.",
                detail,
            ));
        }
        let last_python_err = last_python_err.as_ref().map(StartupProbeFailure::message);
        let last_python_err = last_python_err.as_deref();
        // Probe once and reuse across all branches. Permission failures seen
        // during startup probing must win over follow-up runtime checks.
        let unsupported = detected_unsupported_python_runtime(pid);

        if self.opts.capture.mode().requires_python() {
            if let Some(message) = unsupported {
                return Err(StartupError::unsupported_python(message));
            }
            return Err(match executable_kind {
                ExecutableKind::PythonBinary | ExecutableKind::Unknown => {
                    let summary = format!(
                        "The target process never became the Python runtime required by `--mode {}`.",
                        self.opts.capture.mode().name()
                    );
                    let detail = match last_python_err {
                        Some(e) => format!(
                            "Chronon observed `{}`, but startup probing never found a Python runtime suitable for `--mode {}`. {e}",
                            self.executable,
                            self.opts.capture.mode().name(),
                        ),
                        None => format!(
                            "Chronon observed `{}`, but startup probing never found a Python runtime suitable for `--mode {}`.",
                            self.executable,
                            self.opts.capture.mode().name()
                        ),
                    };
                    StartupError::direct(summary, detail, FIX_RETRY_PYTHON_OR_NATIVE)
                }
                ExecutableKind::NativeBinary => {
                    let detail = match last_python_err {
                        Some(e) => format!(
                            "`{}` did not expose a Python runtime for `--mode {}`. {e}",
                            self.executable,
                            self.opts.capture.mode().name(),
                        ),
                        None => format!(
                            "`{}` is a native executable, not a Python process, so `--mode {}` cannot work.",
                            self.executable,
                            self.opts.capture.mode().name(),
                        ),
                    };
                    StartupError::direct(
                        format!(
                            "The target process is not a Python process, so `--mode {}` cannot work.",
                            self.opts.capture.mode().name()
                        ),
                        detail,
                        FIX_USE_NATIVE_MODE,
                    )
                }
            });
        }
        if !self.opts.capture.native() {
            if let Some(message) = unsupported {
                return Err(StartupError::unsupported_python(message));
            }
            return Err(match executable_kind {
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
            });
        }
        if let Some(message) = unsupported {
            return Err(StartupError::unsupported_python(message));
        }

        let program = program_display_name(self.executable);
        Err(match executable_kind {
            ExecutableKind::PythonBinary => {
                let mut detail = format!(
                    "`{program}` looked like Python, but it never exposed the runtime data Chronon needs before the {} ms startup timeout expired.",
                    self.startup_timeout().as_millis()
                );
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
            ExecutableKind::NativeBinary => StartupError::direct(
                format!("`--native` requires a Python process, but `{program}` is native-only."),
                format!(
                    "During Chronon's {} ms startup probe, `{program}` never loaded a Python runtime. If you want native-only profiling, use `--native-only` explicitly.",
                    self.startup_timeout().as_millis()
                ),
                "Use `--native-only` for native binaries, or point Chronon at a Python process for hybrid profiling.",
            ),
            ExecutableKind::Unknown => {
                let mut detail = format!(
                    "Chronon could not confirm a Python runtime for `{}` before the {} ms startup timeout expired.",
                    self.executable,
                    self.startup_timeout().as_millis()
                );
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
        })
    }
}

/// Tracks the absolute deadline for startup probing.
pub(super) struct StartupProbeDeadline {
    pub(super) deadline: Instant,
}

impl StartupProbeDeadline {
    /// Create deadlines from an explicit timeout duration.
    #[cfg(test)]
    pub(super) fn new(timeout: Duration) -> Self {
        Self {
            deadline: Instant::now() + timeout,
        }
    }
    /// Create deadlines from a pre-computed absolute deadline.
    pub(super) fn from_deadline(deadline: Instant) -> Self {
        Self { deadline }
    }
    /// Return `true` if the deadline has passed.
    pub(super) fn is_expired(&self) -> bool {
        Instant::now() >= self.deadline
    }
}

pub(super) fn detect_unsupported_python_runtime_from_executable(
    executable: &str,
) -> Option<crate::cli::output::UnsupportedPythonRuntimeMessage> {
    let version = detect_python_version_from_executable(executable)?;
    // Executable-only version probing cannot distinguish Chronon's patched 3.12
    // runtime from upstream 3.12, so only emit the fast-exit unsupported hint
    // when the version alone is enough to prove incompatibility.
    if !version_is_definitively_unsupported(&version) {
        return None;
    }
    Some(unsupported_python_runtime_message(&version))
}
