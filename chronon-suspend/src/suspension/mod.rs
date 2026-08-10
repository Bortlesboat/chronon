//! Thread suspension for stack sampling.
//!
//! Per-thread suspension with RAII guards for minimal-perturbation stack capture.
//! Both Linux (ptrace seize-once) and macOS (Mach APIs) export a `ProcessController`
//! with a similar core interface and platform-specific diagnostics.

use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_CONTROLLER_ID: AtomicU64 = AtomicU64::new(1);

fn next_controller_id() -> u64 {
    match NEXT_CONTROLLER_ID
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
    {
        Ok(id) => id,
        Err(_) => std::process::abort(),
    }
}

#[cfg(target_os = "linux")]
/// Linux suspension uses the kernel's native thread identifier.
pub type ThreadId = chronon_process::NativeThreadId;

#[cfg(target_os = "macos")]
/// macOS suspension uses a Mach thread port name, not Darwin's native thread ID.
pub type ThreadId = u32;

#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "linux")]
pub use linux::{reap_process, DeferredThreadStop, ProcessController, ReapProcessOutcome};

#[cfg(target_os = "macos")]
pub use macos::ProcessController;

/// Why a thread stopped internally.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy)]
enum StopReason {
    /// Thread was interrupted by the profiler (e.g., `PTRACE_INTERRUPT` or `thread_suspend`).
    Interrupted,
    /// Thread received a trap.
    Trap,
    /// Linux: Thread is in a group-stop state (requires `PTRACE_LISTEN` to resume).
    GroupStop,
    /// Thread received a signal.
    Signal(nix::sys::signal::Signal),
}

/// Evidence that a specific stop operation completed for a thread.
///
/// The controller assigns a fresh generation to every new stop, even if the OS
/// reuses a thread ID, so callers cannot safely reuse stale stop tokens.
#[derive(Debug, Clone, Copy)]
pub struct ThreadStopped {
    tid: ThreadId,
    generation: u64,
    controller_id: u64,
    interrupt_stop: bool,
}

/// A stopped thread that is resumed automatically when the guard is dropped.
///
/// Call [`StoppedThread::resume`] when resume failures must be handled by the
/// caller. Dropping the guard performs a best-effort resume and logs failures.
#[must_use = "dropping the guard immediately resumes the thread"]
pub struct StoppedThread<'controller> {
    controller: &'controller mut crate::ProcessController,
    token: Option<ThreadStopped>,
    resume_signal: Option<nix::sys::signal::Signal>,
}

impl crate::ProcessController {
    /// Wrap an existing stop token in the same auto-resume guard used by
    /// [`Self::stop_thread_scoped`].
    pub fn guard_stopped_thread(&mut self, token: ThreadStopped) -> StoppedThread<'_> {
        StoppedThread {
            controller: self,
            token: Some(token),
            resume_signal: None,
        }
    }

    /// Stop a thread and return a guard that resumes it on drop.
    ///
    /// # Errors
    /// Returns an error if the thread cannot be stopped.
    pub fn stop_thread_scoped(
        &mut self,
        tid: ThreadId,
    ) -> chronon_process::Result<StoppedThread<'_>> {
        let token = self.stop_thread(tid)?;
        Ok(self.guard_stopped_thread(token))
    }
}

impl StoppedThread<'_> {
    /// Whether this guard owns a completed `PTRACE_INTERRUPT` stop.
    #[must_use]
    pub fn is_interrupt_stop(&self) -> bool {
        self.token.is_some_and(ThreadStopped::is_interrupt_stop)
    }

    /// Resume the thread.
    ///
    /// # Errors
    /// Returns an error if the controller cannot resume the thread. The guard
    /// remains armed and makes a best-effort retry before returning the error.
    pub fn resume(
        mut self,
        signal: Option<nix::sys::signal::Signal>,
    ) -> chronon_process::Result<()> {
        let Some(token) = self.token else {
            return Err(chronon_process::Error::InvalidData(
                "stopped-thread guard has no stop token".to_string(),
            ));
        };
        self.resume_signal = signal;
        self.controller.continue_thread(token, signal)?;
        self.token = None;
        Ok(())
    }
}

impl Drop for StoppedThread<'_> {
    fn drop(&mut self) {
        let Some(token) = self.token.take() else {
            return;
        };
        if let Err(error) = self.controller.continue_thread(token, self.resume_signal) {
            tracing::warn!(
                target: "chronon::suspend::thread",
                tid = %token.tid(),
                error = %error,
                "failed to resume thread while dropping stop guard"
            );
        }
    }
}

