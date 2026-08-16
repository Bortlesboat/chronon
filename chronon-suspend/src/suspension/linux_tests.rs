use super::*;
use std::process::{Child, Command};
use std::sync::{Mutex, MutexGuard, OnceLock};

static TEST_SERIAL_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn native_tid(raw: i32) -> NativeThreadId {
    let Ok(tid) = NativeThreadId::try_from(raw) else {
        panic!("test native thread id must be positive");
    };
    tid
}

fn test_serial_guard() -> MutexGuard<'static, ()> {
    TEST_SERIAL_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .expect("test serialization lock poisoned")
}

#[test]
fn continue_rejects_wrong_controller_thread_and_generation() {
    let tid = 101;
    for (reason, expected) in [
        (StopReason::Interrupted, true),
        (StopReason::GroupStop, false),
        (StopReason::Signal(Signal::SIGSTOP), false),
    ] {
        assert_eq!(
            ThreadStopped::new_with_reason(native_tid(tid), 1, 1, reason).is_interrupt_stop(),
            expected
        );
    }
    let mut controller = ProcessController::new(tid);
    controller.threads.insert(
        tid,
        ThreadState::Stopped {
            reason: StopReason::Interrupted,
            generation: 7,
        },
    );

    let invalid_tokens = [
        ThreadStopped::new(native_tid(tid), 7, controller.controller_id.wrapping_add(1)),
        ThreadStopped::new(native_tid(tid + 1), 7, controller.controller_id),
        ThreadStopped::new(native_tid(tid), 8, controller.controller_id),
    ];
    for token in invalid_tokens {
        assert!(matches!(
            controller.continue_thread(token, None),
            Err(Error::StaleThreadStopToken { .. })
        ));
    }
    assert!(matches!(
        controller.threads.get(&tid),
        Some(ThreadState::Stopped { generation: 7, .. })
    ));

    controller.threads.clear();
}

fn can_ptrace() -> bool {
    if let Ok(scope) = std::fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope") {
        if let Ok(level) = scope.trim().parse::<i32>() {
            return level <= 1;
        }
    }
    true
}

struct ChildGuard {
    child: Child,
}

impl ChildGuard {
    fn spawn_sleep() -> Self {
        let child = Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .expect("failed to spawn sleep fixture");
        Self { child }
    }

