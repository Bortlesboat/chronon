//! Linux ptrace detach convergence.

use super::ptrace_wait::{
    detach_idle_backoff, detach_timeout_for_thread_count, DETACH_WAIT_TIMEOUT,
};
use super::*;

/// Short grace window for the timeout fallback retry loop.
///
/// `detach_all()` already spent the full detach convergence budget. The
/// final pass gets a smaller retry window so it can recover stops that land
/// just after the main deadline without paying the whole wait again.
pub(super) const DETACH_FINAL_RETRY_TIMEOUT: Duration = Duration::from_millis(100);

impl ProcessController {
    /// Update tracking after one ptrace detach attempt.
    ///
    /// ESRCH is final only when a matching wait status or procfs confirms that
    /// the thread exited. Otherwise a concurrent stop can still arrive.
    fn handle_detach_result(&mut self, tid: i32, result: nix::Result<()>) -> bool {
        match result {
            Ok(()) | Err(nix::errno::Errno::ECHILD) => {
                self.threads.remove(&tid);
                true
            }
            Err(nix::errno::Errno::ESRCH) => {
                if self.reap_detach_race(tid) || thread_is_terminal(self.pid, tid) {
                    self.threads.remove(&tid);
                    true
                } else {
                    debug!(
                        target: "chronon::ptrace::detach",
                        tid,
                        "detach reported ESRCH without a terminal wait status; keeping it tracked"
                    );
                    false
                }
            }
            Err(e) => {
                debug!(target: "chronon::ptrace::detach", tid, "failed to detach thread: {}", e);
                false
            }
        }
    }

    /// Detach one tracked thread and report whether tracking changed.
    pub(super) fn detach_single_thread(&mut self, tid: i32) -> bool {
        #[cfg(test)]
        if let Some(errno) = self.test_detach_errno.remove(&tid) {
            return self.handle_detach_result(tid, Err(errno));
        }

        let nix_tid = Pid::from_raw(tid);
        self.handle_detach_result(tid, ptrace::detach(nix_tid, None))
    }

    /// Drain events, request missing stops, and detach threads that are stopped.
    ///
    /// With no deadline, pending stops remain for a later best-effort pass.
    fn detach_convergence_iteration(
        &mut self,
        pending_stop_deadline: Option<Instant>,
    ) -> Result<bool> {
        let before_drain = self.threads.len();
        self.drain_events_internal()?;
        let mut made_progress = self.threads.len() != before_drain;

        let tids: Vec<i32> = self.threads.keys().copied().collect();
        for tid in tids {
            let Some(state) = self.threads.get(&tid).copied() else {
                continue;
            };

            match state {
                ThreadState::Running { .. } => match self.request_stop_if_running(tid) {
                    Ok(_) | Err(Error::ThreadNotFound { .. }) => {
                        made_progress = true;
                    }
                    Err(e) => {
                        debug!(
                            target: "chronon::ptrace::detach",
                            tid,
                            error = %e,
                            "failed to request stop during detach"
                        );
                    }
                },
                ThreadState::PendingStop { generation } => {
                    if let Some(deadline) = pending_stop_deadline {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        let per_thread_timeout = remaining.min(DETACH_WAIT_TIMEOUT);
                        if per_thread_timeout.is_zero() {
                            continue;
                        }
                        match self.wait_for_owned_stop(tid, generation, per_thread_timeout) {
                            Ok(DeferredThreadStop::Stopped(_))
                            | Err(Error::ThreadNotFound { .. }) => {
                                made_progress = true;
                            }
                            Ok(DeferredThreadStop::Pending(_)) => {
                                // Timeout: thread stays PendingStop, will retry next iteration.
                            }
                            Err(e) => {
                                debug!(
                                    target: "chronon::ptrace::detach",
                                    tid,
                                    error = %e,
                                    "failed while waiting for pending stop during detach"
                                );
                            }
                        }
                    }
                    // else: skip PendingStop in best-effort mode
                }
                ThreadState::Stopped { .. } => made_progress |= self.detach_single_thread(tid),
            }
        }

        Ok(made_progress)
    }

