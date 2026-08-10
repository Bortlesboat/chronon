//! Native-only unwinder for non-Python processes.
//!
//! Uses `ProcessController` for seize-once pattern with polling-based
//! library load notification.
#[cfg(target_os = "linux")]
use std::path::Path;
use std::time::Instant;

use chronon::{
    HybridFrame, NativeThreadId, NativeUnwinder, NativeUnwinderStats, ProfilingMode, Result,
    UnwinderConfig, UnwinderStats,
};
#[cfg(target_os = "linux")]
use chronon_process::capture::CapturedState;
use chronon_process::capture::{CapturedThreadIdentity, ThreadCapture};
use chronon_process::state::CpuState;
use chronon_process::Pid;
use chronon_unwind::{FrameList, ThreadStatus, ThreadStopState};

#[cfg(target_os = "linux")]
use chronon::{LibDiscoveryMethod, NativeUnwindConfig};
#[cfg(target_os = "linux")]
use chronon_process::CoreFileProcess;
#[cfg(target_os = "linux")]
use chronon_unwind::{CoreFileCapture, LinuxLiveCapture};

#[cfg(target_os = "linux")]
use chronon_suspend::ProcessController;

#[cfg(target_os = "macos")]
use chronon_unwind::{MacOSLiveCapture, MACOS_EAGER_MODULE_REFRESH_SAMPLES};

#[cfg(target_os = "macos")]
use chronon_process::LibprocThreadHandle;

#[cfg(target_os = "macos")]
use chronon_suspend::ProcessController;

/// Convert native frames into a `FrameList` for the dump pipeline.
fn native_frames_to_frame_list(frames: Vec<chronon::NativeFrame>) -> FrameList {
    let hybrid_frames: Vec<HybridFrame> = frames.into_iter().map(HybridFrame::Native).collect();
    FrameList::from_hybrid(hybrid_frames)
}

#[inline]
fn record_stop_time(stats: &mut UnwinderStats, stopped_at: Option<Instant>) {
    if let Some(stopped_at) = stopped_at {
        stats.target_stop_time += stopped_at.elapsed();
    }
}

use chronon_unwind::time_phase;

/// Return a reference to the stats when collection is enabled, or an error
/// indicating that stats were not requested. Shared by all NativeOnlyUnwinder
/// platform implementations.
#[inline]
fn get_stats_gated(collect_stats: bool, stats: &UnwinderStats) -> Result<&UnwinderStats> {
    if collect_stats {
        Ok(stats)
    } else {
        Err(chronon::Error::StatisticsCollectionDisabled)
    }
}

#[inline]
fn cpu_state_to_thread_status(state: CpuState) -> ThreadStatus {
    match state {
        CpuState::Running => ThreadStatus::ON_CPU,
        CpuState::Idle => ThreadStatus::empty(),
        CpuState::Unknown => ThreadStatus::UNKNOWN,
    }
}

#[cfg(target_os = "linux")]
fn describe_syscall(
    inspector: Option<&chronon_process::syscall::Inspector>,
    tid: NativeThreadId,
    capture: chronon_process::syscall::SyscallCapture,
) -> Option<Box<str>> {
    inspector?
        .inspect_with_capture(tid, Some(capture))
        .ok()?
        .description
        .map(String::into_boxed_str)
}

fn process_exit_watcher(pid: i32) -> Option<chronon_process::state::ProcessExitWatcher> {
    match chronon_process::state::ProcessExitWatcher::try_new(Pid::from_raw(pid)) {
        Ok(watcher) => Some(watcher),
        Err(error) => {
            tracing::debug!(pid, error = %error, "process exit watcher unavailable");
            None
        }
    }
}