    fn pid(&self) -> i32 {
        i32::try_from(self.child.id()).expect("child pid should fit in i32")
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn tracer_pid(pid: i32) -> i32 {
    let status =
        std::fs::read_to_string(format!("/proc/{pid}/status")).expect("read child process status");
    status
        .lines()
        .find_map(|line| line.strip_prefix("TracerPid:"))
        .expect("process status should contain TracerPid")
        .trim()
        .parse()
        .expect("TracerPid should be numeric")
}

fn assert_stop_timeout(err: Error, tid: i32) {
    match err {
        Error::OperationTimedOut { operation, target } => {
            assert_eq!(operation, "wait for PTRACE_INTERRUPT");
            assert_eq!(target, format!("thread {tid}"));
        }
        other => panic!("expected stop timeout error, got {other:?}"),
    }
}

/// Shared setup: spawn a sleep child, seize it, inject a simulated slow
/// stop, and verify the first stop_thread call times out. Returns the
/// fixture guard (keeps child alive), the controller, and the pid.
fn setup_slow_stop_fixture() -> Option<(ChildGuard, ProcessController, i32)> {
    if !can_ptrace() {
        eprintln!("Skipping test: ptrace not available (check ptrace_scope)");
        return None;
    }

    let fixture = ChildGuard::spawn_sleep();
    let pid = fixture.pid();
    let mut controller = ProcessController::new(pid);
    controller
        .seize_all_threads()
        .expect("failed to seize sleep fixture threads");

    controller.set_pending_stop_delay_for_test(pid, STOP_WAIT_TIMEOUT + Duration::from_millis(25));

    let err = controller
        .stop_thread(native_tid(pid))
        .expect_err("first stop should time out under simulated slow delivery");
    assert_stop_timeout(err, pid);

    Some((fixture, controller, pid))
}

#[test]
fn simulated_slow_stop_times_out_then_second_stop_recovers() {
    let _serial = test_serial_guard();
    let Some((_fixture, mut controller, pid)) = setup_slow_stop_fixture() else {
        return;
    };

    let token = controller
        .stop_thread(native_tid(pid))
        .expect("second stop should recover the late stop");
    assert_eq!(token.tid(), native_tid(pid));
    assert_eq!(
        token.generation(),
        1,
        "late-stop recovery should reuse original interrupt generation"
    );
    assert!(matches!(
        controller.threads.get(&pid),
        Some(ThreadState::Stopped {
            reason: StopReason::Interrupted,
            ..
        })
    ));

    controller
        .continue_thread(token, None)
        .expect("recovered late stop should still be resumable");
}

#[test]
fn deferred_stop_reuses_the_queued_interrupt() {
    let _serial = test_serial_guard();
    if !can_ptrace() {
        return;
    }

    let fixture = ChildGuard::spawn_sleep();
    let pid = fixture.pid();
    let mut controller = ProcessController::new(pid);
    controller.seize_all_threads().expect("seize child");
    controller.set_pending_stop_delay_for_test(pid, STOP_WAIT_TIMEOUT + Duration::from_millis(25));

    assert!(matches!(
        controller.stop_thread_deferred(native_tid(pid)),
        Ok(DeferredThreadStop::Pending(1))
    ));
    assert!(matches!(
        controller.stop_thread_deferred(native_tid(pid)),
        Ok(DeferredThreadStop::Pending(1))
    ));
    assert_eq!(controller.next_stop_generation, 2);

    controller.test_stop_delay.remove(&pid);
    let DeferredThreadStop::Stopped(stopped) = controller
        .stop_thread_deferred(native_tid(pid))
        .expect("late stop should become ready")
    else {
        panic!("late stop was still pending");
    };
    assert_eq!(stopped.stop_id(), 1);
    controller
        .continue_thread(stopped, None)
        .expect("resume child");
}

#[test]
fn queued_stop_returns_without_waiting_for_the_stop() {
    let _serial = test_serial_guard();
    if !can_ptrace() {
        return;
    }

    let fixture = ChildGuard::spawn_sleep();
    let pid = fixture.pid();
    let mut controller = ProcessController::new(pid);
    controller.seize_all_threads().expect("seize child");
    controller.set_pending_stop_delay_for_test(pid, Duration::from_micros(500));

    assert!(matches!(
        controller.queue_thread_stop(native_tid(pid)),
        Ok(DeferredThreadStop::Pending(1))
    ));
    assert_eq!(controller.next_stop_generation, 2);

    controller.test_stop_delay.remove(&pid);
    let stopped = controller
        .stop_thread(native_tid(pid))
        .expect("queued stop should become ready");
    assert_eq!(stopped.stop_id(), 1);
    controller
        .continue_thread(stopped, None)
        .expect("resume child");
}

#[test]
fn release_outstanding_stops_resumes_a_late_stop() {
    let _serial = test_serial_guard();
    let Some((_fixture, mut controller, pid)) = setup_slow_stop_fixture() else {
        return;
    };
    controller.test_stop_delay.remove(&pid);
    controller
        .release_outstanding_stops()
        .expect("release late stop");

    assert!(matches!(
        controller.threads.get(&pid),
        Some(ThreadState::Running { generation: 1 })
    ));
}

#[test]
fn stopped_thread_guard_preserves_explicit_signal_on_retry() {
    let _serial = test_serial_guard();
    if !can_ptrace() {
        eprintln!("Skipping test: ptrace not available (check ptrace_scope)");
        return;
    }

    let fixture = ChildGuard::spawn_sleep();
    let pid = fixture.pid();
    let mut controller = ProcessController::new(pid);
    controller
        .seize_all_threads()
        .expect("failed to seize sleep fixture threads");
    controller.set_continue_errno_for_test(pid, nix::errno::Errno::EPERM);

    let error = controller
        .stop_thread_scoped(native_tid(pid))
        .expect("thread should stop")
        .resume(Some(Signal::SIGCONT))
        .expect_err("injected resume failure should be returned");

    assert!(error.to_string().contains("continue thread"));
    assert_eq!(error.os_error_code(), Some(libc::EPERM));
    assert_eq!(
        controller.test_continue_calls,
        vec![(pid, Some(Signal::SIGCONT)), (pid, Some(Signal::SIGCONT))]
    );
    assert!(matches!(
        controller.threads.get(&pid),
        Some(ThreadState::Running { .. })
    ));
}

#[test]
fn simulated_slow_stop_timeout_then_drain_recovers_late_stop() {
    let _serial = test_serial_guard();
    let Some((_fixture, mut controller, pid)) = setup_slow_stop_fixture() else {
        return;
    };

    std::thread::sleep(Duration::from_millis(50));
    controller
        .drain_events()
        .expect("drain should claim late stop instead of resuming it");

    let token = controller
        .stop_thread(native_tid(pid))
        .expect("second stop should reuse stop claimed by drain");
    assert_eq!(token.tid(), native_tid(pid));
    assert_eq!(token.generation(), 1);
    assert!(matches!(
        controller.threads.get(&pid),
        Some(ThreadState::Stopped {
            reason: StopReason::Interrupted,
            ..
        })
    ));

    controller
        .continue_thread(token, None)
        .expect("drain-recovered stop should be resumable");
}

#[test]
fn simulated_slow_stop_timeout_does_not_break_detach() {
    let _serial = test_serial_guard();
    let Some((_fixture, mut controller, _pid)) = setup_slow_stop_fixture() else {
        return;
    };

    controller
        .detach_all()
        .expect("detach should recover once delayed stop becomes visible");
    assert_eq!(
        controller.threads.len(),
        0,
        "all traced threads should be gone after detach"
    );
}

#[test]
fn request_stop_if_running_on_missing_tid_returns_not_found() {
    let _serial = test_serial_guard();
    if !can_ptrace() {
        eprintln!("Skipping test: ptrace not available (check ptrace_scope)");
        return;
    }

    let fixture = ChildGuard::spawn_sleep();
    let pid = fixture.pid();
    let mut controller = ProcessController::new(pid);

    // Call request_stop_if_running on a tid that was never seized.
    let result = controller.request_stop_if_running(pid);
    assert!(
        matches!(result, Err(Error::ThreadNotFound { .. })),
        "request_stop_if_running on unseized tid should return ThreadNotFound, got: {result:?}"
    );
}

#[test]
fn detach_all_with_already_stopped_thread() {
    let _serial = test_serial_guard();
    if !can_ptrace() {
        eprintln!("Skipping test: ptrace not available (check ptrace_scope)");
        return;
    }

    let fixture = ChildGuard::spawn_sleep();
    let pid = fixture.pid();
    let mut controller = ProcessController::new(pid);
    controller
        .seize_all_threads()
        .expect("failed to seize threads");

    // Stop the thread normally (no simulated delay).
    let token = controller
        .stop_thread(native_tid(pid))
        .expect("stop_thread should succeed");
    assert_eq!(token.tid(), native_tid(pid));
    assert_ne!(tracer_pid(pid), 0, "child should be ptrace-attached");

    // Thread is now Stopped. detach_all should detach in a single
    // pass without any wait_for_owned_stop call.
    controller
        .detach_all()
        .expect("detach_all with Stopped thread should succeed");
    assert_eq!(
        controller.threads.len(),
        0,
        "thread map should be empty after detach"
    );
    assert_eq!(tracer_pid(pid), 0, "PTRACE_DETACH should release the child");
}

#[test]
fn timed_detach_falls_back_to_final_detach_pass() {
    let _serial = test_serial_guard();
    if !can_ptrace() {
        eprintln!("Skipping test: ptrace not available (check ptrace_scope)");
        return;
    }

    let fixture = ChildGuard::spawn_sleep();
    let pid = fixture.pid();
    let mut controller = ProcessController::new(pid);
    controller
        .seize_all_threads()
        .expect("failed to seize sleep fixture threads");
    controller.set_pending_stop_delay_for_test(
        pid,
        STOP_WAIT_TIMEOUT + DETACH_WAIT_TIMEOUT + Duration::from_millis(50),
    );

    let err = controller
        .stop_thread(native_tid(pid))
        .expect_err("first stop should time out under simulated slow delivery");
    assert_stop_timeout(err, pid);

    controller.detach_all_best_effort();
    assert_eq!(
        controller.threads.len(),
        0,
        "final detach pass should keep retrying until the late stop becomes detachable"
    );
    assert!(
        !controller.detach_timed_out,
        "successful final detach retry should clear the timed-out flag"
    );
}

#[test]
fn timed_try_detach_does_not_force_second_full_wait() {
    let _serial = test_serial_guard();
    if !can_ptrace() {
        eprintln!("Skipping test: ptrace not available (check ptrace_scope)");
        return;
    }

    let fixture = ChildGuard::spawn_sleep();
    let pid = fixture.pid();
    let mut controller = ProcessController::new(pid);
    controller
        .seize_all_threads()
        .expect("failed to seize sleep fixture threads");
    controller.set_pending_stop_delay_for_test(pid, Duration::from_secs(1));

    let err = controller
        .stop_thread(native_tid(pid))
        .expect_err("first stop should time out under simulated slow delivery");
    assert_stop_timeout(err, pid);

    let err = controller
        .detach_all()
        .expect_err("timed detach should fail before the delayed stop becomes visible");
    assert!(matches!(
        err,
        Error::OperationTimedOut {
            operation: "detach threads",
            ..
        }
    ));

    let second_started_at = Instant::now();
    controller.detach_all_best_effort();
    assert!(
        second_started_at.elapsed() < DETACH_FINAL_RETRY_TIMEOUT + Duration::from_millis(75),
        "best-effort detach should not pay a second full convergence wait"
    );
    assert_eq!(
        controller.threads.len(),
        1,
        "best-effort detach should keep timed-out threads tracked for a later retry"
    );
    assert!(
        controller.detach_timed_out,
        "final retry timeout should remain armed while threads are still tracked"
    );

    std::thread::sleep(Duration::from_millis(450));
    controller.detach_all_best_effort();
    assert_eq!(
        controller.threads.len(),
        0,
        "a later final detach retry should recover the delayed stop"
    );
    assert!(
        !controller.detach_timed_out,
        "successful later retry should clear the timed-out flag"
    );
}

#[test]
fn final_detach_pass_stops_and_detaches_running_threads() {
    let _serial = test_serial_guard();
    if !can_ptrace() {
        eprintln!("Skipping test: ptrace not available (check ptrace_scope)");
        return;
    }

    let fixture = ChildGuard::spawn_sleep();
    let pid = fixture.pid();
    let mut controller = ProcessController::new(pid);
    controller
        .seize_all_threads()
        .expect("failed to seize sleep fixture threads");

    controller.detach_timed_out = true;
    controller.detach_all_best_effort();

    assert_eq!(
        controller.threads.len(),
        0,
        "final detach pass should interrupt and detach running threads instead of dropping them"
    );
    assert!(
        !controller.detach_timed_out,
        "successful final detach pass should clear the timed-out flag"
    );
}

#[test]
fn detach_single_thread_keeps_live_thread_on_ambiguous_esrch() {
    let _serial = test_serial_guard();
    if !can_ptrace() {
        eprintln!("Skipping test: ptrace not available (check ptrace_scope)");
        return;
    }

    let fixture = ChildGuard::spawn_sleep();
    let pid = fixture.pid();
    let mut controller = ProcessController::new(pid);
    controller
        .seize_all_threads()
        .expect("failed to seize sleep fixture threads");

    controller
        .threads
        .insert(pid, ThreadState::PendingStop { generation: 1 });
    controller.set_detach_errno_for_test(pid, nix::errno::Errno::ESRCH);

    let made_progress = controller.detach_single_thread(pid);
    assert!(
        !made_progress,
        "ambiguous ESRCH should keep the live thread tracked"
    );
    assert_eq!(
        controller.threads.len(),
        1,
        "live threads must stay tracked after ambiguous detach failures"
    );
    assert!(std::fs::metadata(format!("/proc/{pid}/task/{pid}")).is_ok());

    controller
        .threads
        .insert(pid, ThreadState::Running { generation: 0 });
    controller
        .detach_all()
        .expect("controller should still be able to detach the live thread later");
    assert_eq!(controller.threads.len(), 0);
}

#[test]
fn detach_all_removes_threads_reaped_during_initial_drain() {
    let _serial = test_serial_guard();
    if !can_ptrace() {
        eprintln!("Skipping test: ptrace not available (check ptrace_scope)");
        return;
    }

    let fixture = ChildGuard::spawn_sleep();
    let pid = fixture.pid();
    let mut controller = ProcessController::new(pid);
    controller
        .seize_all_threads()
        .expect("failed to seize sleep fixture threads");

    let killed = unsafe { libc::kill(pid, libc::SIGKILL) };
    assert_eq!(killed, 0, "failed to kill sleep fixture");
    std::thread::sleep(Duration::from_millis(25));

    controller
        .detach_all()
        .expect("initial drain should reap the exiting tracee");
    assert_eq!(controller.threads.len(), 0);
}
