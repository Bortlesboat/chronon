//! Process events surfaced to the startup probe loop.
//!
//! [`StartupEventSource`] is the abstraction the loop consumes; the three
//! adapters wrap a traced child, an untraced child, and an attached PID
//! respectively.

use std::process::Child;

use chronon_process::state::{process_liveness, ProcessLiveness};
use chronon_process::Pid;
use chronon_suspend::spawn_tracing::{SpawnTraceEvent, SpawnTraceSession};
use chronon_suspend::ProcessExit;

use super::error::{map_spawn_trace_error, StartupError};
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
    /// Poll for the next event without blocking for the full startup timeout.
    fn poll_event(&mut self) -> StartupResult<StartupEvent>;
    /// Release the source's initial startup stop.
    fn release_initial_stop(&mut self) -> StartupResult<()>;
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
                ProcessExit::from_exit_status(status),
            ))),
            Ok(None) => Ok(StartupEvent::Idle),
            Err(source) => Err(StartupError::ChildStatus { source }),
        }
    }

    fn release_initial_stop(&mut self) -> StartupResult<()> {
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
        match process_liveness(Pid::from_raw(self.pid)) {
            Ok(ProcessLiveness::Alive) => Ok(StartupEvent::Idle),
            Ok(ProcessLiveness::Gone) => Ok(StartupEvent::ProcessGone(StartupError::process_gone(
                ProcessExit::Disappeared,
            ))),
            Err(source) => Err(StartupError::Operation {
                step: "checking attached process liveness",
                source: Box::new(source),
            }),
        }
    }

    fn release_initial_stop(&mut self) -> StartupResult<()> {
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

    fn release_initial_stop(&mut self) -> StartupResult<()> {
        self.session
            .release_initial_stop()
            .map_err(map_spawn_trace_error)
    }
}
