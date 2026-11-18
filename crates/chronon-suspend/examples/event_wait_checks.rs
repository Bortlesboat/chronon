//! Standalone Linux stop-wait scenarios.
//!
//! Build with the `bench-stop-wait` feature.
//! Error cases use the shared library from `support/event_fault_shim.c`.
//! Select a case with the first argument and its fault with `CHRONON_TEST_EVENT_FAULT`.
//! Set `LD_PRELOAD` to the path of that shared library.

#[cfg(target_os = "linux")]
mod linux {
    use chronon_suspend::{
        benchmark_drain_notification, benchmark_notification_wait,
        benchmark_with_notification_lease, configure_experimental_event_wait_child,
        enable_experimental_event_wait, experimental_event_wait_stats, DeferredThreadStop,
        ProcessController, ThreadId,
    };
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Barrier};
    use std::time::{Duration, Instant};

    fn mask_has(signal: i32) -> bool {
        let mut mask = unsafe { std::mem::zeroed::<libc::sigset_t>() };
        assert_eq!(
            unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, std::ptr::null(), &mut mask) },
            0
        );
        unsafe { libc::sigismember(&mask, signal) == 1 }
    }

    fn set_mask(signal: i32, blocked: bool) {
        let mut mask = unsafe { std::mem::zeroed::<libc::sigset_t>() };
        unsafe {
            libc::sigemptyset(&mut mask);
            libc::sigaddset(&mut mask, signal);
        }
        assert_eq!(
            unsafe {
                libc::pthread_sigmask(
                    if blocked {
                        libc::SIG_BLOCK
                    } else {
                        libc::SIG_UNBLOCK
                    },
                    &mask,
                    std::ptr::null_mut(),
                )
            },
            0
        );
    }

    fn pin_here() {
        let cpu = unsafe { libc::sched_getcpu() };
        assert!(cpu >= 0);
        pin_cpu(cpu as usize);
    }

    fn pin_cpu(cpu: usize) {
        let mut mask = unsafe { std::mem::zeroed::<libc::cpu_set_t>() };
        unsafe {
            libc::CPU_SET(cpu, &mut mask);
        }
        assert_eq!(
            unsafe { libc::sched_setaffinity(0, std::mem::size_of_val(&mask), &mask) },
            0
        );
    }

    struct OwnedChild(Child);
    impl OwnedChild {
        fn sleep() -> Self {
            Self::sleep_with_policy(false)
        }
        fn idle_sleep() -> Self {
            Self::sleep_with_policy(true)
        }
        fn sleep_with_policy(idle: bool) -> Self {
            Self::sleep_on(idle, None)
        }
        fn sleep_on(idle: bool, cpu: Option<usize>) -> Self {
            let mut command = Command::new("/bin/sleep");
            command.arg("20");
            configure_experimental_event_wait_child(&mut command);
            if let Some(cpu) = cpu {
                let mut mask = unsafe { std::mem::zeroed::<libc::cpu_set_t>() };
                unsafe {
                    libc::CPU_SET(cpu, &mut mask);
                    command.pre_exec(move || {
                        if libc::sched_setaffinity(0, std::mem::size_of_val(&mask), &mask) == 0 {
                            Ok(())
                        } else {
                            Err(std::io::Error::last_os_error())
                        }
                    });
                }
            }
            if idle {
                // Keep the real stop pending beyond the event wait's first yield.
                unsafe {
                    command.pre_exec(|| {
                        let policy = libc::sched_param { sched_priority: 0 };
                        if libc::sched_setscheduler(0, libc::SCHED_IDLE, &policy) == 0 {
                            Ok(())
                        } else {
                            Err(std::io::Error::last_os_error())
                        }
                    });
                }
            }
            Self(command.spawn().unwrap())
        }
        fn pid(&self) -> i32 {
            self.0.id() as i32
        }
    }
    impl Drop for OwnedChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn wait_stopped(pid: i32) {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
            if stat
                .rsplit_once(')')
                .unwrap()
                .1
                .trim_start()
                .starts_with('t')
            {
                return;
            }
            assert!(Instant::now() < deadline, "tracee did not stop");
            std::thread::yield_now();
        }
    }

    fn recover(ctl: &mut ProcessController, pid: i32, generation: u64) {
        let wait = ProcessController::benchmark_wait_function("event");
        let DeferredThreadStop::Stopped(token) =
            wait(ctl, pid, generation, Duration::from_millis(250)).unwrap()
        else {
            panic!("stop remained pending");
        };
        assert_eq!(token.stop_id(), generation);
        assert_eq!(token.tid(), ThreadId::try_from(pid).unwrap());
        assert!(token.is_interrupt_stop());
        ctl.continue_thread(token, None).unwrap();
    }

    extern "C" fn ignored_handler(_: libc::c_int) {}

    static INTERRUPTIONS: AtomicU64 = AtomicU64::new(0);
    extern "C" fn count_interruption(_: libc::c_int) {
        INTERRUPTIONS.fetch_add(1, Ordering::Relaxed);
    }

    fn two_cpus() -> (usize, usize) {
        let mut mask = unsafe { std::mem::zeroed::<libc::cpu_set_t>() };
        assert_eq!(
            unsafe { libc::sched_getaffinity(0, std::mem::size_of_val(&mask), &mut mask) },
            0
        );
        let cpus: Vec<_> = (0..libc::CPU_SETSIZE as usize)
            .filter(|cpu| unsafe { libc::CPU_ISSET(*cpu, &mask) })
            .collect();
        assert!(cpus.len() >= 2, "this stress case requires two CPUs");
        (cpus[0], cpus[1])
    }

    fn wait_for(mut condition: impl FnMut() -> bool, description: &str) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !condition() {
            assert!(Instant::now() < deadline, "{description}");
            std::thread::yield_now();
        }
    }

    fn hold_target_cpu(cpu: usize) -> (Arc<AtomicBool>, std::thread::JoinHandle<()>) {
        let release = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(AtomicBool::new(false));
        let worker_release = release.clone();
        let worker_ready = ready.clone();
        let helper = std::thread::spawn(move || {
            pin_cpu(cpu);
            worker_ready.store(true, Ordering::Release);
            let deadline = Instant::now() + Duration::from_secs(3);
            while !worker_release.load(Ordering::Acquire) && Instant::now() < deadline {
                std::hint::spin_loop();
            }
        });
        wait_for(|| ready.load(Ordering::Acquire), "CPU helper did not start");
        (release, helper)
    }

    fn active_event_and_fallback() {
        let (tracer_cpu, target_cpu) = two_cpus();
        pin_cpu(tracer_cpu);
        enable_experimental_event_wait().unwrap();
        let before = experimental_event_wait_stats();
        let ready = Arc::new(Barrier::new(3));
        let start_event = Arc::new(AtomicBool::new(false));
        let start_fallback = Arc::new(AtomicBool::new(false));
        let mut workers = Vec::new();
        for start in [start_event.clone(), start_fallback.clone()] {
            let ready = ready.clone();
            workers.push(std::thread::spawn(move || {
                pin_cpu(tracer_cpu);
                let child = OwnedChild::sleep_on(true, Some(target_cpu));
                let mut ctl = ProcessController::new(child.pid());
                ctl.seize_all_threads().unwrap();
                ready.wait();
                wait_for(|| start.load(Ordering::Acquire), "tracer did not start");
                let generation = ctl.benchmark_stop_request(child.pid()).unwrap();
                recover(&mut ctl, child.pid(), generation);
                ctl.detach().unwrap();
            }));
        }
        ready.wait();
        let (release, helper) = hold_target_cpu(target_cpu);
        start_event.store(true, Ordering::Release);
        wait_for(
            || experimental_event_wait_stats().timer_arms > before.timer_arms,
            "event tracer did not arm its timer",
        );
        start_fallback.store(true, Ordering::Release);
        wait_for(
            || experimental_event_wait_stats().lease_fallbacks > before.lease_fallbacks,
            "second tracer did not use fallback",
        );
        release.store(true, Ordering::Release);
        helper.join().unwrap();
        for worker in workers {
            worker.join().unwrap();
        }
        let after = experimental_event_wait_stats();
        assert!(after.ppoll_calls > before.ppoll_calls);
        assert!(after.lease_fallbacks > before.lease_fallbacks);
        assert_eq!(after.timer_cleanup_errors, 0);
        assert!(after.timer_service_healthy);
    }

    fn interrupted_deadline() {
        let (tracer_cpu, target_cpu) = two_cpus();
        pin_cpu(tracer_cpu);
        enable_experimental_event_wait().unwrap();
        let mut action = unsafe { std::mem::zeroed::<libc::sigaction>() };
        action.sa_sigaction = count_interruption as *const () as libc::sighandler_t;
        assert_eq!(
            unsafe { libc::sigaction(libc::SIGUSR1, &action, std::ptr::null_mut()) },
            0
        );
        set_mask(libc::SIGUSR1, false);
        let owner = unsafe { libc::pthread_self() };
        let child = OwnedChild::sleep_on(true, Some(target_cpu));
        let mut ctl = ProcessController::new(child.pid());
        ctl.seize_all_threads().unwrap();
        let (release, helper) = hold_target_cpu(target_cpu);
        let before = experimental_event_wait_stats();
        let finish_storm = Arc::new(AtomicBool::new(false));
        let sender_finish = finish_storm.clone();
        let sender = std::thread::spawn(move || {
            pin_cpu(tracer_cpu);
            wait_for(
                || {
                    experimental_event_wait_stats().timer_arms > before.timer_arms
                        || sender_finish.load(Ordering::Acquire)
                },
                "interrupted wait did not arm a timer or finish",
            );
            let mut exits = 0;
            while !sender_finish.load(Ordering::Acquire) {
                assert_eq!(unsafe { libc::pthread_kill(owner, libc::SIGUSR1) }, 0);
                let mut unrelated = Command::new("/bin/sh");
                unrelated.args(["-c", "exit 7"]);
                configure_experimental_event_wait_child(&mut unrelated);
                assert_eq!(unrelated.status().unwrap().code(), Some(7));
                exits += 1;
            }
            exits
        });
        let generation = ctl.benchmark_stop_request(child.pid()).unwrap();
        let wait = ProcessController::benchmark_wait_function("event");
        let start = Instant::now();
        let result = wait(&mut ctl, child.pid(), generation, Duration::from_millis(25)).unwrap();
        let elapsed = start.elapsed();
        finish_storm.store(true, Ordering::Release);
        let exits = sender.join().unwrap();
        release.store(true, Ordering::Release);
        helper.join().unwrap();
        let after_wait = experimental_event_wait_stats();
        let ppoll_calls = after_wait.ppoll_calls - before.ppoll_calls;
        let timer_arms = after_wait.timer_arms - before.timer_arms;
        let notifications = after_wait.notifications_read - before.notifications_read;
        let interruptions = INTERRUPTIONS.load(Ordering::Relaxed);
        let timed_out = match result {
            DeferredThreadStop::Pending(id) => {
                assert_eq!(id, generation);
                assert!(elapsed >= Duration::from_millis(25));
                assert!(
                    elapsed < Duration::from_millis(150),
                    "wait exceeded the stress bound: {elapsed:?}"
                );
                recover(&mut ctl, child.pid(), generation);
                true
            }
            DeferredThreadStop::Stopped(token) => {
                // SCHED_IDLE can still run while a normal-priority helper is runnable.
                // A correct early stop is not deadline coverage or a product failure.
                assert_eq!(token.stop_id(), generation);
                assert_eq!(token.tid(), ThreadId::try_from(child.pid()).unwrap());
                assert!(token.is_interrupt_stop());
                ctl.continue_thread(token, None).unwrap();
                false
            }
        };
        let deadline_exercised = timed_out
            && ppoll_calls > 0
            && timer_arms > 0
            && notifications > 0
            && exits > 1
            && interruptions > 1;
        ctl.detach().unwrap();
        let after = experimental_event_wait_stats();
        assert_eq!(after.timer_cleanup_errors, 0);
        assert!(after.timer_service_healthy);
        println!(
            "{}",
            serde_json::json!({
                "elapsed_ns": elapsed.as_nanos(),
                "unrelated_exits": exits,
                "interruptions": interruptions,
                "ppoll_calls": ppoll_calls,
                "timer_arms": timer_arms,
                "notifications_read": notifications,
                "timed_out": timed_out,
                "deadline_exercised": deadline_exercised,
                "same_generation_recovered": true,
            })
        );
    }

    fn event_fault_recovery(case: &str) {
        let mode = match case {
            "fault-timer-arm" => "timer-arm",
            "fault-timer-arm-late" => "timer-arm-late",
            "fault-poll" => "poll",
            "fault-signal-read" => "signal-read",
            _ => unreachable!(),
        };
        assert_eq!(std::env::var("CHRONON_TEST_EVENT_FAULT").unwrap(), mode);
        let counter =
            unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"chronon_test_fault_count".as_ptr()) };
        assert!(!counter.is_null(), "fault shim is not loaded");
        let fault_count: unsafe extern "C" fn() -> libc::c_uint =
            unsafe { std::mem::transmute(counter) };
        assert_eq!(unsafe { fault_count() }, 0);
        let (tracer_cpu, target_cpu) = two_cpus();
        pin_cpu(tracer_cpu);
        enable_experimental_event_wait().unwrap();
        let child = OwnedChild::sleep_on(true, Some(target_cpu));
        let mut ctl = ProcessController::new(child.pid());
        ctl.seize_all_threads().unwrap();
        let (release, helper) = hold_target_cpu(target_cpu);
        let generation = ctl.benchmark_stop_request(child.pid()).unwrap();
        let wait = ProcessController::benchmark_wait_function("event");
        let started = Instant::now();
        let result = wait(&mut ctl, child.pid(), generation, Duration::from_millis(25));
        let elapsed = started.elapsed();
        release.store(true, Ordering::Release);
        helper.join().unwrap();
        let recovered = result.expect("event error must use the old wait automatically");
        assert!(
            elapsed < Duration::from_millis(150),
            "fallback restarted the wait budget"
        );
        assert_eq!(unsafe { fault_count() }, 1);
        let after_error = experimental_event_wait_stats();
        assert!(!after_error.timer_service_healthy);
        if mode != "timer-arm-late" {
            assert!(after_error.lease_fallbacks > 0);
        } else {
            assert!(elapsed >= Duration::from_millis(40));
            assert_eq!(
                after_error.lease_fallbacks, 0,
                "expired budget entered another polling wait"
            );
        }
        assert_eq!(after_error.timer_cleanup_errors, 0);
        let token = match recovered {
            DeferredThreadStop::Stopped(token) => token,
            DeferredThreadStop::Pending(pending) => {
                assert_eq!(pending, generation);
                assert!(elapsed >= Duration::from_millis(25));
                assert_eq!(ctl.benchmark_stop_request(child.pid()).unwrap(), generation);
                let DeferredThreadStop::Stopped(token) = wait(
                    &mut ctl,
                    child.pid(),
                    generation,
                    Duration::from_millis(250),
                )
                .unwrap() else {
                    panic!("disabled service did not use the old wait");
                };
                token
            }
        };
        assert_eq!(token.stop_id(), generation);
        assert_eq!(token.tid(), ThreadId::try_from(child.pid()).unwrap());
        assert!(token.is_interrupt_stop());
        ctl.continue_thread(token, None).unwrap();
        ctl.detach().unwrap();
        println!("{{\"injected_fault\":\"{mode}\",\"automatic_fallback\":true,\"service_healthy_after_error\":{},\"same_generation_recovered\":true,\"lease_fallbacks\":{},\"elapsed_us\":{}}}",
        after_error.timer_service_healthy, after_error.lease_fallbacks, elapsed.as_micros());
    }

    fn child_signal_mask(case: &str) {
        assert_eq!(mask_has(libc::SIGCHLD), case == "mask-child-blocked");
        assert!(mask_has(libc::SIGUSR1));
        for entry in std::fs::read_dir("/proc/self/fd").unwrap().flatten() {
            if let Ok(target) = std::fs::read_link(entry.path()) {
                assert_ne!(target.to_string_lossy(), "anon_inode:[signalfd]");
                assert_ne!(target.to_string_lossy(), "anon_inode:[timerfd]");
            }
        }
    }

    fn inherited_signal_mask(case: &str) {
        let originally_blocked = case == "mask-blocked";
        set_mask(libc::SIGCHLD, originally_blocked);
        enable_experimental_event_wait().unwrap();
        assert!(mask_has(libc::SIGCHLD));
        set_mask(libc::SIGUSR1, true);
        let mut child = Command::new(std::env::current_exe().unwrap());
        child.arg(if originally_blocked {
            "mask-child-blocked"
        } else {
            "mask-child-unblocked"
        });
        configure_experimental_event_wait_child(&mut child);
        assert!(child.status().unwrap().success());
        assert!(mask_has(libc::SIGCHLD));
        assert!(mask_has(libc::SIGUSR1));
    }

    fn reject_signal_disposition(case: &str) {
        let before = mask_has(libc::SIGCHLD);
        let mut action = unsafe { std::mem::zeroed::<libc::sigaction>() };
        action.sa_sigaction = match case {
            "reject-ignore" => libc::SIG_IGN,
            "reject-handler" => ignored_handler as *const () as libc::sighandler_t,
            _ => libc::SIG_DFL,
        };
        action.sa_flags = match case {
            "reject-no-stop" => libc::SA_NOCLDSTOP,
            "reject-no-wait" => libc::SA_NOCLDWAIT,
            _ => 0,
        };
        assert_eq!(
            unsafe { libc::sigaction(libc::SIGCHLD, &action, std::ptr::null_mut()) },
            0
        );
        assert!(enable_experimental_event_wait().is_err());
        assert!(!experimental_event_wait_stats().enabled);
        assert_eq!(mask_has(libc::SIGCHLD), before);
    }

    fn reject_workers() {
        let (send, receive) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || receive.recv().unwrap());
        assert!(enable_experimental_event_wait().is_err());
        assert!(!experimental_event_wait_stats().enabled);
        send.send(()).unwrap();
        worker.join().unwrap();
    }

    fn coalesced_and_missing_hints() {
        enable_experimental_event_wait().unwrap();
        let a = OwnedChild::sleep();
        let b = OwnedChild::sleep();
        let mut first = ProcessController::new(a.pid());
        let mut second = ProcessController::new(b.pid());
        first.seize_all_threads().unwrap();
        second.seize_all_threads().unwrap();
        let ga = first.benchmark_stop_request(a.pid()).unwrap();
        let gb = second.benchmark_stop_request(b.pid()).unwrap();
        wait_stopped(a.pid());
        wait_stopped(b.pid());
        benchmark_drain_notification().unwrap();
        let before = experimental_event_wait_stats().ppoll_calls;
        recover(&mut first, a.pid(), ga);
        recover(&mut second, b.pid(), gb);
        assert_eq!(experimental_event_wait_stats().ppoll_calls, before);
        first.detach().unwrap();
        second.detach().unwrap();
    }

    fn unrelated_child_status() {
        enable_experimental_event_wait().unwrap();
        let child = OwnedChild::sleep();
        let mut ctl = ProcessController::new(child.pid());
        ctl.seize_all_threads().unwrap();
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exit 7"]);
        configure_experimental_event_wait_child(&mut command);
        let mut unrelated = command.spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let mut info = unsafe { std::mem::zeroed::<libc::siginfo_t>() };
            assert_eq!(
                unsafe {
                    libc::waitid(
                        libc::P_PID,
                        unrelated.id(),
                        &mut info,
                        libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                    )
                },
                0
            );
            if unsafe { info.si_pid() } != 0 {
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        benchmark_drain_notification().unwrap();
        let generation = ctl.benchmark_stop_request(child.pid()).unwrap();
        recover(&mut ctl, child.pid(), generation);
        assert_eq!(unrelated.wait().unwrap().code(), Some(7));
        ctl.detach().unwrap();
    }

    fn notification_timeout() {
        enable_experimental_event_wait().unwrap();
        let before = experimental_event_wait_stats();
        benchmark_notification_wait(Duration::ZERO).unwrap();
        assert_eq!(
            experimental_event_wait_stats().ppoll_calls,
            before.ppoll_calls
        );
        let start = Instant::now();
        benchmark_notification_wait(Duration::from_millis(250)).unwrap();
        assert!(start.elapsed() >= Duration::from_millis(250));
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(experimental_event_wait_stats().ppoll_timeouts > before.ppoll_timeouts);
    }

    fn timer_lease_reset() {
        enable_experimental_event_wait().unwrap();
        let before = experimental_event_wait_stats();
        let sender = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(2);
            while experimental_event_wait_stats().timer_arms == before.timer_arms {
                assert!(Instant::now() < deadline, "timer was not armed");
                std::thread::yield_now();
            }
            assert_eq!(unsafe { libc::kill(libc::getpid(), libc::SIGCHLD) }, 0);
        });
        benchmark_notification_wait(Duration::from_millis(200)).unwrap();
        sender.join().unwrap();
        let after_signal = experimental_event_wait_stats();
        assert_eq!(after_signal.timer_expirations, before.timer_expirations);
        assert_eq!(after_signal.timer_disarms, before.timer_disarms + 1);
        let start = Instant::now();
        benchmark_notification_wait(Duration::from_millis(300)).unwrap();
        assert!(start.elapsed() >= Duration::from_millis(300));
        for _ in 0..3 {
            let start = Instant::now();
            benchmark_notification_wait(Duration::from_millis(5)).unwrap();
            assert!(start.elapsed() >= Duration::from_millis(5));
        }
        let final_stats = experimental_event_wait_stats();
        assert!(final_stats.timer_expirations >= after_signal.timer_expirations + 4);
        assert_eq!(final_stats.timer_disarms, before.timer_disarms + 5);
        assert_eq!(final_stats.timer_cleanup_errors, 0);
        assert!(final_stats.timer_service_healthy);
    }

    fn concurrent_tracers() {
        enable_experimental_event_wait().unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
        let workers: Vec<_> = (0..2)
            .map(|_| {
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    pin_here();
                    let child = OwnedChild::idle_sleep();
                    let mut ctl = ProcessController::new(child.pid());
                    ctl.seize_all_threads().unwrap();
                    barrier.wait();
                    for _ in 0..32 {
                        let generation = ctl.benchmark_stop_request(child.pid()).unwrap();
                        recover(&mut ctl, child.pid(), generation);
                    }
                    ctl.detach().unwrap();
                })
            })
            .collect();
        benchmark_with_notification_lease(|| {
            barrier.wait();
            for worker in workers {
                worker.join().unwrap();
            }
        });
        let stats = experimental_event_wait_stats();
        // Ready stops can avoid the held lease entirely. Record that as a
        // coverage miss, while preserving all token and detach assertions.
        println!(
            "{}",
            serde_json::json!({
                "fallback_exercised": stats.lease_fallbacks > 0,
                "lease_fallbacks": stats.lease_fallbacks,
                "completed_stops": 64,
            })
        );
        assert_eq!(stats.timer_cleanup_errors, 0);
        assert!(stats.timer_service_healthy);
    }

    fn zero_budget_and_fallback() {
        pin_here();
        enable_experimental_event_wait().unwrap();
        let child = OwnedChild::idle_sleep();
        let mut ctl = ProcessController::new(child.pid());
        ctl.seize_all_threads().unwrap();
        let wait = ProcessController::benchmark_wait_function("event");
        for _ in 0..32 {
            let generation = ctl.benchmark_stop_request(child.pid()).unwrap();
            let before = experimental_event_wait_stats().ppoll_calls;
            match wait(&mut ctl, child.pid(), generation, Duration::ZERO).unwrap() {
                DeferredThreadStop::Pending(id) => {
                    assert_eq!(id, generation);
                    assert_eq!(experimental_event_wait_stats().ppoll_calls, before);
                    recover(&mut ctl, child.pid(), generation);
                }
                DeferredThreadStop::Stopped(token) => {
                    assert_eq!(experimental_event_wait_stats().ppoll_calls, before);
                    ctl.continue_thread(token, None).unwrap();
                }
            }
            benchmark_with_notification_lease(|| {
                let generation = ctl.benchmark_stop_request(child.pid()).unwrap();
                recover(&mut ctl, child.pid(), generation);
            });
            if experimental_event_wait_stats().lease_fallbacks > 0 {
                break;
            }
        }
        println!(
            "{{\"fallback_exercised\":{}}}",
            experimental_event_wait_stats().lease_fallbacks > 0
        );
        ctl.detach().unwrap();
    }

    fn check(case: &str) {
        match case {
            "fault-timer-arm" | "fault-signal-read" | "fault-timer-arm-late" | "fault-poll" => {
                event_fault_recovery(case)
            }
            "active-event-and-fallback" => active_event_and_fallback(),
            "interrupted-deadline" => interrupted_deadline(),
            "mask-child-blocked" | "mask-child-unblocked" => child_signal_mask(case),
            "mask-blocked" | "mask-unblocked" => inherited_signal_mask(case),
            "reject-ignore" | "reject-handler" | "reject-no-stop" | "reject-no-wait" => {
                reject_signal_disposition(case)
            }
            "reject-workers" => reject_workers(),
            "coalesced-and-missing-hints" => coalesced_and_missing_hints(),
            "unrelated-child-status" => unrelated_child_status(),
            "notification-timeout" => notification_timeout(),
            "timer-lease-reset" => timer_lease_reset(),
            "concurrent-tracers" => concurrent_tracers(),
            "zero-budget-and-fallback" => zero_budget_and_fallback(),
            _ => panic!("unknown check {case}"),
        }
    }

    pub(super) fn main() {
        if let Some(case) = std::env::args().nth(1) {
            check(&case);
            println!("{{\"case\":\"{case}\",\"passed\":true}}");
            return;
        }
        for case in [
            "mask-unblocked",
            "mask-blocked",
            "reject-ignore",
            "reject-handler",
            "reject-no-stop",
            "reject-no-wait",
            "reject-workers",
            "coalesced-and-missing-hints",
            "unrelated-child-status",
            "notification-timeout",
            "timer-lease-reset",
            "concurrent-tracers",
            "zero-budget-and-fallback",
        ] {
            let status = Command::new(std::env::current_exe().unwrap())
                .arg(case)
                .status()
                .unwrap();
            assert!(status.success(), "case failed: {case}");
        }
    }
}

#[cfg(target_os = "linux")]
fn main() {
    linux::main();
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("This executable requires Linux.");
}