    /// Drive every tracked thread to a detached or terminal state.
    pub(super) fn detach_all(&mut self) -> Result<()> {
        self.next_thread_discovery = None;
        self.detach_timed_out = false;
        if self.threads.is_empty() {
            return Ok(());
        }

        let deadline = Instant::now() + detach_timeout_for_thread_count(self.threads.len());
        let mut idle_iterations: u32 = 0;

        loop {
            let made_progress = self.detach_convergence_iteration(Some(deadline))?;

            if self.threads.is_empty() {
                return Ok(());
            }

            if Instant::now() >= deadline {
                self.detach_timed_out = true;
                return Err(Error::OperationTimedOut {
                    operation: "detach threads",
                    target: format!(
                        "pid {} with {} thread(s) remaining",
                        self.pid,
                        self.threads.len()
                    ),
                });
            }

            detach_idle_backoff(&mut idle_iterations, made_progress);
        }
    }

    /// Retry detach during cleanup without propagating an error.
    pub(super) fn detach_all_best_effort(&mut self) {
        if self.detach_timed_out {
            self.best_effort_final_detach_pass();
            return;
        }

        if let Err(error) = self.detach_all() {
            debug!(
                target: "chronon::ptrace::detach",
                pid = self.pid,
                error = %error,
                "best-effort detach failed"
            );
            self.best_effort_final_detach_pass();
        }
    }

    /// Make a short nonblocking pass after normal convergence has failed.
    fn best_effort_final_detach_pass(&mut self) {
        if self.threads.is_empty() {
            self.detach_timed_out = false;
            return;
        }

        let retry_deadline = Instant::now() + DETACH_FINAL_RETRY_TIMEOUT;
        let mut idle_iterations: u32 = 0;

        while !self.threads.is_empty() {
            let made_progress = match self.detach_convergence_iteration(None) {
                Ok(made_progress) => made_progress,
                Err(error) => {
                    debug!(
                        target: "chronon::ptrace::detach",
                        pid = self.pid,
                        error = %error,
                        "best-effort final drain failed"
                    );
                    false
                }
            };

            if self.threads.is_empty() || Instant::now() >= retry_deadline {
                break;
            }

            detach_idle_backoff(&mut idle_iterations, made_progress);
        }

        self.detach_timed_out = !self.threads.is_empty();
    }

    /// Consume a terminal status that raced with `PTRACE_DETACH`.
    fn reap_detach_race(&mut self, tid: i32) -> bool {
        let nix_tid = Pid::from_raw(tid);
        match waitpid_tid_only(nix_tid, Some(WaitPidFlag::__WALL | WaitPidFlag::WNOHANG)) {
            Ok(status) => self.record_terminal_wait_status(status).is_some(),
            Err(nix::errno::Errno::ECHILD) => true,
            Err(_) => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct OwnedChild(std::process::Child);

    impl Drop for OwnedChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn pending_stop_timeout_is_not_detach_progress() {
        let child = OwnedChild(
            std::process::Command::new("/bin/sleep")
                .arg("30")
                .spawn()
                .expect("spawn owned child"),
        );
        let tid = i32::try_from(child.0.id()).unwrap();
        let mut controller = ProcessController::new(tid);
        controller
            .threads
            .insert(tid, ThreadState::PendingStop { generation: 7 });

        let deadline = Instant::now() + Duration::from_secs(5);
        let result = controller.detach_convergence_iteration(Some(deadline));
        let completed_before_deadline = Instant::now() < deadline;
        let still_pending = matches!(
            controller.threads.get(&tid),
            Some(ThreadState::PendingStop { generation: 7 })
        );

        controller.threads.clear();
        drop(child);

        assert!(
            completed_before_deadline,
            "detach must exercise the pending-stop wait before its deadline"
        );
        assert!(still_pending, "timed-out child must remain pending");
        assert!(!result.unwrap(), "a pending stop timeout is not progress");
    }
}