impl ThreadStopped {
    #[cfg(any(test, target_os = "macos"))]
    fn new(tid: ThreadId, generation: u64, controller_id: u64) -> Self {
        Self {
            tid,
            generation,
            controller_id,
            interrupt_stop: true,
        }
    }

    #[cfg(target_os = "linux")]
    fn new_with_reason(
        tid: ThreadId,
        generation: u64,
        controller_id: u64,
        reason: StopReason,
    ) -> Self {
        Self {
            tid,
            generation,
            controller_id,
            interrupt_stop: matches!(reason, StopReason::Interrupted),
        }
    }

    /// Return the thread identity carried by this stop token.
    ///
    /// This value is only guaranteed to be meaningful to the matching
    /// `ProcessController` stop/resume path. On Linux it is the native thread
    /// id. On macOS it is the Mach `thread_act` port used to suspend and resume
    /// the thread.
    #[must_use]
    pub fn tid(self) -> ThreadId {
        self.tid
    }

    /// Identifier for this specific stop request.
    #[must_use]
    pub fn stop_id(self) -> u64 {
        self.generation
    }

    /// Whether this token proves a completed profiler-owned interrupt stop.
    #[must_use]
    pub fn is_interrupt_stop(self) -> bool {
        self.interrupt_stop
    }

    fn generation(self) -> u64 {
        self.generation
    }

    fn belongs_to(self, controller_id: u64) -> bool {
        self.controller_id == controller_id
    }
}

/// Non-authoritative liveness information from a process controller.
enum ControllerLivenessHint {
    /// The controller does not currently know that all tracked threads are gone.
    AliveOrUnknown,
    /// The controller currently tracks no threads.
    ///
    /// This only means all tracked threads are gone. It is not proof that the
    /// OS process itself has exited.
    TrackedThreadsGone,
}

/// Drain controller events and run two-tier exit confirmation (authoritative
/// watcher then process-liveness fallback) when all tracked threads are gone or
/// draining fails.
///
/// Returns `true` when the process is confirmed exited and the caller
/// should stop sampling.
pub fn drain_and_confirm_exit(
    controller: &mut crate::ProcessController,
    exit_watcher: &mut Option<chronon_process::state::ProcessExitWatcher>,
    pid: i32,
) -> bool {
    let drain_succeeded = match controller.drain_events() {
        Ok(_) => true,
        Err(error) => {
            tracing::trace!(
                target: "chronon::suspend::drain",
                pid,
                error = %error,
                "drain_events failed"
            );
            false
        }
    };

    if !needs_exit_confirmation(drain_succeeded, controller.liveness_hint()) {
        return false;
    }

    let confirmation_source = match chronon_process::state::confirm_exit_immediate(
        exit_watcher,
        chronon_process::Pid::from_raw(pid),
    ) {
        Ok(confirmation) => confirmation,
        Err(error) => {
            tracing::debug!(pid, error = %error, "process exit watcher failed");
            *exit_watcher = None;
            match chronon_process::state::process_liveness(chronon_process::Pid::from_raw(pid)) {
                Ok(chronon_process::state::ProcessLiveness::Gone) => {
                    Some("immediate process liveness fallback")
                }
                Ok(chronon_process::state::ProcessLiveness::Alive) => None,
                Err(error) => {
                    tracing::debug!(pid, error = %error, "process liveness check failed");
                    None
                }
            }
        }
    };
    if let Some(source) = confirmation_source {
        tracing::debug!(
            target: "chronon::session",
            pid,
            "controller state required exit confirmation and exit was confirmed via {}",
            source
        );
        true
    } else {
        tracing::trace!(
            target: "chronon::suspend::drain",
            pid,
            "controller state required exit confirmation but process still appears alive; continuing"
        );
        false
    }
}

fn needs_exit_confirmation(drain_succeeded: bool, liveness_hint: ControllerLivenessHint) -> bool {
    !drain_succeeded || matches!(liveness_hint, ControllerLivenessHint::TrackedThreadsGone)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drain_failure_requires_exit_confirmation_without_exhausting_threads() {
        assert!(needs_exit_confirmation(
            false,
            ControllerLivenessHint::AliveOrUnknown
        ));
        assert!(!needs_exit_confirmation(
            true,
            ControllerLivenessHint::AliveOrUnknown
        ));
        assert!(needs_exit_confirmation(
            true,
            ControllerLivenessHint::TrackedThreadsGone
        ));
    }
}
