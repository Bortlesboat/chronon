use super::*;

const STOP_POLL_SLEEP: Duration = Duration::from_micros(50);

impl ProcessController {
    pub fn benchmark_stop_request(&mut self, tid: i32) -> Result<u64> {
        self.request_stop_if_running(tid)
    }
    pub fn benchmark_wait_function(
        variant: &str,
    ) -> fn(&mut Self, i32, u64, Duration) -> Result<DeferredThreadStop> {
        match variant {
            "baseline" | "control" => Self::wait_for_owned_stop,
            "ptrace" => Self::benchmark_wait_ptrace,
            "event" => Self::wait_for_owned_stop_event,
            _ => panic!("unknown wait variant"),
        }
    }
    fn benchmark_wait_ptrace(
        &mut self,
        target: i32,
        generation: u64,
        timeout: Duration,
    ) -> Result<DeferredThreadStop> {
        let started = Instant::now();
        let deadline = started + timeout;
        let sleep_after = started + DEFERRED_STOP_WAIT_TIMEOUT;

        loop {
            let status = match self
                .waitpid_observed_tid(target, Some(WaitPidFlag::WNOHANG | WaitPidFlag::__WALL))
            {
                Ok(WaitStatus::StillAlive) => {
                    let now = Instant::now();
                    if now >= deadline {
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
                    if now >= sleep_after {
                        std::thread::sleep(STOP_POLL_SLEEP);
                    } else {
                        std::thread::yield_now();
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
