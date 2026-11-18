//! Process lifetime mechanics used by profiling workflows.

use std::process::Child;
use std::time::{Duration, Instant};

use chronon_process::state::kill_process;
use chronon_process::state::{
    confirm_exit_immediate, process_image_changed, process_image_identity_with_options,
    process_liveness, ProcessExitState, ProcessExitWatcher, ProcessImageIdentity, ProcessLiveness,
};
use chronon_process::Error as ProcessError;
use chronon_process::Pid;
use chronon_suspend::ProcessExit;

pub const PROCESS_GONE_PROBE_INTERVAL: Duration = Duration::from_millis(100);
const EXEC_TRANSITION_PROBE_INTERVAL: Duration = Duration::from_millis(100);
/// Per-iteration exit checks run at most this often. Exit-like sample errors
/// still confirm at once.
const EXIT_POLL_INTERVAL: Duration = Duration::from_millis(5);
const CHILD_EXIT_GRACE_PERIOD: Duration = Duration::from_secs(1);
pub(super) const FORCED_CHILD_EXIT_TIMEOUT: Duration = Duration::from_secs(1);
const CHILD_EXIT_POLL_INTERVAL: Duration = Duration::from_millis(10);

#[derive(Debug, thiserror::Error)]
/// Target image change that invalidates a Python-aware profiling session.
pub enum ProcessWatchError {
    #[error("target process {pid} executed a new image: '{previous}' -> '{current}'")]
    ExecTransition {
        pid: i32,
        previous: String,
        current: String,
    },
}

/// Combines authoritative exit watching with periodic liveness and image probes.
///
/// A watcher failure disables that watcher. An image-read failure is retried at
/// the next cadence, but repeated diagnostics are suppressed. Neither failure
/// ends the session without separate confirmation that the process exited.
pub struct ProcessWatch {
    pid: i32,
    allow_exec_transitions: bool,
    pub exit_watcher: Option<ProcessExitWatcher>,
    pub last_exit_probe: Option<Instant>,
    last_exit_poll: Option<Instant>,
    last_exec_probe: Option<Instant>,
    initial_process_image: Option<ProcessImageIdentity>,
    logged_process_image_unavailable: bool,
    attach: chronon_process::ProcessAttachOptions,
}

impl ProcessWatch {
    pub fn new(pid: i32, allow_exec_transitions: bool) -> Self {
        Self::with_options(
            pid,
            allow_exec_transitions,
            chronon_process::ProcessAttachOptions::default(),
        )
    }

    pub fn with_options(
        pid: i32,
        allow_exec_transitions: bool,
        attach: chronon_process::ProcessAttachOptions,
    ) -> Self {
        let exit_watcher = ProcessExitWatcher::try_new_or_log(Pid::from_raw(pid));
        let initial_process_image = match process_image_identity_with_options(
            Pid::from_raw(pid),
            attach,
        ) {
            Ok(identity) => identity,
            Err(error) => {
                tracing::debug!(target: "chronon::cli::commands::run::lifecycle", pid, %error, "initial process image unavailable");
                None
            }
        };
        Self {
            pid,
            allow_exec_transitions,
            exit_watcher,
            last_exit_probe: None,
            last_exit_poll: None,
            last_exec_probe: None,
            initial_process_image,
            logged_process_image_unavailable: false,
            attach,
        }
    }

    /// Like `poll_authoritative_exit`, but at most once per `EXIT_POLL_INTERVAL`.
    pub fn poll_authoritative_exit_due(&mut self) -> bool {
        self.exit_watcher.is_some()
            && should_run_periodic_probe(&mut self.last_exit_poll, EXIT_POLL_INTERVAL)
            && self.poll_authoritative_exit()
    }

    pub fn poll_authoritative_exit(&mut self) -> bool {
        let Some(watcher) = self.exit_watcher.as_mut() else {
            return false;
        };
        match watcher.poll() {
            Ok(ProcessExitState::Exited) => true,
            Ok(ProcessExitState::RunningOrUnknown) => false,
            Err(error) => {
                tracing::debug!(target: "chronon::cli::commands::run::lifecycle", pid = self.pid, error = %error, "process exit watcher failed");
                self.exit_watcher = None;
                false
            }
        }
    }

