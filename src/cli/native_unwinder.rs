//! Native-only unwinder for non-Python processes.
//!
//! Uses `ProcessController` for seize-once pattern with polling-based
//! library load notification.
#[cfg(target_os = "linux")]
use std::path::Path;
use std::time::Instant;

use chronon::python::stack::ThreadStatus;
use chronon::types::FrameList;
use chronon::{
    CapturedWhileStopped, HybridFrame, HybridStack, LiveNativeCapture, NativeThreadId,
    NativeUnwindConfig, NativeUnwinder, NativeUnwinderStats, ProfilingMode, Result, UnwinderStats,
};
use chronon_process::state::CpuState;
use chronon_process::Pid;

#[cfg(target_os = "linux")]
use chronon::{CoreFileCapture, CoreFileProcess, LibDiscoveryMethod, LinuxLiveCapture};

#[cfg(target_os = "linux")]
use chronon_process::ThreadCapture;

#[cfg(target_os = "linux")]
use chronon_suspend::ProcessController;

#[cfg(target_os = "macos")]
use chronon::{MacOSLiveCapture, MACOS_EAGER_MODULE_REFRESH_SAMPLES};

#[cfg(target_os = "macos")]
use chronon_process::LibprocThreadHandle;

#[cfg(target_os = "macos")]
use chronon_suspend::ProcessController;

/// Convert native frames into a `FrameList` for the dump pipeline.
fn native_frames_to_frame_list(frames: Vec<chronon::NativeFrame>) -> FrameList {
    let hybrid_frames: Vec<HybridFrame> = frames.into_iter().map(HybridFrame::Native).collect();
    let hybrid_stack = HybridStack::with_frames(hybrid_frames);
    FrameList::from_hybrid(hybrid_stack)
}

#[inline]
fn record_stop_time(stats: &mut UnwinderStats, stopped_at: Option<Instant>) {
    if let Some(stopped_at) = stopped_at {
        stats.target_stop_time += stopped_at.elapsed();
    }
}

use chronon_unwind::{stats_do, time_phase};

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
fn should_capture_thread(
    mode: ProfilingMode,
    skip_non_matching_threads: bool,
    status: ThreadStatus,
) -> bool {
    !skip_non_matching_threads || !status.should_skip(mode)
}

