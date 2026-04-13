//! Thread suspension for stack sampling.
//!
//! Per-thread suspension with RAII guards for minimal-perturbation stack capture.
//! Both Linux (ptrace seize-once) and macOS (Mach APIs) export a `ProcessController`
//! with the same public interface.

use std::sync::{Arc, Mutex};
use std::time::Instant;

#[cfg(target_os = "linux")]
pub type ThreadId = i32;

#[cfg(target_os = "macos")]
pub type ThreadId = u32;

#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(target_os = "linux")]
pub mod linux;

/// Why a thread stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// Thread was interrupted by the profiler (e.g., `PTRACE_INTERRUPT` or `thread_suspend`).
    Interrupted,
    /// Thread received a trap.
    Trap,
    /// Linux: Thread is in a group-stop state (requires `PTRACE_LISTEN` to resume).
    #[cfg(target_os = "linux")]
    GroupStop,
    /// macOS: Thread stopped due to a Mach exception.
    #[cfg(target_os = "macos")]
    MachException,
    /// Thread received a signal (Linux: `nix::sys::signal::Signal`, macOS: `i32`).
    #[cfg(target_os = "linux")]
    Signal(nix::sys::signal::Signal),
    /// Thread received a signal.
    #[cfg(target_os = "macos")]
    Signal(i32),
}

/// Evidence that a specific stop operation completed for a thread.
///
/// The generation changes on each successful stop so callers cannot safely
/// reuse stale stop tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThreadStopped {
    tid: ThreadId,
    generation: u64,
    reason: StopReason,
}

impl ThreadStopped {
    pub(crate) fn new(tid: ThreadId, generation: u64, reason: StopReason) -> Self {
        Self {
            tid,
            generation,
            reason,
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

    #[must_use]
    pub fn generation(self) -> u64 {
        self.generation
    }

    #[must_use]
    pub fn reason(self) -> StopReason {
        self.reason
    }
}

/// Evidence that a specific stopped thread has been resumed.
///
/// This token is intentionally unforgeable outside the crate and is used to
/// gate transitions from "captured while stopped" to "safe to unwind".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThreadResumed {
    tid: ThreadId,
    generation: u64,
}

impl ThreadResumed {
    pub(crate) fn new(tid: ThreadId, generation: u64) -> Self {
        Self { tid, generation }
    }

    #[must_use]
    pub fn tid(self) -> ThreadId {
        self.tid
    }

    #[must_use]
    pub fn generation(self) -> u64 {
        self.generation
    }
}

/// Non-authoritative liveness information from a process controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ControllerLivenessHint {
    /// The controller does not currently know that all tracked threads are gone.
    #[default]
    AliveOrUnknown,
    /// The controller currently tracks no threads.
    ///
    /// This only means all tracked threads are gone. It is not proof that the
    /// OS process itself has exited.
    TrackedThreadsGone,
}

/// Result of draining events from the process.
#[derive(Debug, Default)]
pub struct PollResult {
    /// Number of new threads discovered.
    pub new_threads: usize,
}

/// Summary of an explicit controller teardown.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DetachReport {
    /// Threads successfully detached via the platform detach API.
    pub detached_threads: usize,
    /// Threads that reached a terminal exit state and were reaped/removed.
    pub reaped_threads: usize,
}

/// A recorded event from the process controller, timestamped relative to
/// when event recording was enabled.
#[derive(Debug, Clone, PartialEq)]
pub struct ControllerEvent {
    pub elapsed: std::time::Duration,
    pub thread_id: Option<ThreadId>,
    pub kind: EventKind,
}

#[derive(Debug, Clone, PartialEq)]
pub enum EventKind {
    ThreadSeized,
    ThreadStopped {
        reason: StopReason,
    },
    ThreadResumed,
    ThreadCreated {
        parent_tid: Option<ThreadId>,
    },
    ThreadDetached,

    #[cfg(target_os = "linux")]
    GroupStopDetected,
    SignalReceived {
        signal: i32,
    },

    #[cfg(target_os = "macos")]
    ExceptionReceived,
    #[cfg(target_os = "macos")]
    ExceptionReplySent {
        handled: bool,
    },
}

/// Thread-safe event queue for recording controller events.
#[derive(Clone)]
pub struct EventQueue {
    events: Arc<Mutex<Vec<ControllerEvent>>>,
    start_time: Instant,
}

impl EventQueue {
    #[must_use]
    pub fn new() -> Self {
        Self {
            events: Arc::new(Mutex::new(Vec::new())),
            start_time: Instant::now(),
        }
    }

    pub fn record(&self, thread_id: Option<ThreadId>, kind: EventKind) {
        let event = ControllerEvent {
            elapsed: self.start_time.elapsed(),
            thread_id,
            kind,
        };
        if let Ok(mut events) = self.events.lock() {
            events.push(event);
        }
    }

    #[must_use]
    pub fn events(&self) -> Vec<ControllerEvent> {
        self.events.lock().map(|e| e.clone()).unwrap_or_default()
    }

    pub fn clear(&self) {
        if let Ok(mut events) = self.events.lock() {
            events.clear();
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.events.lock().map(|e| e.len()).unwrap_or(0)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[must_use]
    pub fn filter_by_kind(&self, kind_match: impl Fn(&EventKind) -> bool) -> Vec<ControllerEvent> {
        self.events()
            .into_iter()
            .filter(|e| kind_match(&e.kind))
            .collect()
    }

    #[must_use]
    pub fn count_by_kind(&self, kind_match: impl Fn(&EventKind) -> bool) -> usize {
        self.filter_by_kind(kind_match).len()
    }

    #[must_use]
    pub fn events_for_thread(&self, tid: ThreadId) -> Vec<ControllerEvent> {
        self.events()
            .into_iter()
            .filter(|e| e.thread_id == Some(tid))
            .collect()
    }

    #[must_use]
    pub fn has_event(&self, kind_match: impl Fn(&EventKind) -> bool) -> bool {
        self.count_by_kind(kind_match) > 0
    }
}

/// Drain controller events and, if all tracked threads are gone, run
/// two-tier exit confirmation (authoritative watcher then `process_exists`
/// fallback).
///
/// Returns `true` when the process is confirmed exited and the caller
/// should stop sampling.
pub fn drain_and_confirm_exit(
    controller: &mut crate::ProcessController,
    exit_watcher: &mut Option<chronon_process::state::ProcessExitWatcher>,
    pid: i32,
) -> bool {
    let tracked_threads_gone = match controller.drain_events() {
        Ok(_) => controller.liveness_hint() == ControllerLivenessHint::TrackedThreadsGone,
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

    if !tracked_threads_gone {
        return false;
    }

    let confirmation_source = chronon_process::state::confirm_exit_immediate(exit_watcher, pid);
    if let Some(source) = confirmation_source {
        tracing::debug!(
            target: "chronon::session",
            pid,
            "controller exhausted tracked threads and exit was confirmed via {}",
            source
        );
        true
    } else {
        tracing::trace!(
            target: "chronon::suspend::drain",
            pid,
            "controller exhausted tracked threads but process still appears alive; continuing"
        );
        false
    }
}

impl Default for EventQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for EventQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let events = self.events();
        f.debug_struct("EventQueue")
            .field("event_count", &events.len())
            .field("events", &events)
            .finish()
    }
}