    /// Record the image after a reset from a ptrace exec event.
    pub fn acknowledge_exec_transition(&mut self) {
        if let Ok(Some(identity)) =
            process_image_identity_with_options(Pid::from_raw(self.pid), self.attach)
        {
            self.initial_process_image = Some(identity);
        }
        self.last_exec_probe = Some(Instant::now());
    }

    /// Check for an executable image change at the configured probe cadence.
    ///
    /// Returns `true` after an allowed transition so the caller can reset
    /// native state. A Python-aware session reports the transition as an error.
    pub fn check_exec_transition(&mut self) -> Result<bool, ProcessWatchError> {
        if !should_run_periodic_probe(&mut self.last_exec_probe, EXEC_TRANSITION_PROBE_INTERVAL) {
            return Ok(false);
        }

        let current = match process_image_identity_with_options(
            Pid::from_raw(self.pid),
            self.attach,
        ) {
            Ok(current) => current,
            Err(error) => {
                if !self.logged_process_image_unavailable {
                    tracing::debug!(target: "chronon::cli::commands::run::lifecycle", pid = self.pid, %error, "process image unavailable");
                    self.logged_process_image_unavailable = true;
                }
                return Ok(false);
            }
        };
        if let Some(current) = current {
            if let Some(initial) = self.initial_process_image.as_ref() {
                if process_image_changed(initial, &current) {
                    if self.allow_exec_transitions {
                        tracing::debug!(
                            target: "chronon::session",
                            pid = self.pid,
                            previous_image = %initial,
                            current_image = %current,
                            "continuing after exec transition in native-only profiling session"
                        );
                        self.initial_process_image = Some(current);
                        return Ok(true);
                    }
                    return Err(ProcessWatchError::ExecTransition {
                        pid: self.pid,
                        previous: initial.to_string(),
                        current: current.to_string(),
                    });
                }
                // Upgrade a path-only baseline when a later probe can read a
                // stronger image marker. This is not an exec transition.
                if initial.image_marker().is_none() && current.image_marker().is_some() {
                    self.initial_process_image = Some(current);
                }
            } else {
                self.initial_process_image = Some(current);
            }
            return Ok(false);
        }

        if !self.logged_process_image_unavailable {
            tracing::debug!(
                target: "chronon::session",
                "exec detection unavailable for pid {} (process image unreadable); continuing without exec transition checks",
                self.pid
            );
            self.logged_process_image_unavailable = true;
        }
        Ok(false)
    }

    /// Decide whether a sample result is enough to end the session.
    ///
    /// Exit-like errors get an immediate confirmation, and empty iterations
    /// get one at most every `EXIT_POLL_INTERVAL`. Other attempts still run
    /// the rate-limited liveness fallback.
    pub fn should_stop_after_sample_attempt(
        &mut self,
        sample_result: &chronon::Result<()>,
        thread_count: u32,
        error_count: &mut u64,
    ) -> bool {
        if let Err(error) = sample_result {
            let looks_like_exit = error_needs_exit_confirmation(error);
            let confirmed_source = looks_like_exit
                .then(|| self.confirm_process_exit_immediate())
                .flatten();
            if let Some(source) = confirmed_source {
                tracing::debug!(
                    target: "chronon::session",
                    "sample_loop exit: confirmed process gone after sampler error via {} (pid={}): {}",
                    source,
                    self.pid,
                    error
                );
                return true;
            }
            if looks_like_exit {
                tracing::trace!(target: "chronon::cli::commands::run::lifecycle",
                    "sample_loop: unconfirmed process-exit error (continuing): {}",
                    error
                );
            } else {
                tracing::trace!(target: "chronon::cli::commands::run::lifecycle", "sample_loop: sampling error (continuing): {}", error);
            }
            *error_count += 1;
        } else if let Some(source) = (thread_count == 0
            && should_run_periodic_probe(&mut self.last_exit_poll, EXIT_POLL_INTERVAL))
        .then(|| self.confirm_process_exit_immediate())
        .flatten()
        {
            tracing::debug!(
                target: "chronon::session",
                "sample_loop exit: confirmed process gone after empty iteration via {} (pid={})",
                source,
                self.pid
            );
            return true;
        }

        if let Some(source) = self.confirm_process_exit_periodic() {
            tracing::debug!(
                target: "chronon::session",
                "sample_loop exit: periodic probe confirmed process gone via {} (pid={})",
                source,
                self.pid
            );
            return true;
        }
        false
    }

