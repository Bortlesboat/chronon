//! Native-only unwinder for non-Python processes.
//!
//! Uses `ProcessController` for seize-once pattern with polling-based
//! library load notification.
#[cfg(target_os = "linux")]
use std::path::Path;

use chronon::python::stack::ThreadStatus;
use chronon::types::FrameList;
use chronon::{
    CapturedWhileStopped, HybridFrame, HybridStack, LiveNativeCapture, NativeUnwindConfig,
    NativeUnwinder, ProfilingMode, Result, UnwinderStats,
};
use chronon_process::state::CpuState;

#[cfg(target_os = "linux")]
use chronon::{CoreFileCapture, CoreFileProcess, LibDiscoveryMethod, LinuxLiveCapture};

#[cfg(target_os = "linux")]
use chronon::NativeThreadId;

#[cfg(target_os = "linux")]
use chronon_process::ThreadCapture;

#[cfg(target_os = "linux")]
use chronon_suspend::ProcessController;

#[cfg(target_os = "macos")]
use chronon::{MacOSLiveCapture, MACOS_EAGER_MODULE_REFRESH_SAMPLES};

#[cfg(target_os = "macos")]
use chronon_suspend::ProcessController;

/// Convert native frames into a `FrameList` for the dump pipeline.
fn native_frames_to_frame_list(frames: Vec<chronon::NativeFrame>) -> FrameList {
    let hybrid_frames: Vec<HybridFrame> = frames.into_iter().map(HybridFrame::Native).collect();
    let hybrid_stack = HybridStack::with_frames(hybrid_frames);
    FrameList::from_hybrid(hybrid_stack)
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
    /// Keep the Mach task port alive for the lifetime of the unwinder.
    _task_port: std::sync::Arc<chronon_process::process::macos::OwnedMachPort>,
}

#[cfg(target_os = "linux")]
impl NativeOnlyUnwinder {
    pub fn new(pid: i32, mode: ProfilingMode, native_config: NativeUnwindConfig) -> Result<Self> {
        let config = native_config.native_engine_config();
        let native_unwinder = NativeUnwinder::new(pid, config)?;
        let capture = LinuxLiveCapture::new(pid, native_config.capture_stack_size());
        let controller = ProcessController::new(pid);

        Ok(Self {
            pid,
            native_unwinder,
            stats: UnwinderStats::default(),
            sample_count: 0,
            mode,
            skip_non_matching_threads: !matches!(mode, ProfilingMode::All),
            capture,
            controller,
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            r_debug_reader: None,
        })
    }

