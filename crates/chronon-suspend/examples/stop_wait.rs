//! Standalone Linux stop-wait scenarios.
//!
//! Build with the `bench-stop-wait` feature.
#![recursion_limit = "256"]

#[cfg(target_os = "linux")]
mod linux {
    use chronon_suspend::{DeferredThreadStop, ProcessController, ThreadId};
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    #[repr(C)]
    #[derive(Default)]
    struct Shared {
        progress: AtomicU64,
        target_ready: AtomicU64,
        command: AtomicU64,
        hold_ns: AtomicU64,
        ready_sequence: AtomicU64,
        ready_ns: AtomicU64,
        planned_release_ns: AtomicU64,
        release_ns: AtomicU64,
        finished_sequence: AtomicU64,
    }

    fn clock_ns(clock: libc::clockid_t) -> u64 {
        let mut ts = unsafe { std::mem::zeroed::<libc::timespec>() };
        assert_eq!(unsafe { libc::clock_gettime(clock, &mut ts) }, 0);
        ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
    }

    fn now_ns() -> u64 {
        clock_ns(libc::CLOCK_MONOTONIC)
    }

    fn cpu_ns() -> u64 {
        clock_ns(libc::CLOCK_THREAD_CPUTIME_ID)
    }

    fn affinity(cpu: usize) {
        assert!(cpu < libc::CPU_SETSIZE as usize);
        let mut set = unsafe { std::mem::zeroed::<libc::cpu_set_t>() };
        unsafe { libc::CPU_SET(cpu, &mut set) };
        assert_eq!(
            unsafe { libc::sched_setaffinity(0, std::mem::size_of_val(&set), &set) },
            0
        );
    }