    pub fn confirm_process_exit_immediate(&mut self) -> Option<&'static str> {
        match confirm_exit_immediate(&mut self.exit_watcher, Pid::from_raw(self.pid)) {
            Ok(confirmation) => confirmation,
            Err(error) => {
                tracing::debug!(target: "chronon::cli::commands::run::lifecycle", pid = self.pid, error = %error, "process exit watcher failed");
                self.exit_watcher = None;
                match process_liveness(Pid::from_raw(self.pid)) {
                    Ok(ProcessLiveness::Gone) => Some("immediate process liveness fallback"),
                    Ok(ProcessLiveness::Alive) => None,
                    Err(error) => {
                        tracing::debug!(target: "chronon::cli::commands::run::lifecycle", pid = self.pid, %error, "process liveness check failed");
                        None
                    }
                }
            }
        }
    }

    pub fn should_stop_while_paused(&mut self) -> bool {
        if let Some(source) = self.confirm_process_exit_periodic() {
            tracing::debug!(
                target: "chronon::session",
                "sample_loop exit: periodic probe confirmed process gone while collection paused via {} (pid={})",
                source,
                self.pid
            );
            true
        } else {
            false
        }
    }

    pub fn confirm_process_exit_periodic(&mut self) -> Option<&'static str> {
        if !should_run_periodic_probe(&mut self.last_exit_probe, PROCESS_GONE_PROBE_INTERVAL) {
            return None;
        }
        if self.poll_authoritative_exit() {
            Some("authoritative watcher")
        } else {
            match process_liveness(Pid::from_raw(self.pid)) {
                Ok(ProcessLiveness::Gone) => Some("periodic process liveness fallback"),
                Ok(ProcessLiveness::Alive) => None,
                Err(error) => {
                    tracing::debug!(target: "chronon::cli::commands::run::lifecycle", pid = self.pid, %error, "process liveness check failed");
                    None
                }
            }
        }
    }
}

pub(super) fn should_run_periodic_probe(
    last_probe: &mut Option<Instant>,
    interval: Duration,
) -> bool {
    match last_probe {
        Some(last) if last.elapsed() < interval => false,
        _ => {
            *last_probe = Some(Instant::now());
            true
        }
    }
}

fn error_needs_exit_confirmation(error: &chronon::Error) -> bool {
    error.is_process_gone() || error.os_error_code() == Some(libc::ENOENT)
}

pub fn kill_descendants(root_pid: i32) {
    let descendants = match chronon_process::children::discover_all_descendants(Pid::from_raw(
        root_pid,
    )) {
        Ok(descendants) => descendants,
        Err(error) => {
            tracing::warn!(target: "chronon::session", root_pid, %error, "failed to discover descendants during cleanup");
            return;
        }
    };
    for &pid in &descendants {
        if let Err(error) = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGKILL) {
            tracing::debug!(target: "chronon::session", pid = pid.as_raw(), %error, "failed to kill descendant during cleanup");
        }
    }
    if !descendants.is_empty() {
        tracing::debug!(
            target: "chronon::session",
            root_pid,
            killed = descendants.len(),
            "SIGKILL'd descendants of spawned target"
        );
    }
}

pub fn child_pid(child: &Child) -> chronon::Result<i32> {
    Ok(chronon_process::process_id_from_u32(child.id())?)
}

