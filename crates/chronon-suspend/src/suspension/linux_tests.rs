use super::*;
use std::io::{BufRead, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, MutexGuard, OnceLock};

static TEST_SERIAL_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

impl ProcessController {
    fn set_pending_stop_delay_for_test(&mut self, tid: i32, delay: Duration) {
        self.test_stop_delay
            .insert(tid, Some(Instant::now() + delay));
    }

    fn stop_is_delayed(&self, tid: i32) -> bool {
        self.test_stop_delay
            .get(&tid)
            .is_some_and(|until| until.is_none_or(|until| Instant::now() < until))
    }

    pub(super) fn waitpid_observed_tid(
        &self,
        tid: i32,
        flags: Option<WaitPidFlag>,
    ) -> nix::Result<WaitStatus> {
        if self.stop_is_delayed(tid) {
            return Ok(WaitStatus::StillAlive);
        }
        waitpid_tid_only(Pid::from_raw(tid), flags)
    }

    pub(super) fn getsiginfo_observed_tid(&self, tid: i32) -> nix::Result<libc::siginfo_t> {
        if self.stop_is_delayed(tid) {
            return Err(nix::errno::Errno::ESRCH);
        }
        ptrace::getsiginfo(Pid::from_raw(tid))
    }
}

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

fn thread_cpu_time() -> Duration {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: time is writable and the clock measures the calling thread.
    let result = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) };
    assert_eq!(result, 0, "read thread CPU time");
    Duration::new(
        time.tv_sec.try_into().unwrap(),
        time.tv_nsec.try_into().unwrap(),
    )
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

#[test]
fn drained_owned_stops_use_the_requested_thread_and_generation() {
    let tid = 101;
    let wait_pid = Pid::from_raw(202);
    let mut controller = ProcessController::new(tid);
    for (status, expected_reason) in [
        (
            WaitStatus::PtraceEvent(wait_pid, Signal::SIGTRAP, PTRACE_EVENT_STOP),
            StopReason::Interrupted,
        ),
        (
            WaitStatus::Stopped(wait_pid, Signal::SIGTRAP),
            StopReason::Signal(Signal::SIGTRAP),
        ),
        (
            WaitStatus::Stopped(wait_pid, Signal::SIGUSR1),
            StopReason::Signal(Signal::SIGUSR1),
        ),
        (
            WaitStatus::PtraceEvent(wait_pid, Signal::SIGTRAP, libc::PTRACE_EVENT_EXEC),
            StopReason::Trap,
        ),
    ] {
        controller
            .threads
            .insert(tid, ThreadState::PendingStop { generation: 7 });
        controller.dispatch_drain_status(tid, status).unwrap();
        let Some(ThreadState::Stopped { reason, generation }) = controller.threads.get(&tid) else {
            panic!("drain did not claim the pending stop");
        };
        assert_eq!(*generation, 7);
        assert!(matches!(
            (reason, expected_reason),
            (StopReason::Interrupted, StopReason::Interrupted)
                | (StopReason::Trap, StopReason::Trap)
                | (
                    StopReason::Signal(Signal::SIGTRAP),
                    StopReason::Signal(Signal::SIGTRAP)
                )
                | (
                    StopReason::Signal(Signal::SIGUSR1),
                    StopReason::Signal(Signal::SIGUSR1)
                )
        ));
        assert_eq!(controller.threads.len(), 1);
    }
    controller.threads.clear();

    controller
        .threads
        .insert(0, ThreadState::PendingStop { generation: 9 });
    assert!(controller
        .dispatch_drain_status(0, WaitStatus::Stopped(wait_pid, Signal::SIGTRAP))
        .is_err());
    assert!(matches!(
        controller.threads.get(&0),
        Some(ThreadState::Stopped { generation: 9, .. })
    ));
    controller.threads.clear();
}

