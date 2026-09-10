//! Subprocess discovery and readiness policy shared by CLI orchestration.

use std::time::{Duration, Instant};

const PYTHON_GRACE_WINDOW_MULTIPLIER: u32 = 3;
pub(crate) const PYTHON_GRACE_WINDOW_FLOOR: Duration = Duration::from_millis(1_500);
pub(crate) const SUBPROCESS_EXIT_TARGET_GONE: i32 = 40;
pub(crate) const SUBPROCESS_EXIT_ATTACH_FAILED: i32 = 42;

#[derive(Default)]
/// Final counts from recursive subprocess profiling.
pub(crate) struct SubprocessSummary {
    pub(crate) discovered: usize,
    pub(crate) exited_before_attach: usize,
    pub(crate) never_became_python: usize,
    pub(crate) failed_to_attach: usize,
}

impl SubprocessSummary {
    pub(crate) fn attached(&self) -> usize {
        self.discovered.saturating_sub(
            self.exited_before_attach + self.never_became_python + self.failed_to_attach,
        )
    }
}

#[derive(Default)]
/// Processes removed from the Python-readiness queue during one poll.
pub(crate) struct PendingPythonPollOutcome {
    pub(crate) ready: Vec<i32>,
    pub(crate) disappeared: Vec<i32>,
    pub(crate) timed_out: Vec<i32>,
}

/// Direct child waiting to expose a Python runtime.
struct PendingPythonSubprocess {
    pid: i32,
    first_seen_at: Instant,
}

#[derive(Default)]
/// Deduplicated direct children still inside their Python readiness window.
pub(crate) struct PendingPythonSubprocesses {
    subprocesses: Vec<PendingPythonSubprocess>,
}

impl PendingPythonSubprocesses {
    pub(crate) fn observe(&mut self, pid: i32, now: Instant) {
        if self.subprocesses.iter().any(|pending| pending.pid == pid) {
            return;
        }
        self.subprocesses.push(PendingPythonSubprocess {
            pid,
            first_seen_at: now,
        });
    }

    /// Remove and classify ready, gone, and expired children.
    ///
    /// Probe failures leave a child pending until its grace period expires.
    pub(crate) fn take_ready(
        &mut self,
        now: Instant,
        grace_timeout: Duration,
        mut process_liveness: impl FnMut(
            i32,
        ) -> chronon_process::Result<
            chronon_process::state::ProcessLiveness,
        >,
        mut is_python_process: impl FnMut(i32) -> chronon_python_engine::Result<bool>,
    ) -> PendingPythonPollOutcome {
        let mut outcome = PendingPythonPollOutcome::default();
        self.subprocesses.retain(|pending| {
            match process_liveness(pending.pid) {
                Ok(chronon_process::state::ProcessLiveness::Gone) => {
                    tracing::debug!(
                        target: "chronon::subprocess",
                        child_pid = pending.pid,
                        "dropping disappeared subprocess before Python readiness"
                    );
                    outcome.disappeared.push(pending.pid);
                    return false;
                }
                Ok(chronon_process::state::ProcessLiveness::Alive) => {}
                Err(error) => {
                    tracing::warn!(
                        target: "chronon::subprocess",
                        child_pid = pending.pid,
                        %error,
                        "could not determine subprocess liveness"
                    );
                }
            }

            match is_python_process(pending.pid) {
                Ok(true) => {
                    tracing::debug!(
                        target: "chronon::subprocess",
                        child_pid = pending.pid,
                        elapsed_ms = now.saturating_duration_since(pending.first_seen_at).as_millis(),
                        "subprocess became Python within grace window"
                    );
                    outcome.ready.push(pending.pid);
                    return false;
                }
                Err(error) => {
                    tracing::warn!(
                        target: "chronon::subprocess",
                        child_pid = pending.pid,
                        error = %error,
                        "could not probe subprocess for Python readiness"
                    );
                }
                Ok(false) => {}
            }

            if now.saturating_duration_since(pending.first_seen_at) >= grace_timeout {
                tracing::debug!(
                    target: "chronon::subprocess",
                    child_pid = pending.pid,
                    grace_ms = grace_timeout.as_millis(),
                    "skipping subprocess that never became Python within grace window"
                );
                outcome.timed_out.push(pending.pid);
                return false;
            }
            true
        });
        outcome
    }

    pub(crate) fn len(&self) -> usize {
        self.subprocesses.len()
    }
}

/// Give a new child three startup timeouts, with a 1.5 second minimum.
pub(crate) fn python_readiness_grace_window(startup_timeout: Duration) -> Duration {
    startup_timeout
        .saturating_mul(PYTHON_GRACE_WINDOW_MULTIPLIER)
        .max(PYTHON_GRACE_WINDOW_FLOOR)
}
