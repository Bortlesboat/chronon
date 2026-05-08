//! Process events surfaced to the startup probe loop.
//!
//! [`StartupEventSource`] is the abstraction the loop consumes; the three
//! adapters wrap a traced child, an untraced child, and an attached PID
//! respectively.

use std::process::Child;

use chronon_process::state::process_exists;
use chronon_suspend::spawn_tracing::{ProcessExit, SpawnTraceEvent, SpawnTraceSession};

use super::error::{exit_status_to_process_exit, map_spawn_trace_error, StartupError};
use super::types::StartupResult;

/// Result of polling for the next process event.
#[derive(Debug)]
pub(super) enum StartupEvent {
    /// Process exec'd, so the address space was replaced. Re-check python.
    Exec,
    /// Process exited or was killed.
    ProcessGone(StartupError),
    /// Nothing happened within the poll interval.
    Idle,
}

/// Platform-specific event polling + resume.
pub(super) trait StartupEventSource {
    fn pid_raw(&self) -> i32;
    /// Poll for next event (non-blocking or short timeout). Must resume the
    /// process after handling the event (forwarding signals as needed).
    fn poll_event(&mut self) -> StartupResult<StartupEvent>;
    /// Resume the stopped child process.
    fn resume(&self) -> StartupResult<()>;
}

pub(super) struct UntracedStartupAdapter<'a> {
    pub(super) child: &'a mut Child,
    pub(super) pid: i32,
}

impl StartupEventSource for UntracedStartupAdapter<'_> {
    fn pid_raw(&self) -> i32 {
        self.pid
    }

    fn poll_event(&mut self) -> StartupResult<StartupEvent> {
        match self.child.try_wait() {
            Ok(Some(status)) => Ok(StartupEvent::ProcessGone(StartupError::process_gone(
                exit_status_to_process_exit(status),
            ))),
            Ok(None) => Ok(StartupEvent::Idle),
            Err(err) => Err(StartupError::message(format!(
                "Failed checking child status during startup: {err}"
            ))),
        }
    }

    fn resume(&self) -> StartupResult<()> {
        Ok(())
    }
}

pub(super) struct AttachedPidStartupAdapter {
    pub(super) pid: i32,
}

impl StartupEventSource for AttachedPidStartupAdapter {
    fn pid_raw(&self) -> i32 {
        self.pid
    }

    fn poll_event(&mut self) -> StartupResult<StartupEvent> {
        if process_exists(self.pid) {
            Ok(StartupEvent::Idle)
        } else {
            Ok(StartupEvent::ProcessGone(StartupError::process_gone(
                ProcessExit::Disappeared,
            )))
        }
    }

    fn resume(&self) -> StartupResult<()> {
        Ok(())
    }
}

pub(super) struct TracedStartupAdapter {
    pub(super) session: SpawnTraceSession,
}

impl StartupEventSource for TracedStartupAdapter {
    fn pid_raw(&self) -> i32 {
        self.session.pid()
    }

    fn poll_event(&mut self) -> StartupResult<StartupEvent> {
        match self.session.poll_event().map_err(map_spawn_trace_error)? {
            SpawnTraceEvent::Exec => Ok(StartupEvent::Exec),
            SpawnTraceEvent::ProcessGone(exit) => {
                Ok(StartupEvent::ProcessGone(StartupError::process_gone(exit)))
            }
            SpawnTraceEvent::Idle => Ok(StartupEvent::Idle),
        }
    }

    fn resume(&self) -> StartupResult<()> {
        self.session.resume().map_err(map_spawn_trace_error)
    }
}
