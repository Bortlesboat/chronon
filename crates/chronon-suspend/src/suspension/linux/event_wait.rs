use super::*;

impl ProcessController {
    pub(super) fn wait_for_owned_stop_event(
        &mut self,
        target: i32,
        generation: u64,
        timeout: Duration,
    ) -> Result<DeferredThreadStop> {
        if timeout.is_zero()
            || (crate::experimental_event_wait::long_waits_only()
                && timeout <= DEFERRED_STOP_WAIT_TIMEOUT)
        {
            return self.wait_for_owned_stop(target, generation, timeout);
        }
        let deadline = Instant::now() + timeout;
        let mut yielded = false;
        let mut lease = None;
        let mut rechecked_after_drain = false;

        loop {
            let status = match self
                .waitpid_observed_tid(target, Some(WaitPidFlag::WNOHANG | WaitPidFlag::__WALL))
            {
                Ok(WaitStatus::StillAlive) => {
                    if Instant::now() >= deadline {
                        if timeout.is_zero() {
                            return Ok(DeferredThreadStop::Pending(generation));
                        }
                        // A delayed-zombie leader cannot report the requested
                        // stop while other threads remain alive. Draining polls
                        // the leader separately; workers must stay tracked until
                        // their terminal wait status has been consumed.
                        if target == self.pid && thread_is_zombie(self.pid, target) {
                            self.threads.remove(&target);
                            return Err(Error::ThreadNotFound {
                                tid: NativeThreadId::try_from(target)?,
                            });
                        }
                        if chronon_process::state::process_liveness(nix::unistd::Pid::from_raw(
                            self.pid,
                        ))? == chronon_process::state::ProcessLiveness::Gone
                        {
                            debug!(
                                target: "chronon::ptrace::thread",
                                pid = self.pid,
                                tid = target,
                                "target process exited while waiting for thread stop"
                            );
                            self.drain_threads_after_process_exit();
                            return Err(
                                chronon_process::Error::ProcessNotFound { pid: self.pid }.into()
                            );
                        }
                        self.threads
                            .insert(target, ThreadState::PendingStop { generation });
                        return Ok(DeferredThreadStop::Pending(generation));
                    }
                    if !yielded {
                        yielded = true;
                        std::thread::yield_now();
                        continue;
                    }
                    if lease.is_none() {
                        lease = crate::experimental_event_wait::try_lease();
                        if lease.is_none() {
                            let remaining = deadline.saturating_duration_since(Instant::now());
                            if remaining.is_zero() {
                                continue;
                            }
                            return self.wait_for_owned_stop(target, generation, remaining);
                        }
                    }
                    let active = lease
                        .as_ref()
                        .expect("event waiter owns its notification lease");
                    let result = if rechecked_after_drain {
                        rechecked_after_drain = false;
                        active.wait_until(deadline)
                    } else {
                        rechecked_after_drain = true;
                        active.drain_one()
                    };
                    if result.is_err() {
                        // Keep the pending request and original deadline. The next
                        // iteration uses the old wait after this lease is released.
                        active.disable();
                        lease = None;
                    }
                    continue;
                }
                Ok(s) => s,
                Err(nix::errno::Errno::EINTR) => continue,
                Err(nix::errno::Errno::ECHILD) => {
                    self.threads.remove(&target);
                    return Err(Error::ThreadNotFound {
                        tid: NativeThreadId::try_from(target)?,
                    });
                }
                Err(error) => {
                    return Err(ptrace_error(
                        format!("wait for stopped thread {target}"),
                        error,
                    ));
                }
            };

            self.observe_exec_event(target, status)?;
            match self.classify_wait_status(target, status) {
                WaitStatusKind::Stop { reason, .. } => {
                    return self
                        .transition_to_stopped(target, generation, reason)
                        .map(DeferredThreadStop::Stopped);
                }
                WaitStatusKind::Ignored => continue,
                WaitStatusKind::Terminal {
                    tid: exited_tid,
                    exit,
                } => {
                    self.record_root_process_exit(exited_tid, exit);
                    self.threads.remove(&exited_tid);
                    return Err(Error::ThreadNotFound {
                        tid: NativeThreadId::try_from(exited_tid)?,
                    });
                }
            }
        }
    }
}