#[test]
fn drained_terminal_status_uses_the_wait_pid() {
    let tid = 101;
    let root_tid = 202;
    let mut controller = ProcessController::new(root_tid);
    controller
        .threads
        .insert(tid, ThreadState::Running { generation: 0 });
    controller
        .threads
        .insert(root_tid, ThreadState::Running { generation: 0 });

    controller
        .dispatch_drain_status(tid, WaitStatus::Exited(Pid::from_raw(root_tid), 17))
        .unwrap();

    assert_eq!(controller.root_process_exit, Some(ProcessExit::Exited(17)));
    assert!(controller.threads.contains_key(&tid));
    assert!(!controller.threads.contains_key(&root_tid));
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

fn check_exec_generation(drain: bool) {
    if !can_ptrace() {
        return;
    }
    let _serial = test_serial_guard();
    let mut fixture = ChildGuard {
        child: Command::new("/bin/sh")
            .args(["-c", "printf 'ready\\n'; read token; exec /bin/sleep 30"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    };
    let mut ready = String::new();
    std::io::BufReader::new(fixture.child.stdout.take().unwrap())
        .read_line(&mut ready)
        .unwrap();
    assert_eq!(ready, "ready\n");
    let pid = fixture.pid();
    let mut controller = ProcessController::new(pid);
    controller.seize_all_threads().unwrap();
    assert_eq!(controller.exec_generation(), 0);
    fixture
        .child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"exec\n")
        .unwrap();
    // The executable changes while the exec event holds the child stopped.
    // No controller drain runs before the selected path consumes that event.
    let deadline = Instant::now() + Duration::from_secs(3);
    while std::fs::read_link(format!("/proc/{pid}/exe"))
        .ok()
        .is_none_or(|path| path.file_name() != Some(std::ffi::OsStr::new("sleep")))
    {
        assert!(Instant::now() < deadline, "child did not execute sleep");
        std::thread::yield_now();
    }
    if drain {
        while controller.exec_generation() == 0 {
            controller.drain_events().unwrap();
            assert!(Instant::now() < deadline, "exec event did not arrive");
            std::thread::yield_now();
        }
    } else {
        let stopped = controller.stop_thread(native_tid(pid)).unwrap();
        controller.continue_thread(stopped, None).unwrap();
    }
    assert_eq!(controller.exec_generation(), 1);
    controller.drain_events().unwrap();
    assert_eq!(controller.exec_generation(), 1);
    controller.detach().unwrap();
}

#[test]
fn exec_generation_survives_event_drain() {
    check_exec_generation(true);
}

#[test]
fn exec_generation_survives_thread_stop_wait() {
    check_exec_generation(false);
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
        let deadline = Instant::now() + Duration::from_secs(3);
        while std::fs::read_link(format!("/proc/{}/exe", child.id()))
            .ok()
            .is_none_or(|path| path.file_name() != Some(std::ffi::OsStr::new("sleep")))
        {
            assert!(Instant::now() < deadline, "sleep fixture did not exec");
            std::thread::yield_now();
        }
        wait_for_task_state(i32::try_from(child.id()).unwrap(), b'S');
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

#[test]
#[ignore]
fn thread_exit_fixture() {
    if std::env::var_os("CHRONON_THREAD_EXIT_FIXTURE").is_none() {
        return;
    }

    extern "C" fn exit_thread(_: libc::c_int) {
        // SAFETY: SYS_exit terminates only the signal-receiving thread. The
        // fixture uses it to leave its workers alive after the leader exits.
        unsafe { libc::syscall(libc::SYS_exit, 0) };
    }
    // SAFETY: this handler is installed only in the dedicated fixture process.
    assert_ne!(
        unsafe {
            libc::signal(
                libc::SIGUSR1,
                exit_thread as *const () as libc::sighandler_t,
            )
        },
        libc::SIG_ERR
    );

    let worker = std::thread::spawn(|| {
        println!("CHRONON_WORKER_TID={}", nix::unistd::gettid().as_raw());
        std::io::stdout().flush().unwrap();
        std::io::stdin().read_exact(&mut [0]).unwrap();
    });
    worker.join().unwrap();
    std::io::stdin().read_exact(&mut [0]).unwrap();
    std::process::exit(0);
}

fn spawn_thread_exit_fixture() -> (ChildGuard, i32) {
    let child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "suspension::linux::tests::thread_exit_fixture",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("CHRONON_THREAD_EXIT_FIXTURE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn thread-exit fixture");
    let mut fixture = ChildGuard { child };
    let output = fixture.child.stdout.take().unwrap();
    let worker = std::io::BufReader::new(output)
        .lines()
        .find_map(|line| {
            line.unwrap()
                .split_once("CHRONON_WORKER_TID=")
                .map(|(_, tid)| tid.parse().unwrap())
        })
        .expect("fixture should report its worker TID");
    (fixture, worker)
}

struct ZombieWorkerFixture {
    controller: ProcessController,
    _child: ChildGuard,
    worker: i32,
}

impl ZombieWorkerFixture {
    fn new() -> Self {
        let (mut child, worker) = spawn_thread_exit_fixture();
        let mut controller = ProcessController::new(child.pid());
        controller
            .seize_all_threads()
            .expect("seize fixture threads");
        child.child.stdin.as_mut().unwrap().write_all(b"x").unwrap();
        wait_for_task_state(worker, b'Z');

        // Hide the terminal wait while procfs reports Z. This deterministically
        // recreates the race after a nonblocking wait returns StillAlive.
        controller.test_stop_delay.insert(worker, None);
        controller
            .threads
            .insert(worker, ThreadState::PendingStop { generation: 7 });
        Self {
            controller,
            _child: child,
            worker,
        }
    }

    fn reap_worker(&mut self) {
        let worker = self.worker;
        self.controller.test_stop_delay.remove(&worker);
        self.controller.drain_events().expect("reap zombie worker");
        assert!(!self.controller.threads.contains_key(&worker));
        assert_eq!(
            waitpid_tid_only(
                Pid::from_raw(worker),
                Some(WaitPidFlag::__WALL | WaitPidFlag::WNOHANG)
            ),
            Err(nix::errno::Errno::ECHILD)
        );
    }
}

impl Drop for ZombieWorkerFixture {
    fn drop(&mut self) {
        self.controller.test_stop_delay.remove(&self.worker);
        // Reap even a worker forgotten by a regressed controller, so a failed
        // assertion cannot leave its leader waiting for tracer cleanup.
        let _ = waitpid_tid_only(Pid::from_raw(self.worker), Some(WaitPidFlag::__WALL));
    }
}

#[test]
fn timed_out_zombie_worker_remains_owned_until_reaped() {
    let _serial = test_serial_guard();
    if !can_ptrace() {
        return;
    }
    let mut fixture = ZombieWorkerFixture::new();
    let worker = fixture.worker;
    assert!(matches!(
        fixture
            .controller
            .wait_for_owned_stop(worker, 7, DEFERRED_STOP_WAIT_TIMEOUT),
        Ok(DeferredThreadStop::Pending(7))
    ));
    assert!(fixture.controller.has_outstanding_stop(native_tid(worker)));

    fixture.reap_worker();
}

#[test]
fn detach_esrch_keeps_zombie_worker_until_reaped() {
    let _serial = test_serial_guard();
    if !can_ptrace() {
        return;
    }
    let mut fixture = ZombieWorkerFixture::new();
    let worker = fixture.worker;
    fixture
        .controller
        .set_detach_errno_for_test(worker, nix::errno::Errno::ESRCH);
    assert!(!fixture.controller.detach_single_thread(worker));
    assert!(fixture.controller.has_outstanding_stop(native_tid(worker)));

    fixture.reap_worker();
}

#[test]
fn zombie_leader_does_not_prevent_sampling_or_reaping_workers() {
    let _serial = test_serial_guard();
    if !can_ptrace() {
        return;
    }
    let (mut fixture, worker) = spawn_thread_exit_fixture();
    let pid = fixture.pid();
    let mut controller = ProcessController::new(pid);
    controller
        .seize_all_threads()
        .expect("seize fixture threads");
    // SAFETY: pid names our live child. Target its leader so the fixture's
    // signal handler exits that thread without terminating the workers.
    assert_eq!(
        unsafe { libc::syscall(libc::SYS_tgkill, pid, pid, libc::SIGUSR1) },
        0
    );
    let deadline = Instant::now() + Duration::from_secs(1);
    while !thread_is_zombie(pid, pid) {
        controller
            .drain_events()
            .expect("deliver leader exit signal");
        assert!(Instant::now() < deadline, "leader did not exit");
        std::thread::yield_now();
    }
    controller
        .threads
        .insert(pid, ThreadState::PendingStop { generation: 7 });
    assert!(matches!(
        controller.wait_for_owned_stop(pid, 7, DEFERRED_STOP_WAIT_TIMEOUT),
        Err(Error::ThreadNotFound { .. })
    ));
    assert!(!controller.threads.contains_key(&pid));
    let stopped = controller
        .stop_thread(native_tid(worker))
        .expect("stop live worker");
    controller
        .continue_thread(stopped, None)
        .expect("resume live worker");

    fixture
        .child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"xy")
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    while !controller.threads.is_empty() || controller.root_process_exit.is_none() {
        controller.drain_events().expect("reap fixture threads");
        assert!(Instant::now() < deadline, "fixture was not reaped");
        std::thread::yield_now();
    }
    assert_eq!(controller.root_process_exit, Some(ProcessExit::Exited(0)));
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

fn wait_for_task_state(pid: i32, expected: u8) {
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline {
        let state = std::fs::read(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| chronon_process::state::proc_stat_state(&stat));
        if state == Some(expected) {
            return;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    panic!(
        "child {pid} did not enter task state {}",
        char::from(expected)
    );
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

#[test]
fn seize_exited_thread_is_not_a_permission_error() {
    let _serial = test_serial_guard();
    let mut fixture = ChildGuard::spawn_sleep();
    let pid = fixture.pid();
    fixture.child.kill().expect("kill child");
    nix::sys::wait::waitid(
        nix::sys::wait::Id::Pid(Pid::from_raw(pid)),
        WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT,
    )
    .expect("wait for child exit without reaping");

    let mut controller = ProcessController::new(pid);
    let outcome = controller
        .seize_one_thread(pid)
        .expect("skip exited thread");
    assert!(matches!(outcome, SeizeOutcome::Gone));
    assert!(controller.threads.is_empty());
    assert!(matches!(
        controller.stop_thread_deferred(native_tid(pid)),
        Err(Error::ThreadNotFound { tid }) if tid == native_tid(pid)
    ));
    assert!(matches!(
        controller.queue_thread_stop(native_tid(pid)),
        Err(Error::ThreadNotFound { tid }) if tid == native_tid(pid)
    ));
    assert!(matches!(
        controller.seize_all_threads(),
        Err(Error::Process(chronon_process::Error::ProcessNotFound { pid: exited }))
            if exited == pid
    ));
}

#[test]
fn seize_live_traced_thread_preserves_permission_error() {
    let _serial = test_serial_guard();
    let fixture = ChildGuard::spawn_sleep();
    let pid = fixture.pid();
    let mut owner = ProcessController::new(pid);
    owner.seize_all_threads().expect("seize child");

    let mut other = ProcessController::new(pid);
    assert!(matches!(
        other.seize_one_thread(pid),
        Err(Error::Process(chronon_process::Error::PermissionDenied {
            cause: chronon_process::PermissionDeniedCause::Denied,
            ..
        }))
    ));
    assert!(other
        .stop_thread_deferred(native_tid(pid))
        .unwrap_err()
        .is_permission_denied());
    assert!(other
        .queue_thread_stop(native_tid(pid))
        .unwrap_err()
        .is_permission_denied());
    assert!(other.threads.is_empty());
    assert_eq!(tracer_pid(pid), nix::unistd::gettid().as_raw());
    owner.detach().expect("detach child");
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

    // Keep the event hidden until the timeout has been observed, regardless of scheduling.
    controller.test_stop_delay.insert(pid, None);

    let stop_result = controller.stop_thread(native_tid(pid));
    controller.test_stop_delay.remove(&pid);
    let err = stop_result.expect_err("first stop should time out under simulated slow delivery");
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
fn deferred_stop_seizes_an_untracked_task_without_discovery() {
    let _serial = test_serial_guard();
    if !can_ptrace() {
        return;
    }

    let fixture = ChildGuard::spawn_sleep();
    let pid = fixture.pid();
    let unrelated = ChildGuard::spawn_sleep();
    let mut controller = ProcessController::new(pid);
    let discover_at = Instant::now() + Duration::from_secs(60);
    controller.next_thread_discovery = Some(discover_at);
    assert!(matches!(
        controller.queue_thread_stop(native_tid(unrelated.pid())),
        Err(Error::ThreadNotFound { .. })
    ));
    assert_eq!(tracer_pid(unrelated.pid()), 0);

    controller.set_pending_stop_delay_for_test(pid, Duration::from_secs(60));
    assert!(matches!(
        controller.queue_thread_stop(native_tid(pid)),
        Ok(DeferredThreadStop::Pending(1))
    ));
    assert!(matches!(
        controller.stop_thread_deferred(native_tid(pid)),
        Ok(DeferredThreadStop::Pending(1))
    ));
    assert_eq!(controller.next_stop_generation, 2);
    assert_eq!(controller.next_thread_discovery, Some(discover_at));

    controller.test_stop_delay.remove(&pid);
    let stopped = controller
        .stop_thread(native_tid(pid))
        .expect("newly seized task should stop");
    assert!(matches!(
        controller.stop_thread_deferred(native_tid(pid)),
        Ok(DeferredThreadStop::Stopped(token)) if token.stop_id() == stopped.stop_id()
    ));
    assert_eq!(controller.next_stop_generation, 2);
    controller
        .continue_thread(stopped, None)
        .expect("resume task");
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
    let stopped = controller
        .stop_thread(native_tid(pid))
        .expect("late stop should become ready");
    assert_eq!(stopped.stop_id(), 1);
    controller
        .continue_thread(stopped, None)
        .expect("resume child");
}

#[test]
fn queued_stop_preserves_generation_until_ready() {
    let _serial = test_serial_guard();
    if !can_ptrace() {
        return;
    }

    let fixture = ChildGuard::spawn_sleep();
    let pid = fixture.pid();
    let mut controller = ProcessController::new(pid);
    controller.seize_all_threads().expect("seize child");
    controller.test_stop_delay.insert(pid, None);

    let queued = controller.queue_thread_stop(native_tid(pid));
    let next_generation = controller.next_stop_generation;
    controller.test_stop_delay.remove(&pid);
    assert!(matches!(queued, Ok(DeferredThreadStop::Pending(1))));
    assert_eq!(next_generation, 2);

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
    controller
        .release_outstanding_stops()
        .expect("release late stop");

    assert!(matches!(
        controller.threads.get(&pid),
        Some(ThreadState::Running { generation: 1 })
    ));
}

#[test]
fn paused_cleanup_drains_an_unsolicited_signal_stop() {
    let _serial = test_serial_guard();
    if !can_ptrace() {
        eprintln!("Skipping test: ptrace not available (check ptrace_scope)");
        return;
    }

    let fixture = ChildGuard::spawn_sleep();
    let pid = fixture.pid();
    let mut controller = ProcessController::new(pid);
    controller.seize_all_threads().expect("seize child");

    // SAFETY: pid names the live child fixture and SIGWINCH is a valid signal.
    let signal_result = unsafe { libc::kill(pid, libc::SIGWINCH) };
    assert_eq!(
        signal_result,
        0,
        "signal child: {}",
        std::io::Error::last_os_error()
    );
    wait_for_task_state(pid, b't');

    controller
        .release_outstanding_stops()
        .expect("check requested stops only");
    assert!(matches!(
        controller.threads.get(&pid),
        Some(ThreadState::Running { .. })
    ));
    wait_for_task_state(pid, b't');

    controller
        .drain_and_release_outstanding_stops()
        .expect("drain and resume signal stop");

    // Running was already the controller's state before cleanup. Check that
    // the kernel let the child return to sleep after the ignored SIGWINCH.
    wait_for_task_state(pid, b'S');
    assert!(matches!(
        controller.threads.get(&pid),
        Some(ThreadState::Running { .. })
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
fn drop_cleanup_backs_off_until_a_late_stop() {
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
    controller.set_pending_stop_delay_for_test(pid, Duration::from_millis(500));
    assert!(matches!(
        controller.queue_thread_stop(native_tid(pid)),
        Ok(DeferredThreadStop::Pending(_))
    ));

    let cpu_before = thread_cpu_time();
    let started = Instant::now();
    controller.detach_all_on_drop();
    let elapsed = started.elapsed();
    let cpu = thread_cpu_time() - cpu_before;
    assert_eq!(
        controller.threads.len(),
        0,
        "drop cleanup should keep retrying until the late stop becomes detachable"
    );
    assert!(
        cpu < elapsed / 2,
        "drop cleanup should sleep between polls: {cpu:?} CPU over {elapsed:?} elapsed"
    );
}

#[test]
fn drop_cleanup_waits_for_a_pending_stop() {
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

    drop(controller);
    assert_eq!(
        tracer_pid(pid),
        0,
        "dropping the controller must wait for the delayed stop and detach it"
    );
}

#[test]
fn drop_cleanup_stops_and_detaches_running_threads() {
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

    controller.detach_all_on_drop();

    assert_eq!(
        controller.threads.len(),
        0,
        "drop cleanup should interrupt and detach running threads"
    );
}

#[test]
fn detach_preserves_signal_delivery() {
    let _serial = test_serial_guard();
    if !can_ptrace() {
        return;
    }

    for signal in [libc::SIGTERM, libc::SIGRTMIN()] {
        for consume_stop in [false, true] {
            let mut fixture = ChildGuard::spawn_sleep();
            let pid = fixture.pid();
            let mut controller = ProcessController::new(pid);
            controller.seize_all_threads().expect("seize child");
            // SAFETY: pid names the live child owned by fixture.
            assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
            wait_for_task_state(pid, b't');

            let consumed = consume_stop.then(|| {
                let mut status = 0;
                // SAFETY: status is writable and pid names our child. Use the
                // raw status because nix cannot decode real-time signals.
                let waited = unsafe { libc::waitpid(pid, &mut status, 0) };
                (waited, status)
            });
            let detached = controller.detach();
            let released = controller.threads.is_empty();
            let deadline = Instant::now() + Duration::from_secs(1);
            let exit = loop {
                let exit = controller.root_process_exit.or_else(|| {
                    fixture
                        .child
                        .try_wait()
                        .expect("check child exit")
                        .map(ProcessExit::from_exit_status)
                });
                if exit.is_some() || Instant::now() >= deadline {
                    break exit;
                }
                std::thread::sleep(Duration::from_millis(1));
            };
            // Kill and reap before asserting so a regression cannot hang Drop.
            drop(fixture);

            if let Some((waited, status)) = consumed {
                assert_eq!(waited, pid);
                assert!(libc::WIFSTOPPED(status));
                assert_eq!(libc::WSTOPSIG(status), signal);
            }
            detached.expect("detach with pending signal delivery");
            assert!(released, "detach must release the traced child");
            assert_eq!(exit, Some(ProcessExit::Signaled(signal)));
        }
    }
}

#[test]
fn detach_recovers_interrupt_stop_consumed_by_another_waiter() {
    let _serial = test_serial_guard();
    if !can_ptrace() {
        return;
    }

    let fixture = ChildGuard::spawn_sleep();
    let pid = fixture.pid();
    let mut controller = ProcessController::new(pid);
    controller.seize_all_threads().expect("seize child");
    controller
        .request_stop_if_running(pid)
        .expect("interrupt child");

    let status = waitpid_tid_only(Pid::from_raw(pid), None).expect("consume interrupt stop");
    let detached = controller.detach();
    let released = controller.threads.is_empty() && tracer_pid(pid) == 0;
    drop(fixture);

    assert_eq!(
        status,
        WaitStatus::PtraceEvent(Pid::from_raw(pid), Signal::SIGTRAP, PTRACE_EVENT_STOP)
    );
    detached.expect("detach after another waiter consumed the interrupt");
    assert!(released, "detach must release the traced child");
}

#[test]
fn detach_preserves_group_stop_consumed_by_another_waiter() {
    let _serial = test_serial_guard();
    if !can_ptrace() {
        return;
    }

    let fixture = ChildGuard::spawn_sleep();
    let pid = fixture.pid();
    let mut controller = ProcessController::new(pid);
    controller.seize_all_threads().expect("seize child");
    // SAFETY: pid names the live child owned by fixture.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);
    let signal_stop = waitpid_tid_only(Pid::from_raw(pid), None).expect("consume signal stop");
    ptrace::cont(Pid::from_raw(pid), Some(Signal::SIGSTOP)).expect("deliver SIGSTOP");
    let group_stop = waitpid_tid_only(Pid::from_raw(pid), None).expect("consume group stop");

    let detached = controller.detach();
    let released = controller.threads.is_empty() && tracer_pid(pid) == 0;
    if released {
        wait_for_task_state(pid, b'T');
    }
    drop(fixture);

    assert_eq!(
        signal_stop,
        WaitStatus::Stopped(Pid::from_raw(pid), Signal::SIGSTOP)
    );
    assert_eq!(
        group_stop,
        WaitStatus::PtraceEvent(Pid::from_raw(pid), Signal::SIGSTOP, PTRACE_EVENT_STOP)
    );
    detached.expect("detach after another waiter consumed the group stop");
    assert!(
        released,
        "detach must preserve the job-control stop without keeping ptrace ownership"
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

    // SAFETY: pid belongs to the live child owned by fixture.
    let killed = unsafe { libc::kill(pid, libc::SIGKILL) };
    assert_eq!(killed, 0, "failed to kill sleep fixture");
    std::thread::sleep(Duration::from_millis(25));

    controller
        .detach_all()
        .expect("initial drain should reap the exiting tracee");
    assert_eq!(controller.threads.len(), 0);
}

#[test]
fn thread_discovery_retries_a_transient_attach_failure_at_the_next_scan() {
    let _serial = test_serial_guard();
    if !can_ptrace() {
        return;
    }
    let (fixture, worker) = spawn_thread_exit_fixture();
    let mut controller = ProcessController::new(fixture.pid());
    controller.seize_one_thread(fixture.pid()).unwrap();
    controller.next_thread_discovery = Some(Instant::now());
    controller
        .test_seize_errno
        .insert(worker, nix::errno::Errno::EPERM);

    // Partial discovery must not interrupt samples of the attached leader.
    controller.drain_events().unwrap();
    assert!(controller.threads.contains_key(&fixture.pid()));
    assert!(!controller.threads.contains_key(&worker));
    controller.next_thread_discovery = Some(Instant::now());
    controller.drain_events().unwrap();
    assert!(controller.threads.contains_key(&worker));
    controller.detach().unwrap();
}

#[test]
fn task_scan_reports_directory_errors_and_refresh_continues_to_later_tasks() {
    let _serial = test_serial_guard();
    if !can_ptrace() {
        return;
    }
    for scan in [ThreadScan::Initial, ThreadScan::Refresh] {
        let (fixture, worker) = spawn_thread_exit_fixture();
        let mut controller = ProcessController::new(fixture.pid());
        controller.seize_one_thread(fixture.pid()).unwrap();
        // Inject the error before the real entries. A refresh must still try
        // later tasks, while the initial attach must report an incomplete scan.
        controller.test_task_read_errno = Some(libc::EIO);
        let continues_after_error = matches!(scan, ThreadScan::Refresh);
        assert!(controller.seize_untracked_threads(scan).is_err());
        assert_eq!(
            controller.threads.contains_key(&worker),
            continues_after_error
        );
        controller
            .seize_untracked_threads(ThreadScan::Refresh)
            .unwrap();
        assert!(controller.threads.contains_key(&worker));
        controller.detach().unwrap();
    }
}