#[derive(Debug, thiserror::Error)]
/// Failure while checking whether a spawned child exited before attach.
pub enum EarlyChildExitError {
    #[error("could not represent the spawned process ID: {0}")]
    ProcessId(#[source] chronon::Error),
    #[error("could not inspect the spawned process: {0}")]
    Inspect(#[source] chronon_process::Error),
    #[error("could not read the spawned process exit status: {0}")]
    Wait(#[source] std::io::Error),
    #[error("the spawned process exited before profiling could start")]
    Exited {
        status: Option<std::process::ExitStatus>,
        exit: Option<ProcessExit>,
    },
}

pub fn check_early_child_exit(child: &mut Child) -> Result<(), EarlyChildExitError> {
    let pid = child_pid(child).map_err(EarlyChildExitError::ProcessId)?;
    match process_liveness(Pid::from_raw(pid)) {
        Ok(ProcessLiveness::Alive) => return Ok(()),
        Ok(ProcessLiveness::Gone) => {}
        Err(error) => return Err(EarlyChildExitError::Inspect(error)),
    }

    let status = try_reap_spawned_child(child).map_err(EarlyChildExitError::Wait)?;
    let exit = status.map(ProcessExit::from_exit_status);
    reap_child(child);
    Err(EarlyChildExitError::Exited { status, exit })
}

/// Reap a finished target after stopping its group, before releasing the root PID.
/// The child must have been started by `SpawnRequest` in its own process group.
pub(super) fn try_reap_spawned_child(
    child: &mut Child,
) -> std::io::Result<Option<std::process::ExitStatus>> {
    match chronon_process::state::child_has_exited_without_reaping(child) {
        Ok(false) => return Ok(None),
        Ok(true) => kill_group_best_effort(child.id() as i32),
        // A previous call may have reaped the child. Child retains its status.
        Err(error) if error.raw_os_error() == Some(libc::ECHILD) => {}
        Err(error) => return Err(error),
    }
    child.try_wait()
}

pub(super) fn kill_spawned_group(child: &Child) {
    #[cfg(target_os = "linux")]
    if let Ok(pid) = child_pid(child) {
        kill_group_best_effort(pid);
    }
    // Do not signal by group ID after the root has been reaped.
    #[cfg(target_os = "macos")]
    match chronon_process::state::child_has_exited_without_reaping(child) {
        Ok(_) => kill_group_best_effort(child.id() as i32),
        Err(error) if error.raw_os_error() == Some(libc::ECHILD) => {}
        Err(error) => {
            tracing::debug!(target: "chronon::session", %error, "could not check spawned process group ownership")
        }
    }
}

/// Stop a target created in its own process group by `SpawnRequest`.
pub(super) fn kill_spawned_child(child: &mut Child) {
    kill_spawned_group(child);
    kill_and_reap_child(child);
}

pub fn kill_child(child: &mut Child) {
    if let Ok(pid) = child_pid(child) {
        #[cfg(target_os = "linux")]
        kill_group_best_effort(pid);
        #[cfg(not(target_os = "linux"))]
        kill_descendants(pid);
    }
    kill_and_reap_child(child);
}

fn kill_and_reap_child(child: &mut Child) {
    if let Err(error) = child.kill() {
        tracing::debug!(target: "chronon::session", pid = child.id(), %error, "failed to kill child during cleanup");
    }
    reap_child(child);
}

/// Stop a spawned target tree and return the root exit if it is available.
///
/// A Python wrapper may have promoted another process as the profiling target.
/// In that case the wrapper gets time to reap its children before forced
/// cleanup, and the promoted process is checked separately after wrapper exit.
pub fn shutdown_profiled_child_with_reaped_root_exit(
    child: &mut Child,
    profiled_pid: i32,
    profiled_watcher: Option<&ProcessExitWatcher>,
    reaped_root_exit: Option<ProcessExit>,
) -> Option<ProcessExit> {
    let root_pid = match child_pid(child) {
        Ok(pid) => pid,
        Err(error) => {
            tracing::warn!(
                target: "chronon::session",
                error = %error,
                "spawned child has an invalid process identifier"
            );
            let _ = child.kill();
            reap_child(child);
            return None;
        }
    };
    #[cfg(target_os = "macos")]
    let _ = profiled_watcher;
    let following_forked_child = root_pid != profiled_pid;
    let mut exit_status = if following_forked_child {
        None
    } else {
        reaped_root_exit
    };

    'shutdown: {
        // Let normal program shutdown win before sending any signal. This also
        // preserves a root exit already reaped through ptrace.
        if let Ok(waited_exit) = wait_for_spawned_child_exit(child, CHILD_EXIT_GRACE_PERIOD) {
            exit_status = waited_exit.or(exit_status);
            break 'shutdown;
        }

        if following_forked_child {
            tracing::debug!(
                target: "chronon::session",
                root_pid,
                profiled_pid,
                "wrapper outlived grace period; killing its direct children so it can reap them and exit"
            );
            kill_direct_children_best_effort(root_pid);
            #[cfg(target_os = "linux")]
            let exited = child_exited_without_reaping(root_pid, FORCED_CHILD_EXIT_TIMEOUT);
            #[cfg(not(target_os = "linux"))]
            let exited = true;
            if exited {
                #[cfg(target_os = "linux")]
                {
                    kill_group_best_effort(root_pid);
                    let waited_exit = wait_for_spawned_child_exit(child, FORCED_CHILD_EXIT_TIMEOUT)
                        .ok()
                        .flatten();
                    exit_status = waited_exit.or(exit_status);
                    break 'shutdown;
                }
                #[cfg(not(target_os = "linux"))]
                if let Ok(waited_exit) =
                    wait_for_spawned_child_exit(child, FORCED_CHILD_EXIT_TIMEOUT)
                {
                    exit_status = waited_exit.or(exit_status);
                    break 'shutdown;
                }
            }
        } else {
            tracing::debug!(
                target: "chronon::session",
                root_pid,
                "profiled child outlived grace period; stopping its children before forced kill"
            );
            #[cfg(target_os = "linux")]
            {
                kill_direct_children_best_effort(root_pid);
                // Keep the root unreaped while giving it time to react to
                // child exits. Its PID pins the process group until killpg.
                let root_exited = child_exited_without_reaping(root_pid, FORCED_CHILD_EXIT_TIMEOUT);
                kill_group_best_effort(root_pid);
                if let Ok(waited_exit) =
                    wait_for_spawned_child_exit(child, FORCED_CHILD_EXIT_TIMEOUT)
                {
                    if root_exited || matches!(waited_exit, Some(ProcessExit::Exited(_))) {
                        exit_status = waited_exit.or(exit_status);
                    }
                    break 'shutdown;
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                kill_descendants(root_pid);
                if let Ok(waited_exit) =
                    wait_for_spawned_child_exit(child, FORCED_CHILD_EXIT_TIMEOUT)
                {
                    exit_status = waited_exit.or(exit_status);
                    break 'shutdown;
                }
            }
        }

        #[cfg(target_os = "linux")]
        kill_group_best_effort(root_pid);
        #[cfg(target_os = "macos")]
        kill_spawned_group(child);
        if let Err(error) = child.kill() {
            tracing::debug!(target: "chronon::session", %error, "failed to kill profiled child");
        }
        if wait_for_spawned_child_exit(child, FORCED_CHILD_EXIT_TIMEOUT).is_err() {
            tracing::warn!(
                target: "chronon::session",
                pid = root_pid,
                "profiled child did not exit promptly after forced kill"
            );
        }
    }
    #[cfg(target_os = "linux")]
    if following_forked_child {
        tracing::debug!(
            target: "chronon::session",
            profiled_pid,
            has_process_watcher = profiled_watcher.is_some(),
            "wrapper exited; signaling the promoted Python child"
        );
        #[cfg(target_os = "linux")]
        if let Some(watcher) = profiled_watcher {
            if let Err(error) = watcher.kill() {
                tracing::debug!(target: "chronon::session", profiled_pid, %error, "could not signal promoted Python child");
            }
        }
    }
    exit_status
}

pub fn kill_direct_children_best_effort(root_pid: i32) {
    let children = match chronon_process::children::discover_children(Pid::from_raw(root_pid)) {
        Ok(children) => children,
        Err(error) => {
            tracing::debug!(target: "chronon::session", root_pid, %error, "failed to discover wrapper children during cleanup");
            return;
        }
    };
    #[cfg(target_os = "linux")]
    {
        // Open every pidfd before checking the parent list again. If a PID was
        // reused between discovery and open, it must still be a child of this
        // live root to qualify for signaling.
        let handles: Vec<_> = children
            .into_iter()
            .filter_map(|pid| {
                ProcessExitWatcher::try_new(pid)
                    .ok()
                    .map(|watcher| (pid, watcher))
            })
            .collect();
        let current = chronon_process::children::discover_children(Pid::from_raw(root_pid))
            .unwrap_or_default();
        for (pid, watcher) in handles {
            if current.binary_search(&pid).is_ok() {
                if let Err(error) = watcher.kill() {
                    tracing::debug!(target: "chronon::session", pid = pid.as_raw(), %error, "failed to kill direct child");
                }
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    for child_pid in children {
        kill_pid_best_effort(child_pid.as_raw());
    }
}

pub(super) fn kill_group_best_effort(root_pid: i32) {
    if let Err(error) =
        nix::sys::signal::killpg(Pid::from_raw(root_pid), nix::sys::signal::Signal::SIGKILL)
    {
        if error != nix::errno::Errno::ESRCH {
            tracing::debug!(target: "chronon::session", root_pid, %error, "failed to kill spawned process group");
        }
    }
}

#[cfg(target_os = "linux")]
fn child_exited_without_reaping(root_pid: i32, timeout: Duration) -> bool {
    use nix::sys::wait::{waitid, Id, WaitPidFlag, WaitStatus};

    let deadline = Instant::now() + timeout;
    loop {
        match waitid(
            Id::Pid(Pid::from_raw(root_pid)),
            WaitPidFlag::WEXITED | WaitPidFlag::WNOHANG | WaitPidFlag::WNOWAIT,
        ) {
            Ok(WaitStatus::StillAlive) if Instant::now() < deadline => {
                std::thread::sleep(CHILD_EXIT_POLL_INTERVAL);
            }
            Err(nix::errno::Errno::EINTR) => continue,
            Ok(WaitStatus::StillAlive) | Err(_) => return false,
            Ok(_) => return true,
        }
    }
}

pub fn kill_pid_best_effort(pid: i32) {
    match kill_process(Pid::from_raw(pid)) {
        Ok(()) | Err(ProcessError::ProcessNotFound { .. }) => {}
        Err(error) => tracing::debug!(
            target: "chronon::session",
            pid,
            %error,
            "failed to force-kill wrapper child"
        ),
    }
}

pub fn is_benign_child_cleanup_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::InvalidInput | std::io::ErrorKind::NotFound
    ) || matches!(err.raw_os_error(), Some(libc::ESRCH | libc::ECHILD))
}

pub fn wait_for_child_exit(
    child: &mut Child,
    timeout: Duration,
) -> std::io::Result<Option<ProcessExit>> {
    wait_for_exit(timeout, || child.try_wait())
}

fn wait_for_spawned_child_exit(
    child: &mut Child,
    timeout: Duration,
) -> std::io::Result<Option<ProcessExit>> {
    wait_for_exit(timeout, || try_reap_spawned_child(child))
}

fn wait_for_exit(
    timeout: Duration,
    mut try_reap: impl FnMut() -> std::io::Result<Option<std::process::ExitStatus>>,
) -> std::io::Result<Option<ProcessExit>> {
    let deadline = Instant::now() + timeout;
    loop {
        match try_reap() {
            Ok(Some(status)) => return Ok(Some(ProcessExit::from_exit_status(status))),
            Err(error) if is_benign_child_cleanup_error(&error) => return Ok(None),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(CHILD_EXIT_POLL_INTERVAL),
            Ok(None) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "child did not exit before shutdown deadline",
                ))
            }
            Err(error) => {
                tracing::debug!(
                    target: "chronon::session",
                    %error,
                    "child try_wait failed during shutdown"
                );
                return Err(error);
            }
        }
    }
}

pub fn reap_child(child: &mut Child) {
    #[cfg(target_os = "linux")]
    {
        let pid = match child_pid(child) {
            Ok(pid) => pid,
            Err(error) => {
                tracing::warn!(
                    target: "chronon::session",
                    %error,
                    "spawned child has an invalid process identifier"
                );
                return;
            }
        };
        match chronon_suspend::reap_process(pid, Duration::from_secs(5)) {
            Ok(chronon_suspend::ReapProcessOutcome::Reaped) => {}
            Ok(chronon_suspend::ReapProcessOutcome::TimedOut) => tracing::warn!(
                target: "chronon::session",
                pid,
                "timed out while reaping profiled child"
            ),
            Err(error) => tracing::warn!(
                target: "chronon::session",
                pid,
                %error,
                "failed to reap profiled child"
            ),
        }
    }
    #[cfg(target_os = "macos")]
    if let Err(error) = child.wait() {
        tracing::warn!(target: "chronon::session", pid = child.id(), %error, "failed to reap profiled child");
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn failed_exec_acknowledgement_preserves_probe_baseline() {
        let pid = i32::try_from(std::process::id()).unwrap();
        let mut watch = ProcessWatch::new(pid, true);
        let baseline = watch.initial_process_image.as_ref().unwrap().to_string();

        watch.pid = -1;
        watch.acknowledge_exec_transition();

        assert_eq!(
            watch.initial_process_image.as_ref().unwrap().to_string(),
            baseline
        );
    }
}