    pub fn init(&mut self) -> Result<()> {
        self.native_unwinder.refresh_modules()?;
        self.setup_process_controller()?;
        Ok(())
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
                        chronon::native::r_debug::RDebugReader::new(self.pid, process);
                }
                Err(e) => {
                    tracing::debug!(pid = self.pid, error = %e, "r_debug polling unavailable: failed to open process handle");
                }
            }
        }

        Ok(())
    }

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    fn maybe_refresh_modules(&mut self) {
        if self
            .native_unwinder
            .check_and_refresh_modules(self.r_debug_reader.as_ref())
        {
            tracing::debug!("Library change detected via r_debug polling");
        }
    }

    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    fn maybe_refresh_modules(&mut self) {
        // No polling support on this architecture
    }

    fn drain_events(&mut self) {
        if let Err(e) = self.controller.drain_events() {
            tracing::trace!(pid = self.pid, error = %e, "drain_events failed");
        }
    }

    fn enumerate_threads(&self) -> Vec<i32> {
        match self.controller.enumerate_threads() {
            Ok(tids) => tids,
            Err(e) => {
                tracing::debug!(pid = self.pid, error = %e, "thread enumeration failed");
                Vec::new()
            }
        }
    }

    fn get_thread_cpu_status(&self, tid: i32) -> ThreadStatus {
        cpu_state_to_thread_status(chronon_process::state::thread_cpu_state(
            self.pid,
            NativeThreadId::new(tid as u64),
        ))
    }

    fn capture_thread(
        &self,
        stopped: chronon_suspend::ThreadStopped,
    ) -> Option<LiveNativeCapture<CapturedWhileStopped>> {
        LiveNativeCapture::capture(&self.capture, stopped)
    }

    /// Sample all threads and invoke the callback for each thread's stack.
    pub fn sample_all_threads<F>(&mut self, mut callback: F) -> Result<()>
    where
        F: FnMut(u64, &FrameList, ThreadStatus) -> Result<()>,
    {
        // Drain any pending events first
        self.drain_events();
        self.maybe_refresh_modules();

        self.sample_count += 1;
        self.stats.total_samples += 1;

        let thread_ids = self.enumerate_threads();

        // Phase 1: Capture each thread
        let mut captures: Vec<(
            i32,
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
            let Ok(stopped) = self.controller.stop_thread(tid) else {
                continue;
            };

            // Capture while stopped
            if let Some(captured) = self.capture_thread(stopped) {
                match self.controller.continue_thread(stopped, None) {
                    Ok(resumed) => captures.push((tid, captured, resumed, cpu_status)),
                    Err(e) => tracing::warn!("Failed to resume thread {}: {:?}", tid, e),
                }
            } else if let Err(e) = self.controller.continue_thread(stopped, None) {
                tracing::warn!(tid, error = %e, "failed to resume thread after capture failure");
            }
        }

        // Phase 2: Unwind + symbolize (all threads running)
        for (tid, captured, resumed, status) in captures {
            let Ok(mut captured) = captured.after_resume(resumed) else {
                tracing::warn!(
                    "Skipped native unwind for {} due to mismatched resume token",
                    tid
                );
                continue;
            };
            let native_stack = match self.native_unwinder.unwind_live(&mut captured) {
                Ok(stack) => stack,
                Err(e) => {
                    tracing::trace!("Unwind failed for {}: {}", tid, e);
                    continue;
                }
            };

            if native_stack.is_empty() {
                continue;
            }

            let frame_list = native_frames_to_frame_list(native_stack.frames);

            if !frame_list.is_empty() {
                callback(tid as u64, &frame_list, status)?;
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
    ) -> Result<Self> {
        let core = CoreFileProcess::open(path, lib_method)?;
        let thread_states = core.parse_thread_states().map_err(|e| {
            chronon::Error::RuntimeError(format!(
                "Failed to parse thread states from core file: {e}"
            ))
        })?;

        if thread_states.is_empty() {
            return Err(chronon::Error::RuntimeError(
                "No thread states found in core file".to_string(),
            ));
        }

        let native_unwinder = NativeUnwinder::for_core_file(
            core.shared_libs(),
            native_config.native_engine_config(),
        )?;
        let capture = CoreFileCapture::new(thread_states, core);

        Ok(Self {
            capture,
            native_unwinder,
            stats: UnwinderStats::default(),
        })
    }

    /// Sample all threads in the core file and invoke the callback for each native stack.
    pub fn sample_all_threads<F>(&mut self, mut callback: F) -> Result<()>
    where
        F: FnMut(u64, &FrameList, ThreadStatus) -> Result<()>,
    {
        self.stats.total_samples += 1;

        let thread_ids: Vec<u64> = self
            .capture
            .thread_states
            .iter()
            .map(|state| state.tid as u64)
            .collect();

        for tid in thread_ids {
            let Some(mut captured) = self.capture.capture_inner(NativeThreadId::new(tid)) else {
                continue;
            };

            let regs = captured.regs;
            let mut read_fn = captured.stack.as_read_fn();
            let native_stack = match self
                .native_unwinder
                .unwind_with_memory_reader(&regs, &mut read_fn)
            {
                Ok(stack) => stack,
                Err(e) => {
                    tracing::trace!("Core native unwind failed for {}: {}", tid, e);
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
    pub fn new(pid: i32, mode: ProfilingMode, native_config: NativeUnwindConfig) -> Result<Self> {
        let process = chronon::attach(pid)?;
        let task_port = process
            .task_port()
            .expect("attach() returns a real process")
            .clone();
        let task = task_port.raw();
        let config = native_config.native_engine_config();
        let native_unwinder = NativeUnwinder::new(pid, task, config)?;
        let capture = MacOSLiveCapture::new(task, native_config.capture_stack_size());
        let controller = ProcessController::new(pid, task);

        Ok(Self {
            pid,
            native_unwinder,
            stats: UnwinderStats::default(),
            sample_count: 0,
            mode,
            skip_non_matching_threads: !matches!(mode, ProfilingMode::All),
            capture,
            controller,
            _task_port: task_port,
        })
    }

    pub fn init(&mut self) -> Result<()> {
        self.native_unwinder.refresh_modules()?;
        self.setup_process_controller()?;
        Ok(())
    }

    fn setup_process_controller(&mut self) -> Result<()> {
        // Seize all threads
        self.controller.seize_all_threads()?;
        Ok(())
    }

    /// Refresh aggressively during early process startup so dyld-published
    /// modules become available as soon as they appear.
    fn maybe_refresh_modules(&mut self) {
        if self.sample_count <= MACOS_EAGER_MODULE_REFRESH_SAMPLES {
            if let Err(e) = self.native_unwinder.refresh_modules() {
                tracing::trace!(
                    sample = self.sample_count,
                    error = %e,
                    "eager macOS native module refresh failed"
                );
            }
        } else if self.native_unwinder.check_and_refresh_modules() {
            tracing::debug!("Library change detected via dyld timestamp polling");
        }
    }

    fn drain_events(&mut self) {
        if let Err(e) = self.controller.drain_events() {
            tracing::trace!(pid = self.pid, error = %e, "drain_events failed");
        }
    }

    /// Get thread_act_t values and their corresponding thread identifiers.
    fn enumerate_threads_with_acts(&self) -> Vec<(u32, u64, u64)> {
        self.controller
            .enumerate_threads()
            .into_iter()
            .filter_map(|thread_act| {
                let info = chronon::native::mach::get_thread_identifier(thread_act).ok()?;
                Some((thread_act, info.thread_id, info.thread_handle))
            })
            .collect()
    }

    fn get_thread_cpu_status(&self, thread_handle: u64) -> ThreadStatus {
        cpu_state_to_thread_status(chronon_process::state::thread_cpu_state(
            self.pid,
            chronon_process::NativeThreadId::new(thread_handle),
        ))
    }

    fn stop_thread_act(&mut self, thread_act: u32) -> Result<chronon_suspend::ThreadStopped> {
        self.controller
            .stop_thread(thread_act)
            .map_err(|e| chronon::Error::RuntimeError(format!("stop_thread failed: {e}")))
    }

    fn continue_thread_act(
        &mut self,
        stopped: chronon_suspend::ThreadStopped,
    ) -> Result<chronon_suspend::ThreadResumed> {
        self.controller
            .continue_thread(stopped, None)
            .map_err(|e| chronon::Error::RuntimeError(format!("continue_thread failed: {e}")))
    }

    fn capture_thread(
        &self,
        native_tid: u64,
        stopped: chronon_suspend::ThreadStopped,
    ) -> Option<LiveNativeCapture<CapturedWhileStopped>> {
        LiveNativeCapture::<CapturedWhileStopped>::capture_for_tid(
            &self.capture,
            chronon_process::NativeThreadId::new(native_tid),
            stopped,
        )
    }

    fn symbolize_after_resume(
        &mut self,
        raw_result: chronon::Result<chronon::NativeStack>,
    ) -> Option<chronon::NativeStack> {
        let raw_stack = match raw_result {
            Ok(stack) => stack,
            Err(e) => {
                tracing::trace!("While-stopped native unwind failed: {}", e);
                return None;
            }
        };

        Some(self.native_unwinder.symbolize_stack(raw_stack))
    }

    /// Sample all threads and invoke the callback for each thread's stack.
    pub fn sample_all_threads<F>(&mut self, mut callback: F) -> Result<()>
    where
        F: FnMut(u64, &FrameList, ThreadStatus) -> Result<()>,
    {
        // Drain any pending events first
        self.drain_events();
        self.maybe_refresh_modules();

        self.sample_count += 1;
        self.stats.total_samples += 1;

        // Get threads with their thread_act and thread_id
        let threads = self.enumerate_threads_with_acts();

        for (thread_act, tid, thread_handle) in threads {
            let cpu_status = self.get_thread_cpu_status(thread_handle);
            if !should_capture_thread(self.mode, self.skip_non_matching_threads, cpu_status) {
                continue;
            }
            // Stop thread using ProcessController
            let stopped = match self.stop_thread_act(thread_act) {
                Ok(stopped) => stopped,
                Err(e) => {
                    tracing::debug!("Failed to stop thread {}: {:?}", tid, e);
                    continue;
                }
            };

            // Capture while stopped
            let Some(mut captured) = self.capture_thread(tid, stopped) else {
                if let Err(e) = self.continue_thread_act(stopped) {
                    tracing::warn!("Failed to resume thread {}: {:?}", tid, e);
                }
                continue;
            };

            let raw_result = self.native_unwinder.unwind_while_stopped(&mut captured);

            match self.continue_thread_act(stopped) {
                Ok(_resumed) => {}
                Err(e) => {
                    tracing::warn!("Failed to resume thread {}: {:?}", tid, e);
                    continue;
                }
            }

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
