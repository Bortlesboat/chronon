//! Configuration types and data structures for spawn-startup probing.
//!
//! [`StartupProbeContext`] captures the configuration the probe loop needs to
//! create unwinders. [`StartupTarget`] is what a successful probe returns.

use std::time::Duration;

use chronon::{ProfilingMode, UnwinderConfig};
use chronon_python_engine::startup::ExecutableKind;
use chronon_suspend::ProcessExit;

use crate::profiler::unwinder::AnyUnwinder;

use super::error::StartupError;
use crate::profiler::StackMode;

/// Convenience alias for startup-probing operations.
pub(super) type StartupResult<T> = Result<T, StartupError>;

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
#[derive(Debug, Clone, Copy, PartialEq)]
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
    pub(crate) executable: &'a str,
    pub(crate) launch_kind: ExecutableKind,
    pub(crate) mode: ProfilingMode,
    pub(crate) stack_mode: StackMode,
    unwinder_config: UnwinderConfig,
    startup_timeout: Duration,
    forked_child_policy: ForkedChildPolicy,
}

#[derive(Clone, Copy)]
pub(crate) struct StartupCapture {
    pub(crate) mode: ProfilingMode,
    pub(crate) stack_mode: StackMode,
}

impl<'a> StartupProbeContext<'a> {
    /// Build a context from the spawn request parameters.
    pub(crate) fn new(
        executable: &'a str,
        launch_kind: ExecutableKind,
        capture: StartupCapture,
        unwinder_config: UnwinderConfig,
        startup_timeout: Duration,
        forked_child_policy: ForkedChildPolicy,
    ) -> Self {
        Self {
            executable,
            launch_kind,
            mode: capture.mode,
            stack_mode: capture.stack_mode,
            unwinder_config,
            startup_timeout,
            forked_child_policy,
        }
    }
    pub(crate) fn startup_timeout(self) -> Duration {
        self.startup_timeout
    }

    pub(super) fn forked_child_policy(self) -> ForkedChildPolicy {
        self.forked_child_policy
    }

    pub(super) fn attach_options(self) -> chronon_process::ProcessAttachOptions {
        self.unwinder_config.attach
    }

    pub(super) fn unwinder_config(self) -> UnwinderConfig {
        self.unwinder_config
    }
}