#[inline]
fn cpu_state_to_thread_status(state: CpuState) -> ThreadStatus {
    match state {
        CpuState::Running => ThreadStatus::ON_CPU,
        CpuState::Idle => ThreadStatus::empty(),
        CpuState::Unknown => ThreadStatus::UNKNOWN,
    }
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
pub struct NativeOnlyUnwinder {
    /// Target process ID.
    pub pid: i32,
    native_unwinder: NativeUnwinder,
    /// Unwinder statistics.
    pub stats: UnwinderStats,
    sample_count: u64,
    mode: ProfilingMode,
    skip_non_matching_threads: bool,
    capture: LinuxLiveCapture,
    controller: ProcessController,
    exit_watcher: Option<chronon_process::state::ProcessExitWatcher>,
    collect_stats: bool,

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    r_debug_reader: Option<
        chronon::native::r_debug::RDebugReader<chronon_process::process::linux::LinuxProcess>,
    >,
}

/// Native-only unwinder for Linux core files, without Python runtime discovery.
#[cfg(target_os = "linux")]
pub struct CoreNativeOnlyUnwinder {
    capture: CoreFileCapture<CoreFileProcess>,
    native_unwinder: NativeUnwinder,
    /// Unwinder statistics.
    pub stats: UnwinderStats,
    collect_stats: bool,
}

#[cfg(target_os = "macos")]
pub struct NativeOnlyUnwinder {
    /// Target process ID.
    pub pid: i32,
    native_unwinder: NativeUnwinder,
    /// Unwinder statistics.
    pub stats: UnwinderStats,
    sample_count: u64,
    mode: ProfilingMode,
    skip_non_matching_threads: bool,
    capture: MacOSLiveCapture,
    controller: ProcessController,
    exit_watcher: Option<chronon_process::state::ProcessExitWatcher>,
    collect_stats: bool,
    /// Keep the Mach task port alive for the lifetime of the unwinder.
    _task_port: std::sync::Arc<chronon_process::process::macos::OwnedMachPort>,
}

impl NativeOnlyUnwinder {
    pub fn get_stats(&self) -> Result<&UnwinderStats> {
        get_stats_gated(self.collect_stats, &self.stats)
    }

    /// Native unwinder statistics (frames unwound, symbols resolved, etc.).
    pub fn native_unwinder_stats(&self) -> &NativeUnwinderStats {
        self.native_unwinder.stats()
    }

    pub fn detach_and_take_root_process_exit(
        &mut self,
    ) -> Result<Option<chronon_suspend::ProcessExit>> {
        self.controller.detach_and_take_root_process_exit()
    }

    pub fn init(&mut self) -> Result<()> {
        self.native_unwinder.refresh_modules()?;
        self.setup_process_controller()?;
        Ok(())
    }

    fn drain_events(&mut self) -> bool {
        chronon_suspend::drain_and_confirm_exit(
            &mut self.controller,
            &mut self.exit_watcher,
            self.pid,
        )
    }
}

#[cfg(target_os = "linux")]
impl NativeOnlyUnwinder {
    pub fn new(
        pid: i32,
        mode: ProfilingMode,
        native_config: NativeUnwindConfig,
        collect_stats: bool,
    ) -> Result<Self> {
        let config = native_config.into();
        let native_unwinder = NativeUnwinder::new(pid, config)?;
        let capture = LinuxLiveCapture::new(pid, native_config.stack_size.get());
        let controller = ProcessController::new(pid);
        let exit_watcher = process_exit_watcher(pid);

        Ok(Self {
            pid,
            native_unwinder,
            stats: UnwinderStats::default(),
            sample_count: 0,
            mode,
            skip_non_matching_threads: !matches!(mode, ProfilingMode::All),
            capture,
            controller,
            exit_watcher,
            collect_stats,
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            r_debug_reader: None,
        })
    }

    fn setup_process_controller(&mut self) -> Result<()> {
        // Seize all threads
        self.controller.seize_all_threads()?;

        // Create r_debug reader for polling-based library change detection
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        {
            match chronon_process::process::linux::LinuxProcess::new(self.pid) {
                Ok(process) => {
                    self.r_debug_reader =
                        match chronon::native::r_debug::RDebugReader::new(self.pid, process) {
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
                        };
                }
                Err(e) => {
                    tracing::debug!(
                        target: "chronon::unwinder::native",
                        pid = self.pid,
                        error = %e,
                        "r_debug polling unavailable: failed to open process handle"
                    );
                }
            }
        }

        Ok(())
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

    /// Sample all threads and invoke the callback for each thread's stack.
    pub fn sample_all_threads<F>(&mut self, mut callback: F) -> Result<()>
    where
        F: FnMut(NativeThreadId, &FrameList, ThreadStatus) -> Result<()>,
    {
        // Drain any pending events first
        if self.drain_events() {
            return Err(chronon::Error::ProcessNotFound { pid: self.pid });
        }
        self.maybe_refresh_modules()?;

        self.sample_count += 1;
        stats_do!(self.collect_stats, {
            self.stats.total_samples += 1;
        });

        let thread_ids = self.enumerate_threads()?;

        // Phase 1: Capture each thread
        let mut captures: Vec<(
            NativeThreadId,
            LiveNativeCapture<CapturedWhileStopped>,
            chronon_suspend::ThreadResumed,
            ThreadStatus,
        )> = Vec::with_capacity(thread_ids.len());

        for tid in thread_ids {
            let cpu_status = self.get_thread_cpu_status(tid);
            if !should_capture_thread(self.mode, self.skip_non_matching_threads, cpu_status) {
                continue;
            }

            // Stop thread using ProcessController (PTRACE_INTERRUPT)
            let Ok(stopped) = time_phase!(
                self.collect_stats,
                self.stats.phase_timing.suspend_control,
                self.controller.stop_thread_scoped(tid)
            ) else {
                continue;
            };
            let stopped_at = self.collect_stats.then(Instant::now);

            // Capture while stopped
            let captured = time_phase!(
                self.collect_stats,
                self.stats.phase_timing.native_capture,
                LiveNativeCapture::capture(&self.capture, stopped.token()?)
            );
            let resume_result = time_phase!(
                self.collect_stats,
                self.stats.phase_timing.suspend_control,
                stopped.resume(None)
            );
            record_stop_time(&mut self.stats, stopped_at);

            match (captured, resume_result) {
                (Ok(captured), Ok(resumed)) => {
                    captures.push((tid, captured, resumed, cpu_status));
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
                }
            }
        }

        // Phase 2: Unwind + symbolize (all threads running)
        for (tid, captured, resumed, status) in captures {
            let Ok(mut captured) = captured.after_resume(resumed) else {
                tracing::warn!(
                    target: "chronon::unwinder::native",
                    "Skipped native unwind for {} due to mismatched resume token",
                    tid
                );
                continue;
            };
            let raw_result = time_phase!(
                self.collect_stats,
                self.stats.phase_timing.native_unwind,
                self.native_unwinder.unwind_live_raw(&mut captured)
            );
            self.capture.recycle(captured.into_captured());
            let raw_stack = match raw_result {
                Ok(stack) => stack,
                Err(e) => {
                    tracing::trace!(
                        target: "chronon::unwinder::native",
                        tid = %tid,
                        error = %e,
                        "unwind failed"
                    );
                    continue;
                }
            };
            let native_stack = time_phase!(
                self.collect_stats,
                self.stats.phase_timing.symbolization,
                self.native_unwinder.symbolize_stack(raw_stack)
            );

            if native_stack.is_empty() {
                continue;
            }

            let frame_list = native_frames_to_frame_list(native_stack.frames);

            if !frame_list.is_empty() {
                callback(tid, &frame_list, status)?;
            }
        }

        Ok(())
    }
}

#[cfg(target_os = "linux")]
impl CoreNativeOnlyUnwinder {
    pub fn from_core_file(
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

        let native_unwinder =
            NativeUnwinder::for_core_file(core.shared_libs(), native_config.into())?;
        let capture = CoreFileCapture::new(thread_states, core);

        Ok(Self {
            capture,
            native_unwinder,
            stats: UnwinderStats::default(),
            collect_stats,
        })
    }

    pub fn get_stats(&self) -> Result<&UnwinderStats> {
        get_stats_gated(self.collect_stats, &self.stats)
    }

    /// Sample all threads in the core file and invoke the callback for each native stack.
    pub fn sample_all_threads<F>(&mut self, mut callback: F) -> Result<()>
    where
        F: FnMut(NativeThreadId, &FrameList, ThreadStatus) -> Result<()>,
    {
        stats_do!(self.collect_stats, {
            self.stats.total_samples += 1;
        });

        let thread_ids: Vec<NativeThreadId> = self
            .capture
            .thread_states
            .iter()
            .map(|state| state.tid)
            .collect();

        for tid in thread_ids {
            let mut captured = match self.capture.capture_inner(tid) {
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
            let mut read_fn = captured.stack.as_detailed_read_fn();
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
                callback(tid, &frame_list, ThreadStatus::UNKNOWN)?;
            }
        }

        Ok(())
    }
}

#[cfg(target_os = "macos")]
impl NativeOnlyUnwinder {
    pub fn new(
        pid: i32,
        mode: ProfilingMode,
        native_config: NativeUnwindConfig,
        collect_stats: bool,
    ) -> Result<Self> {
        let process = chronon::attach(pid)?;
        let task_port = process
            .task_port()
            .ok_or(chronon::Error::AttachedProcessTaskPortUnavailable { pid })?;
        let task_port = task_port.clone();
        let task = task_port.raw();
        let config = native_config.into();
        let native_unwinder = NativeUnwinder::new(pid, task, config)?;
        let capture = MacOSLiveCapture::new(task, native_config.stack_size.get());
        let controller = ProcessController::new(pid, task);
        let exit_watcher = process_exit_watcher(pid);

        Ok(Self {
            pid,
            native_unwinder,
            stats: UnwinderStats::default(),
            sample_count: 0,
            mode,
            skip_non_matching_threads: !matches!(mode, ProfilingMode::All),
            capture,
            controller,
            exit_watcher,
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
                let info =
                    chronon::native::mach::get_thread_identifier(thread_act).map_err(|source| {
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
    pub fn sample_all_threads<F>(&mut self, mut callback: F) -> Result<()>
    where
        F: FnMut(NativeThreadId, &FrameList, ThreadStatus) -> Result<()>,
    {
        // Drain any pending events first
        if self.drain_events() {
            return Err(chronon::Error::ProcessNotFound { pid: self.pid });
        }
        self.maybe_refresh_modules()?;

        self.sample_count += 1;
        stats_do!(self.collect_stats, {
            self.stats.total_samples += 1;
        });

        // Get threads with their thread_act and thread_id
        let threads = self.enumerate_threads_with_acts()?;

        for (thread_act, tid, thread_handle) in threads {
            let cpu_status = self.get_thread_cpu_status(thread_handle);
            if !should_capture_thread(self.mode, self.skip_non_matching_threads, cpu_status) {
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
            let mut captured = time_phase!(
                self.collect_stats,
                self.stats.phase_timing.native_capture,
                LiveNativeCapture::<CapturedWhileStopped>::capture_for_tid(
                    &self.capture,
                    tid,
                    stopped.token()?,
                )
            );
            let raw_result = captured.as_mut().map(|captured| {
                time_phase!(
                    self.collect_stats,
                    self.stats.phase_timing.native_unwind,
                    self.native_unwinder.unwind_while_stopped(captured)
                )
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
                callback(tid, &frame_list, cpu_status)?;
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_capture_thread_cpu_mode() {
        assert!(should_capture_thread(
            ProfilingMode::Cpu,
            true,
            ThreadStatus::ON_CPU
        ));
        assert!(!should_capture_thread(
            ProfilingMode::Cpu,
            true,
            ThreadStatus::empty()
        ));
        assert!(!should_capture_thread(
            ProfilingMode::Cpu,
            true,
            ThreadStatus::UNKNOWN
        ));
    }

    #[test]
    fn test_should_capture_thread_wall_and_all_modes() {
        assert!(should_capture_thread(
            ProfilingMode::Wall,
            true,
            ThreadStatus::empty()
        ));
        assert!(should_capture_thread(
            ProfilingMode::All,
            false,
            ThreadStatus::empty()
        ));
    }
}
