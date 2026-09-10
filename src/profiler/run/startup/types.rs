//! Configuration types and data structures for spawn-startup probing.
//!
//! [`StartupProbeContext`] captures the configuration the probe loop needs to
//! create unwinders. [`StartupTarget`] is what a successful probe returns.

use std::time::Duration;

use chronon::{ProfilingMode, UnwinderConfig};
use chronon_python_engine::startup::ExecutableKind;

use crate::profiler::unwinder::AnyUnwinder;

use super::error::StartupError;
use crate::profiler::StackMode;

/// Convenience alias for startup-probing operations.
pub(super) type StartupResult<T> = Result<T, StartupError>;

/// Uninitialized unwinder for the process selected by startup polling.
pub(crate) struct StartupTarget {
    pub(crate) pid: i32,
    pub(crate) unwinder: AnyUnwinder,
}

impl StartupTarget {
    pub(crate) fn new(pid: i32, unwinder: AnyUnwinder) -> Self {
        Self { pid, unwinder }
    }
}

/// Whether to follow into a forked Python child of a non-Python wrapper.
///
/// Select a single observed Python child; multiple current candidates are ambiguous.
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
    pub(crate) mode: ProfilingMode,
    pub(crate) stack_mode: StackMode,
    unwinder_config: UnwinderConfig,
    startup_timeout: Duration,
    forked_child_policy: ForkedChildPolicy,
}

#[derive(Clone, Copy)]
/// Profiling and stack modes needed during startup discovery.
pub(crate) struct StartupCapture {
    pub(crate) mode: ProfilingMode,
    pub(crate) stack_mode: StackMode,
}

impl<'a> StartupProbeContext<'a> {
    /// Build a context from the spawn request parameters.
    pub(crate) fn new(
        executable: &'a str,
        capture: StartupCapture,
        unwinder_config: UnwinderConfig,
        startup_timeout: Duration,
        forked_child_policy: ForkedChildPolicy,
    ) -> Self {
        Self {
            executable,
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