/// Native-only unwinder for profiling non-Python processes.
#[cfg(target_os = "linux")]
pub(super) struct NativeOnlyUnwinder {
    /// Target process ID.
    pub(super) pid: i32,
    native_unwinder: NativeUnwinder,
    /// Unwinder statistics.
    pub(super) stats: UnwinderStats,
    mode: ProfilingMode,
    capture: LinuxLiveCapture,
    controller: ProcessController,
    exit_watcher: Option<chronon_process::state::ProcessExitWatcher>,
    collect_stats: bool,
    process: chronon_process::LinuxProcess,
    syscall_observer: Option<chronon_process::syscall::SyscallObserver>,
    syscall_inspector: Option<chronon_process::syscall::Inspector>,

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    r_debug_reader:
        Option<chronon_unwind::RDebugReader<chronon_process::process::linux::LinuxProcess>>,
}

#[cfg(target_os = "linux")]
struct CapturedNativeSample {
    thread_id: NativeThreadId,
    state: CapturedState,
    status: ThreadStatus,
    stop_id: u64,
    syscall: Option<chronon_process::syscall::SyscallCapture>,
    syscall_description: Option<Box<str>>,
}

/// Native-only unwinder for Linux core files, without Python runtime discovery.
#[cfg(target_os = "linux")]
pub(super) struct CoreNativeOnlyUnwinder {
    capture: CoreFileCapture<CoreFileProcess>,
    native_unwinder: NativeUnwinder,
    /// Unwinder statistics.
    pub(super) stats: UnwinderStats,
    collect_stats: bool,
}

#[cfg(target_os = "macos")]
pub(super) struct NativeOnlyUnwinder {
    /// Target process ID.
    pub(super) pid: i32,
    native_unwinder: NativeUnwinder,
    /// Unwinder statistics.
    pub(super) stats: UnwinderStats,
    sample_count: u64,
    mode: ProfilingMode,
    capture: MacOSLiveCapture,
    controller: ProcessController,
    exit_watcher: Option<chronon_process::state::ProcessExitWatcher>,
    collect_stats: bool,
    /// Keep the Mach task port alive for the lifetime of the unwinder.
    _task_port: std::sync::Arc<chronon_process::process::macos::OwnedMachPort>,
}

impl NativeOnlyUnwinder {
    pub(super) fn get_stats(&self) -> Result<&UnwinderStats> {
        get_stats_gated(self.collect_stats, &self.stats)
    }

    /// Native unwinder statistics (frames unwound, symbols resolved, etc.).
    pub(super) fn native_unwinder_stats(&self) -> &NativeUnwinderStats {
        self.native_unwinder.stats()
    }

    pub(super) fn detach_and_take_root_process_exit(
        &mut self,
    ) -> Result<Option<chronon_suspend::ProcessExit>> {
        self.controller.detach_and_take_root_process_exit()
    }

    pub(super) fn init(&mut self) -> Result<()> {
        self.native_unwinder.refresh_modules()?;

        #[cfg(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))]
        self.setup_r_debug_reader();

        #[cfg(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))]
        let preparation = self
            .native_unwinder
            .prepare_for_sampling(self.r_debug_reader.as_ref());

        #[cfg(not(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        )))]
        let preparation = self.native_unwinder.prepare_for_sampling();

        if let Err(error) = preparation {
            if self.target_exited() {
                tracing::debug!(
                    pid = self.pid,
                    error = %error,
                    "target exited during native metadata preparation"
                );
                return Err(chronon::Error::ProcessNotFound { pid: self.pid });
            }
            return Err(error);
        }

        self.setup_process_controller()?;
        Ok(())
    }

    fn target_exited(&mut self) -> bool {
        match chronon_process::state::confirm_exit_immediate(
            &mut self.exit_watcher,
            Pid::from_raw(self.pid),
        ) {
            Ok(Some(source)) => {
                tracing::debug!(
                    pid = self.pid,
                    source,
                    "target exit confirmed during initialization"
                );
                true
            }
            Ok(None) => false,
            Err(error) => {
                tracing::debug!(pid = self.pid, error = %error, "process exit confirmation failed");
                false
            }
        }
    }