    fn wait_until(mut ready: impl FnMut() -> bool, description: &str) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !ready() {
            assert!(Instant::now() < deadline, "timeout: {description}");
            std::thread::sleep(Duration::from_micros(20));
        }
    }

    struct Child(i32);

    impl Child {
        fn kill(&self) {
            unsafe { libc::kill(self.0, libc::SIGKILL) };
        }
    }

    impl Drop for Child {
        fn drop(&mut self) {
            self.kill();
            loop {
                let result = unsafe { libc::waitpid(self.0, std::ptr::null_mut(), 0) };
                if result >= 0
                    || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR)
                {
                    break;
                }
            }
        }
    }

    fn fork_child(cpu: usize, idle: bool, shared: &Shared) -> Child {
        let parent = unsafe { libc::getpid() };
        let child = unsafe { libc::fork() };
        assert!(child >= 0);
        if child != 0 {
            return Child(child);
        }
        assert_eq!(
            unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) },
            0
        );
        if unsafe { libc::getppid() } != parent {
            unsafe { libc::_exit(90) };
        }
        unsafe { chronon_suspend::restore_experimental_event_wait_mask_in_child() }.unwrap();
        affinity(cpu);
        let expires = now_ns() + 45_000_000_000;
        if idle {
            let policy = libc::sched_param { sched_priority: 0 };
            assert_eq!(
                unsafe { libc::sched_setscheduler(0, libc::SCHED_IDLE, &policy) },
                0
            );
            assert_eq!(unsafe { libc::sched_getscheduler(0) }, libc::SCHED_IDLE);
            shared.target_ready.store(1, Ordering::Release);
            let mut progress = 0u64;
            loop {
                for _ in 0..1024 {
                    progress = progress.wrapping_add(std::hint::black_box(1));
                }
                shared.progress.store(progress, Ordering::Relaxed);
                if now_ns() > expires {
                    unsafe { libc::_exit(91) };
                }
            }
        }
        assert_eq!(unsafe { libc::sched_getscheduler(0) }, libc::SCHED_OTHER);
        let mut previous = 0;
        loop {
            if now_ns() > expires {
                unsafe { libc::_exit(92) };
            }
            let sequence = shared.command.load(Ordering::Acquire);
            if sequence == previous {
                std::thread::sleep(Duration::from_micros(50));
                continue;
            }
            let started = now_ns();
            let end = started + shared.hold_ns.load(Ordering::Relaxed);
            shared.ready_ns.store(started, Ordering::Relaxed);
            shared.planned_release_ns.store(end, Ordering::Relaxed);
            shared.ready_sequence.store(sequence, Ordering::Release);
            while now_ns() < end {
                std::hint::spin_loop();
            }
            shared.release_ns.store(now_ns(), Ordering::Relaxed);
            shared.finished_sequence.store(sequence, Ordering::Release);
            previous = sequence;
        }
    }

    fn tracer_pid(pid: i32) -> Option<i32> {
        std::fs::read_to_string(format!("/proc/{pid}/status"))
            .ok()?
            .lines()
            .find_map(|line| line.strip_prefix("TracerPid:"))?
            .trim()
            .parse()
            .ok()
    }

    // Keep measurement boundaries and their captured values together.
    #[expect(clippy::cognitive_complexity)]
    pub(super) fn main() {
        let mut args: Vec<String> = std::env::args().collect();
        let trace_markers =
            if let Some(index) = args.iter().position(|arg| arg == "--trace-markers") {
                args.remove(index);
                true
            } else {
                false
            };
        assert_eq!(
            args.len(),
            9,
            "VARIANT TIMEOUT_US HOLD_US TRIALS ROUND POSITION PROFILER_CPU TARGET_CPU"
        );
        let variant = &args[1];
        assert!(matches!(
            variant.as_str(),
            "baseline" | "control" | "ptrace" | "event"
        ));
        let timeout_us: u64 = args[2].parse().unwrap();
        let hold_us: u64 = args[3].parse().unwrap();
        let trials: usize = args[4].parse().unwrap();
        let round: usize = args[5].parse().unwrap();
        let position: usize = args[6].parse().unwrap();
        let profiler_cpu: usize = args[7].parse().unwrap();
        let target_cpu: usize = args[8].parse().unwrap();
        assert!(matches!(timeout_us, 0 | 1000 | 250000));
        assert!(matches!(hold_us, 0 | 5000 | 25000 | 300000));
        assert!((1..=64).contains(&trials));
        assert_ne!(profiler_cpu, target_cpu);
        affinity(profiler_cpu);
        let setup_start_ns = now_ns();
        if variant == "event" {
            chronon_suspend::enable_experimental_event_wait().unwrap();
        }
        let event_setup_ns = now_ns() - setup_start_ns;
        let shared_ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                4096,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(shared_ptr, libc::MAP_FAILED);
        assert!(std::mem::size_of::<Shared>() <= 4096);
        unsafe { (shared_ptr as *mut Shared).write(Shared::default()) };
        let shared = unsafe { &*(shared_ptr as *const Shared) };
        let target = fork_child(target_cpu, true, shared);
        let spinner = (hold_us != 0).then(|| fork_child(target_cpu, false, shared));
        wait_until(
            || shared.target_ready.load(Ordering::Acquire) == 1,
            "target ready",
        );
        let tid = ThreadId::try_from(target.0).unwrap();
        let mut controller = ProcessController::new(target.0);
        controller.seize_all_threads().unwrap();
        let wait_fn = ProcessController::benchmark_wait_function(variant);
        let baseline_fn = ProcessController::benchmark_wait_function("baseline");
        let candidate_fn = ProcessController::benchmark_wait_function("ptrace");
        println!(
            "{}",
            json!({"kind":"metadata", "variant":variant, "round":round,
        "order_position":position, "timeout_us":timeout_us, "spinner_hold_us":hold_us,
        "trials_expected":trials, "profiler_cpu":profiler_cpu, "target_cpu":target_cpu,
        "target_policy":unsafe {libc::sched_getscheduler(target.0)}, "cfg_test":cfg!(test),
        "wait_function":wait_fn as usize, "baseline_function":baseline_fn as usize,
        "candidate_function":candidate_fn as usize, "pointer_is_baseline":std::ptr::fn_addr_eq(wait_fn, baseline_fn),
        "event_setup_ns":event_setup_ns,"event_enabled":chronon_suspend::experimental_event_wait_stats().enabled,
        "target_pid":target.0, "spinner_pid":spinner.as_ref().map(|child| child.0)})
        );
        let mut completed = 0usize;
        let mut quality_failures = 0usize;
        for trial in 0..trials {
            let previous_progress = shared.progress.load(Ordering::Relaxed);
            wait_until(
                || shared.progress.load(Ordering::Relaxed) > previous_progress,
                "target progress before request",
            );
            let progress_before = shared.progress.load(Ordering::Relaxed);
            let sequence = trial as u64 + 1;
            if spinner.is_some() {
                shared.release_ns.store(0, Ordering::Relaxed);
                shared.hold_ns.store(hold_us * 1000, Ordering::Relaxed);
                shared.command.store(sequence, Ordering::Release);
                wait_until(
                    || shared.ready_sequence.load(Ordering::Acquire) == sequence,
                    "spinner ready",
                );
            }
            let helper_ready_ns = shared.ready_ns.load(Ordering::Relaxed);
            let planned_release_ns = shared.planned_release_ns.load(Ordering::Relaxed);
            let event_before = chronon_suspend::experimental_event_wait_stats();
            let request_start_ns = now_ns();
            let requested = controller.benchmark_stop_request(target.0);
            let request_end_ns = now_ns();
            let generation = match requested {
                Ok(generation) => generation,
                Err(error) => {
                    println!(
                        "{}",
                        json!({"kind":"request_error", "variant":variant,"round":round,
                    "order_position":position,"trial":trial,"timeout_us":timeout_us,
                    "spinner_hold_us":hold_us,"error":error.to_string()})
                    );
                    quality_failures += 1;
                    break;
                }
            };
            if trace_markers {
                eprintln!("WAIT_START variant={variant} timeout_us={timeout_us} hold_us={hold_us} trial={trial}");
            }
            let cpu_start = cpu_ns();
            let wait_start_ns = now_ns();
            let result = wait_fn(
                &mut controller,
                target.0,
                generation,
                Duration::from_micros(timeout_us),
            );
            let wait_end_ns = now_ns();
            let call_cpu_ns = cpu_ns() - cpu_start;
            let event_after = chronon_suspend::experimental_event_wait_stats();
            if trace_markers {
                eprintln!("WAIT_END variant={variant} timeout_us={timeout_us} hold_us={hold_us} trial={trial}");
            }
            let (result_name, returned_generation, error, mut token) = match result {
                Ok(DeferredThreadStop::Stopped(token)) => {
                    ("stopped", Some(token.stop_id()), None, Some(token))
                }
                Ok(DeferredThreadStop::Pending(generation)) => {
                    ("pending", Some(generation), None, None)
                }
                Err(error) => ("error", None, Some(error.to_string()), None),
            };
            let generation_ok = returned_generation == Some(generation);
            let recovery_start_ns = now_ns();
            let recovery_cpu_start = cpu_ns();
            let mut recovery_wait_elapsed_ns = 0;
            let mut recovery_result = "not_needed";
            let mut recovery_error = None;
            let mut recovery_generation = None;
            if token.is_none() && error.is_none() {
                if spinner.is_some() {
                    wait_until(
                        || shared.finished_sequence.load(Ordering::Acquire) == sequence,
                        "spinner release for recovery",
                    );
                }
                let start = now_ns();
                match wait_fn(
                    &mut controller,
                    target.0,
                    generation,
                    Duration::from_millis(250),
                ) {
                    Ok(DeferredThreadStop::Stopped(stopped)) => {
                        recovery_result = "stopped";
                        recovery_generation = Some(stopped.stop_id());
                        token = Some(stopped);
                    }
                    Ok(DeferredThreadStop::Pending(pending)) => {
                        recovery_result = "pending";
                        recovery_generation = Some(pending);
                    }
                    Err(error) => {
                        recovery_result = "error";
                        recovery_error = Some(error.to_string());
                    }
                }
                recovery_wait_elapsed_ns = now_ns() - start;
            }
            let recovery_elapsed_ns = now_ns() - recovery_start_ns;
            let recovery_cpu_ns = cpu_ns() - recovery_cpu_start;
            let recovery_ok = recovery_result == "not_needed"
                || (recovery_result == "stopped" && recovery_generation == Some(generation));
            let interrupt_stop = token.as_ref().map(|token| token.is_interrupt_stop());
            let token_matches = token
                .as_ref()
                .is_some_and(|token| token.tid() == tid && token.stop_id() == generation);
            let resume_start_ns = now_ns();
            let resume_error = token
                .and_then(|stopped| controller.continue_thread(stopped, None).err())
                .map(|error| error.to_string());
            let resume_end_ns = now_ns();
            if spinner.is_some() {
                wait_until(
                    || shared.finished_sequence.load(Ordering::Acquire) == sequence,
                    "spinner final release",
                );
            }
            let release_ns = shared.release_ns.load(Ordering::Relaxed);
            let progress_at_resume = shared.progress.load(Ordering::Relaxed);
            let quality_ok = generation_ok
                && recovery_ok
                && token_matches
                && interrupt_stop == Some(true)
                && resume_error.is_none()
                && error.is_none();
            if quality_ok {
                wait_until(
                    || shared.progress.load(Ordering::Relaxed) > progress_at_resume,
                    "target progress after resume",
                );
            }
            let progress_after = shared.progress.load(Ordering::Relaxed);
            println!(
                "{}",
                json!({"kind":"trial", "variant":variant,"round":round,"order_position":position,
            "trial":trial,"timeout_us":timeout_us,"spinner_hold_us":hold_us,
            "elapsed_ns":wait_end_ns-wait_start_ns,"cpu_ns":call_cpu_ns,
            "event_ppoll_calls":event_after.ppoll_calls-event_before.ppoll_calls,
            "event_ppoll_timeouts":event_after.ppoll_timeouts-event_before.ppoll_timeouts,
            "event_notifications_read":event_after.notifications_read-event_before.notifications_read,
            "event_lease_fallbacks":event_after.lease_fallbacks-event_before.lease_fallbacks,
            "event_timer_arms":event_after.timer_arms-event_before.timer_arms,
            "event_timer_expirations":event_after.timer_expirations-event_before.timer_expirations,
            "event_timer_disarms":event_after.timer_disarms-event_before.timer_disarms,
            "event_timer_cleanup_errors":event_after.timer_cleanup_errors-event_before.timer_cleanup_errors,
            "event_timer_service_healthy":event_after.timer_service_healthy,
            "result":result_name,"error":error,"timed_out":result_name=="pending" && timeout_us>0,
            "request_generation":generation,"returned_generation":returned_generation,"generation_ok":generation_ok,
            "helper_ready_ns":helper_ready_ns,"planned_release_ns":planned_release_ns,"release_ns":release_ns,
            "request_start_ns":request_start_ns,"request_end_ns":request_end_ns,"wait_start_ns":wait_start_ns,"wait_end_ns":wait_end_ns,
            "early_stop":spinner.is_some() && result_name=="stopped" && wait_end_ns<release_ns,
            "helper_released_before_request":spinner.is_some() && release_ns<=request_start_ns,
            "release_to_return_ns":spinner.as_ref().map(|_| wait_end_ns as i128-release_ns as i128),
            "recovery_elapsed_ns":recovery_elapsed_ns,"recovery_cpu_ns":recovery_cpu_ns,
            "recovery_wait_elapsed_ns":recovery_wait_elapsed_ns,"recovery_result":recovery_result,
            "recovery_error":recovery_error,"recovery_generation":recovery_generation,"recovery_ok":recovery_ok,
            "resume_elapsed_ns":resume_end_ns-resume_start_ns,"resume_start_ns":resume_start_ns,"resume_end_ns":resume_end_ns,
            "resume_error":resume_error,"token_matches":token_matches,"interrupt_stop":interrupt_stop,"target_progress_before":progress_before,
            "target_progress_after":progress_after,"quality_ok":quality_ok})
            );
            completed += 1;
            if !quality_ok {
                quality_failures += 1;
                break;
            }
        }
        let detach_start_ns = now_ns();
        let detach_error = controller.detach().err().map(|error| error.to_string());
        let detach_elapsed_ns = now_ns() - detach_start_ns;
        let tracer_pid_after_detach = tracer_pid(target.0);
        let before_detached_progress = shared.progress.load(Ordering::Relaxed);
        if detach_error.is_none() {
            wait_until(
                || shared.progress.load(Ordering::Relaxed) > before_detached_progress,
                "progress after detach",
            );
        }
        let detached_progress = shared
            .progress
            .load(Ordering::Relaxed)
            .saturating_sub(before_detached_progress);
        let event_final = chronon_suspend::experimental_event_wait_stats();
        println!(
            "{}",
            json!({"kind":"batch_end","variant":variant,"round":round,"order_position":position,
        "timeout_us":timeout_us,"spinner_hold_us":hold_us,"trials_expected":trials,"trials_completed":completed,
        "quality_failures":quality_failures,"detach_elapsed_ns":detach_elapsed_ns,"detach_error":detach_error,
        "tracer_pid_after_detach":tracer_pid_after_detach,"detached_progress":detached_progress,
        "event_ppoll_calls":event_final.ppoll_calls,"event_ppoll_timeouts":event_final.ppoll_timeouts,
        "event_notifications_read":event_final.notifications_read,"event_lease_fallbacks":event_final.lease_fallbacks,
        "event_timer_arms":event_final.timer_arms,"event_timer_expirations":event_final.timer_expirations,
        "event_timer_disarms":event_final.timer_disarms,"event_timer_cleanup_errors":event_final.timer_cleanup_errors,
        "event_timer_service_healthy":event_final.timer_service_healthy})
        );
        if detach_error.is_some() {
            target.kill();
        }
        drop(controller);
        drop(spinner);
        drop(target);
        unsafe { libc::munmap(shared_ptr, 4096) };
        assert_eq!(completed, trials);
        assert_eq!(quality_failures, 0);
        assert!(detach_error.is_none());
        assert_eq!(tracer_pid_after_detach, Some(0));
        assert!(detached_progress > 0);
        assert_eq!(event_final.timer_cleanup_errors, 0);
        if variant == "event" {
            assert!(event_final.timer_service_healthy);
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