    fn drain_events(&mut self) -> bool {
        chronon_suspend::drain_and_confirm_exit(
            &mut self.controller,
            &mut self.exit_watcher,
            self.pid,
        )
    }

    pub(super) fn handle_exec_transition(&mut self) -> Result<()> {
        #[cfg(target_os = "linux")]
        {
            self.process.invalidate_memory_handles();
            self.native_unwinder.reset_after_exec()?;
            self.setup_r_debug_reader();
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
impl NativeOnlyUnwinder {
    pub(super) fn new(pid: i32, config: UnwinderConfig) -> Result<Self> {
        let UnwinderConfig {
            profiling,
            native,
            attach,
            collect_stats,
            ..
        } = config;
        let capture_syscalls = profiling.capture_syscalls;
        let process = chronon_process::LinuxProcess::with_options(pid, attach)?;
        let native_unwinder = NativeUnwinder::with_process(process.clone(), native.into())?;
        let capture = LinuxLiveCapture::with_process(process.clone(), native.stack_size.get())
            .with_syscall_capture(capture_syscalls);
        let syscall_observer = capture_syscalls
            .then_some(Pid::from_raw(pid))
            .and_then(chronon_process::syscall::SyscallObserver::new);
        let syscall_inspector = capture_syscalls
            .then(|| chronon_process::syscall::Inspector::new(pid))
            .and_then(|result| result.ok());

        Ok(Self {
            pid,
            native_unwinder,
            stats: UnwinderStats::default(),
            mode: profiling.mode,
            capture,
            controller: ProcessController::new(pid),
            exit_watcher: process_exit_watcher(pid),
            collect_stats,
            process,
            syscall_observer,
            syscall_inspector,
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            r_debug_reader: None,
        })
    }

    fn setup_process_controller(&mut self) -> Result<()> {
        // Seize all threads
        self.controller.seize_all_threads()?;

        Ok(())
    }

    fn setup_r_debug_reader(&mut self) {
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        {
            self.r_debug_reader =
                match chronon_unwind::RDebugReader::new(self.pid, self.process.clone()) {
                    Ok(reader) => Some(reader),
                    Err(error) => {
                        tracing::debug!(
                            target: "chronon::unwinder::native",
                            pid = self.pid,
                            error = %error,
                            "r_debug polling unavailable"
                        );
                        None
                    }
                }
        }
    }

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    fn maybe_refresh_modules(&mut self) -> Result<()> {
        self.native_unwinder
            .check_and_refresh_modules(self.r_debug_reader.as_ref())?;
        Ok(())
    }

    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    fn maybe_refresh_modules(&mut self) -> Result<()> {
        Ok(())
    }

    fn enumerate_threads(&self) -> Result<Vec<NativeThreadId>> {
        self.controller.enumerate_threads()
    }

    fn get_thread_cpu_status(&self, tid: NativeThreadId) -> ThreadStatus {
        cpu_state_to_thread_status(chronon_process::state::thread_cpu_state(
            Pid::from_raw(self.pid),
            tid,
        ))
    }

    pub(super) fn release_outstanding_stops(&mut self) -> Result<()> {
        self.controller.release_outstanding_stops()
    }

    fn release_outstanding_stops_after_error(&mut self) {
        if let Err(error) = self.release_outstanding_stops() {
            tracing::warn!(
                target: "chronon::ptrace::thread",
                %error,
                "failed to release a completed sampling stop after an unwind error"
            );
        }
    }

    /// Sample all threads and invoke the callback for each thread's stack.
    pub(super) fn sample_all_threads<F>(&mut self, mut callback: F) -> Result<()>
    where
        F: FnMut(
            NativeThreadId,
            &FrameList,
            ThreadStatus,
            ThreadStopState,
            Option<chronon_process::syscall::SyscallCapture>,
            Option<&str>,
        ) -> Result<()>,
    {
        // Drain any pending events first
        if self.drain_events() {
            return Err(chronon::Error::ProcessNotFound { pid: self.pid });
        }
        if let Err(error) = self.maybe_refresh_modules() {
            self.release_outstanding_stops_after_error();
            return Err(error);
        }

        if self.collect_stats {
            self.stats.total_samples += 1;
        }

        let thread_ids = match self.enumerate_threads() {
            Ok(thread_ids) => thread_ids,
            Err(error) => {
                self.release_outstanding_stops_after_error();
                return Err(error);
            }
        };

        // Phase 1: Capture each thread
        let mut captures = Vec::with_capacity(thread_ids.len());

        for tid in thread_ids {
            let pre_stop = self
                .syscall_observer
                .as_ref()
                .map(|observer| observer.observe(tid));
            let cpu_status = pre_stop.map_or_else(
                || self.get_thread_cpu_status(tid),
                |observation| cpu_state_to_thread_status(observation.cpu_state()),
            );
            if !self.controller.has_outstanding_stop(tid)
                && !matches!(self.mode, ProfilingMode::All)
                && cpu_status.should_skip(self.mode)
            {
                continue;
            }
            let fallback_syscall = pre_stop
                .zip(self.syscall_observer.as_ref())
                .map(|(pre_stop, observer)| observer.without_ptrace(pre_stop));
            let mut fallback_description = fallback_syscall.and_then(|capture| {
                describe_syscall(self.syscall_inspector.as_ref(), tid, capture)
            });

            // Stop thread using ProcessController (PTRACE_INTERRUPT)
            let stop = time_phase!(
                self.collect_stats,
                self.stats.phase_timing.suspend_control,
                {
                    if pre_stop.is_some_and(|observation| observation.is_kernel_blocked()) {
                        self.controller.queue_thread_stop(tid)
                    } else {
                        self.controller.stop_thread_deferred(tid)
                    }
                }
            );
            let stopped = match stop {
                Ok(chronon_suspend::DeferredThreadStop::Stopped(stopped)) => stopped,
                Ok(chronon_suspend::DeferredThreadStop::Pending(stop_id)) => {
                    if let Err(error) = callback(
                        tid,
                        &FrameList::default(),
                        cpu_status,
                        ThreadStopState::Pending(stop_id),
                        fallback_syscall,
                        fallback_description.as_deref(),
                    ) {
                        self.release_outstanding_stops_after_error();
                        return Err(error);
                    }
                    continue;
                }
                Err(error) => {
                    tracing::debug!(
                        target: "chronon::ptrace::thread",
                        tid = %tid,
                        %error,
                        "failed to stop native-only thread for sampling"
                    );
                    continue;
                }
            };
            let stop_id = stopped.stop_id();
            let stopped = self.controller.guard_stopped_thread(stopped);
            let stopped_at = self.collect_stats.then(Instant::now);
            let interrupt_stop = stopped.is_interrupt_stop();

            // Capture while stopped
            let captured = time_phase!(
                self.collect_stats,
                self.stats.phase_timing.native_capture,
                self.capture
                    .capture_inner(CapturedThreadIdentity::Native(tid))
            );
            let syscall = captured.as_ref().ok().and_then(|captured| {
                pre_stop
                    .zip(self.syscall_observer.as_ref())
                    .map(|(pre_stop, observer)| {
                        observer.reconcile(pre_stop, captured.syscall, interrupt_stop)
                    })
            });
            let syscall_description = syscall.and_then(|capture| {
                if capture.snapshot().is_some()
                    && capture.snapshot() == fallback_syscall.and_then(|value| value.snapshot())
                {
                    fallback_description.take()
                } else {
                    describe_syscall(self.syscall_inspector.as_ref(), tid, capture)
                }
            });
            let resume_result = time_phase!(
                self.collect_stats,
                self.stats.phase_timing.suspend_control,
                stopped.resume(None)
            );
            record_stop_time(&mut self.stats, stopped_at);

            match (captured, resume_result) {
                (Ok(captured), Ok(())) => {
                    captures.push(CapturedNativeSample {
                        thread_id: tid,
                        state: captured,
                        status: cpu_status,
                        stop_id,
                        syscall,
                        syscall_description,
                    });
                }
                (_, Err(e)) => {
                    tracing::warn!(
                        target: "chronon::ptrace::thread",
                        tid = %tid,
                        error = %e,
                        "failed to resume thread"
                    );
                }
                (Err(error), Ok(_)) => {
                    tracing::warn!(
                        target: "chronon::unwinder::native",
                        tid = %tid,
                        error = %error,
                        "failed to capture native thread state"
                    );
                    if let Err(callback_error) = callback(
                        tid,
                        &FrameList::default(),
                        cpu_status,
                        ThreadStopState::Completed(stop_id),
                        fallback_syscall,
                        fallback_description.as_deref(),
                    ) {
                        self.release_outstanding_stops_after_error();
                        return Err(callback_error);
                    }
                }
            }
        }

        // Phase 2: Unwind + symbolize (all threads running)
        for CapturedNativeSample {
            thread_id: tid,
            state: mut captured,
            status,
            stop_id,
            syscall,
            syscall_description,
        } in captures
        {
            // Linux CapturedState owns the complete stack snapshot. Resume is
            // complete before this slower raw frame walk begins.
            let raw_result = time_phase!(
                self.collect_stats,
                self.stats.phase_timing.native_unwind,
                self.native_unwinder.unwind_captured_raw(&mut captured)
            );
            self.capture.recycle(captured);
            let frame_list = match raw_result {
                Ok(raw_stack) => {
                    let native_stack = time_phase!(
                        self.collect_stats,
                        self.stats.phase_timing.symbolization,
                        self.native_unwinder.symbolize_stack(raw_stack)
                    );
                    native_frames_to_frame_list(native_stack.frames)
                }
                Err(e) => {
                    tracing::trace!(
                        target: "chronon::unwinder::native",
                        tid = %tid,
                        error = %e,
                        "unwind failed"
                    );
                    FrameList::default()
                }
            };
            if let Err(error) = callback(
                tid,
                &frame_list,
                status,
                ThreadStopState::Completed(stop_id),
                syscall,
                syscall_description.as_deref(),
            ) {
                self.release_outstanding_stops_after_error();
                return Err(error);
            }
        }

        Ok(())
    }
}

#[cfg(target_os = "linux")]
impl CoreNativeOnlyUnwinder {
    pub(super) fn from_core_file(
        path: &Path,
        lib_method: LibDiscoveryMethod,
        native_config: NativeUnwindConfig,
        collect_stats: bool,
    ) -> Result<Self> {
        let core = CoreFileProcess::open(path, lib_method)?;
        let thread_states = core.parse_thread_states()?;

        if thread_states.is_empty() {
            return Err(chronon::Error::CoreFileHasNoThreadStates);
        }

        let mut native_unwinder =
            NativeUnwinder::for_core_file(core.shared_libs(), native_config.into())?;
        native_unwinder.prepare_core_file()?;
        let capture = CoreFileCapture::new(thread_states, core);

        Ok(Self {
            capture,
            native_unwinder,
            stats: UnwinderStats::default(),
            collect_stats,
        })
    }

    pub(super) fn get_stats(&self) -> Result<&UnwinderStats> {
        get_stats_gated(self.collect_stats, &self.stats)
    }

    /// Sample all threads in the core file and invoke the callback for each native stack.
    pub(super) fn sample_all_threads<F>(&mut self, mut callback: F) -> Result<()>
    where
        F: FnMut(
            NativeThreadId,
            &FrameList,
            ThreadStatus,
            ThreadStopState,
            Option<chronon_process::syscall::SyscallCapture>,
            Option<&str>,
        ) -> Result<()>,
    {
        if self.collect_stats {
            self.stats.total_samples += 1;
        }

        let thread_ids = self.capture.thread_ids();

        for tid in thread_ids {
            let mut captured = match self
                .capture
                .capture_inner(CapturedThreadIdentity::Native(tid))
            {
                Ok(captured) => captured,
                Err(error) => {
                    tracing::trace!(
                        target: "chronon::unwinder::native",
                        tid = %tid,
                        error = %error,
                        "failed to capture native thread state"
                    );
                    continue;
                }
            };

            let regs = captured.regs;
            let mut read_fn = |address| captured.stack.read_u64(address).ok_or(());
            let native_stack = match time_phase!(
                self.collect_stats,
                self.stats.phase_timing.native_unwind,
                self.native_unwinder
                    .unwind_with_memory_reader(&regs, &mut read_fn)
            ) {
                Ok(stack) => stack,
                Err(e) => {
                    tracing::trace!(
                        target: "chronon::unwinder::native",
                        tid = %tid,
                        error = %e,
                        "core native unwind failed"
                    );
                    continue;
                }
            };

            if native_stack.is_empty() {
                continue;
            }

            let frame_list = native_frames_to_frame_list(native_stack.frames);

            if !frame_list.is_empty() {
                callback(
                    tid,
                    &frame_list,
                    ThreadStatus::UNKNOWN,
                    ThreadStopState::None,
                    None,
                    None,
                )?;
            }
        }

        Ok(())
    }
}

#[cfg(target_os = "macos")]
impl NativeOnlyUnwinder {
    pub(super) fn new(pid: i32, config: UnwinderConfig) -> Result<Self> {
        let UnwinderConfig {
            profiling,
            native,
            collect_stats,
            ..
        } = config;
        let process = chronon_process::attach(Pid::from_raw(pid))?;
        let task_port = process.task_port().clone();
        let task = task_port.raw();
        let native_unwinder = NativeUnwinder::new(pid, task, native.into())?;

        Ok(Self {
            pid,
            native_unwinder,
            stats: UnwinderStats::default(),
            sample_count: 0,
            mode: profiling.mode,
            capture: MacOSLiveCapture::new(task, native.stack_size.get()),
            controller: ProcessController::new(pid, task),
            exit_watcher: process_exit_watcher(pid),
            collect_stats,
            _task_port: task_port,
        })
    }

    fn setup_process_controller(&mut self) -> Result<()> {
        // Seize all threads
        self.controller.seize_all_threads()?;
        Ok(())
    }

    /// Refresh aggressively during early process startup so dyld-published
    /// modules become available as soon as they appear.
    fn maybe_refresh_modules(&mut self) -> Result<()> {
        if self.sample_count <= MACOS_EAGER_MODULE_REFRESH_SAMPLES {
            self.native_unwinder.refresh_modules()?;
        } else if self.native_unwinder.check_and_refresh_modules()? {
            tracing::debug!(
                target: "chronon::unwinder::native",
                "Library change detected via dyld timestamp polling"
            );
        }
        Ok(())
    }

    /// Get thread_act_t values and their corresponding thread identifiers.
    fn enumerate_threads_with_acts(
        &self,
    ) -> Result<Vec<(u32, NativeThreadId, LibprocThreadHandle)>> {
        self.controller
            .enumerate_threads()?
            .into_iter()
            .map(|thread_act| {
                let info = chronon_unwind::get_thread_identifier(thread_act).map_err(|source| {
                    chronon::Error::NativeUnwind {
                        source: Box::new(source),
                    }
                })?;
                Ok((thread_act, info.thread_id, info.thread_handle))
            })
            .collect()
    }

    fn get_thread_cpu_status(&self, thread_handle: LibprocThreadHandle) -> ThreadStatus {
        cpu_state_to_thread_status(chronon_process::state::thread_cpu_state(
            Pid::from_raw(self.pid),
            thread_handle,
        ))
    }

    fn symbolize_after_resume(
        &mut self,
        raw_result: chronon::Result<chronon::NativeStack>,
    ) -> Option<chronon::NativeStack> {
        let raw_stack = match raw_result {
            Ok(stack) => stack,
            Err(e) => {
                tracing::trace!(
                    target: "chronon::unwinder::native",
                    error = %e,
                    "while-stopped native unwind failed"
                );
                return None;
            }
        };

        Some(time_phase!(
            self.collect_stats,
            self.stats.phase_timing.symbolization,
            self.native_unwinder.symbolize_stack(raw_stack)
        ))
    }

    /// Sample all threads and invoke the callback for each thread's stack.
    pub(super) fn sample_all_threads<F>(&mut self, mut callback: F) -> Result<()>
    where
        F: FnMut(NativeThreadId, &FrameList, ThreadStatus, ThreadStopState) -> Result<()>,
    {
        // Drain any pending events first
        if self.drain_events() {
            return Err(chronon::Error::ProcessNotFound { pid: self.pid });
        }
        self.maybe_refresh_modules()?;

        self.sample_count += 1;
        if self.collect_stats {
            self.stats.total_samples += 1;
        }

        // Get threads with their thread_act and thread_id
        let threads = self.enumerate_threads_with_acts()?;
        let mut active = threads
            .iter()
            .map(|&(port, thread_id, _)| (port, thread_id));
        self.capture.retain_threads(&mut active);

        for (thread_act, tid, thread_handle) in threads {
            let cpu_status = self.get_thread_cpu_status(thread_handle);
            if !matches!(self.mode, ProfilingMode::All) && cpu_status.should_skip(self.mode) {
                continue;
            }
            // Stop thread using ProcessController
            let stopped = match time_phase!(
                self.collect_stats,
                self.stats.phase_timing.suspend_control,
                self.controller.stop_thread_scoped(thread_act)
            ) {
                Ok(stopped) => stopped,
                Err(e) => {
                    tracing::debug!(
                        target: "chronon::mach::thread",
                        tid = %tid,
                        error = %e,
                        "failed to stop thread"
                    );
                    continue;
                }
            };
            let stopped_at = self.collect_stats.then(Instant::now);

            // Capture while stopped
            let captured = time_phase!(
                self.collect_stats,
                self.stats.phase_timing.native_capture,
                self.capture
                    .capture_inner(CapturedThreadIdentity::MachThread {
                        port: thread_act,
                        thread_id: tid,
                    })
            );
            let raw_result = captured.map(|mut captured| {
                // macOS fallback stack reads access live Mach task memory, so
                // raw frame walking must finish before the thread resumes.
                let result = time_phase!(
                    self.collect_stats,
                    self.stats.phase_timing.native_unwind,
                    self.native_unwinder.unwind_captured_raw(&mut captured)
                );
                self.capture.recycle(captured);
                result
            });

            let resume_result = time_phase!(
                self.collect_stats,
                self.stats.phase_timing.suspend_control,
                stopped.resume(None)
            );
            record_stop_time(&mut self.stats, stopped_at);
            if let Err(e) = resume_result {
                tracing::warn!(
                    target: "chronon::mach::thread",
                    tid = %tid,
                    error = %e,
                    "failed to resume thread"
                );
                continue;
            }

            let raw_result = match raw_result {
                Ok(raw_result) => raw_result,
                Err(error) => {
                    tracing::trace!(
                        target: "chronon::unwinder::native",
                        tid = %tid,
                        error = %error,
                        "failed to capture native thread state"
                    );
                    continue;
                }
            };
            let native_stack = self.symbolize_after_resume(raw_result);

            let Some(native_stack) = native_stack else {
                continue;
            };

            if native_stack.is_empty() {
                continue;
            }

            let frame_list = native_frames_to_frame_list(native_stack.frames);

            if !frame_list.is_empty() {
                callback(tid, &frame_list, cpu_status, ThreadStopState::None)?;
            }
        }

        Ok(())
    }
}
