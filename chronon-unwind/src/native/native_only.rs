//! Native-only unwinder for non-Python processes.
//!
//! Uses `ProcessController` for seize-once pattern with polling-based
//! library load notification.
//! Native-only sampling for live processes and Linux core files.
#[cfg(target_os = "linux")]
mod linux_core;
#[cfg(target_os = "linux")]
mod linux_live;
#[cfg(target_os = "macos")]
mod macos;

use std::time::Instant;

use crate::{FrameList, ThreadSample, ThreadStatus};
use crate::{NativeUnwinder, NativeUnwinderStats, ProfilingMode, Result, UnwinderStats};
#[cfg(target_os = "linux")]
use chronon_process::capture::CapturedState;
use chronon_process::state::CpuState;
use chronon_process::Pid;

#[cfg(target_os = "linux")]
use crate::{CoreFileCapture, LinuxLiveCapture};
#[cfg(target_os = "linux")]
use chronon_process::CoreFileProcess;

#[cfg(target_os = "linux")]
use chronon_suspend::ProcessController;

#[cfg(target_os = "macos")]
use crate::MacOSLiveCapture;

#[cfg(target_os = "macos")]
use chronon_suspend::ProcessController;

fn split_processed_stack(
    stack: crate::native::ProcessedNativeStack,
) -> (FrameList, Option<crate::RawNativeStack>) {
    match stack {
        crate::native::ProcessedNativeStack::Inline(stack) => {
            (FrameList::from_native(stack.into_frames()), None)
        }
        crate::native::ProcessedNativeStack::Deferred(stack) => (FrameList::default(), Some(stack)),
    }
}

fn captured_native_thread_sample<'a>(
    thread_id: crate::NativeThreadId,
    frames: &'a FrameList,
    status: ThreadStatus,
    raw_native: Option<crate::RawNativeStack>,
    stop_state: crate::ThreadStopState,
    #[cfg(target_os = "linux")] syscall: Option<&'a chronon_process::syscall::SampledSyscall>,
) -> crate::CapturedThreadSample<'a> {
    crate::CapturedThreadSample {
        sample: ThreadSample {
            interpreter_id: None,
            thread_id,
            status,
            frames,
            incomplete_reason: None,
            stop_state,
            #[cfg(target_os = "linux")]
            syscall_description: syscall.and_then(|syscall| syscall.description.as_deref()),
        },
        raw_native,
        fatal_native_truncation: crate::FatalNativeTruncation::KeepPartial,
    }
}

#[inline]
fn record_stop_time(stats: &mut UnwinderStats, stopped_at: Option<Instant>) {
    if let Some(stopped_at) = stopped_at {
        stats.target_stop_time += stopped_at.elapsed();
    }
}

/// Return a reference to the stats when collection is enabled, or an error
/// indicating that stats were not requested. Shared by all NativeOnlyUnwinder
/// platform implementations.
#[inline]
fn get_stats_gated(collect_stats: bool, stats: &UnwinderStats) -> Result<&UnwinderStats> {
    if collect_stats {
        Ok(stats)
    } else {
        Err(crate::Error::StatisticsCollectionDisabled)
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

fn process_exit_watcher(pid: i32) -> Option<chronon_process::state::ProcessExitWatcher> {
    match chronon_process::state::ProcessExitWatcher::try_new(Pid::from_raw(pid)) {
        Ok(watcher) => Some(watcher),
        Err(error) => {
            tracing::debug!(target: "chronon::cli::native_unwinder", pid, error = %error, "process exit watcher unavailable");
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
    mode: ProfilingMode,
    capture: LinuxLiveCapture,
    controller: ProcessController,
    exit_watcher: Option<chronon_process::state::ProcessExitWatcher>,
    collect_stats: bool,
    process: chronon_process::LinuxProcess,
    syscall_sampler: Option<chronon_process::syscall::SyscallSampler>,

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    r_debug_reader: Option<crate::RDebugReader<chronon_process::process::linux::LinuxProcess>>,
}

#[cfg(target_os = "linux")]
/// One stopped Linux thread and the native state captured from that stop.
struct CapturedNativeSample {
    thread_id: crate::NativeThreadId,
    state: CapturedState,
    status: ThreadStatus,
    stop_id: u64,
    syscall: Option<chronon_process::syscall::SampledSyscall>,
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
/// Native-only unwinder for profiling non-Python processes.
pub struct NativeOnlyUnwinder {
    /// Target process ID.
    pub pid: i32,
    native_unwinder: NativeUnwinder,
    /// Unwinder statistics.
    pub stats: UnwinderStats,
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
    /// Create a native-only unwinder that processes frames on the sampling thread.
    pub fn new(pid: i32, config: crate::UnwinderConfig) -> Result<Self> {
        Self::new_with_processing(pid, config, crate::native::NativeProcessing::Immediate)
    }

    #[doc(hidden)]
    pub fn new_deferred(pid: i32, config: crate::UnwinderConfig) -> Result<Self> {
        Self::new_with_processing(pid, config, crate::native::NativeProcessing::Deferred)
    }

    /// Sample selected OS threads and invoke `callback` for usable results.
    ///
    /// Per-thread capture failures are skipped. A callback error stops the
    /// sample and is returned.
    pub fn sample_all_threads<F>(&mut self, mut callback: F) -> Result<()>
    where
        F: FnMut(ThreadSample<'_>) -> Result<()>,
    {
        self.sample_all_threads_impl(&mut |sample| callback(sample.sample))
    }

    #[must_use]
    #[doc(hidden)]
    pub fn deferred_native_setup(&self) -> crate::native::DeferredNativeSetup {
        self.native_unwinder
            .deferred_native_setup(self.collect_stats)
    }

    #[doc(hidden)]
    pub fn capture_deferred_batch(
        &mut self,
        state: &mut crate::native::DeferredCaptureState,
        reuse: crate::native::CapturedSampleBatch,
    ) -> (crate::native::CapturedSampleBatch, u32, Result<()>) {
        let mut batch = reuse;
        let outcome = self.sample_all_threads_impl(&mut |sample| {
            state.push(&mut batch, sample);
            Ok(())
        });
        self.native_unwinder
            .update_deferred_batch(state, &mut batch);
        let thread_count = batch.thread_count();
        (batch, thread_count, outcome)
    }

    #[doc(hidden)]
    pub fn record_deferred_symbolization(&mut self, stats: crate::NativeProcessorStats) {
        self.native_unwinder.record_deferred_symbolization(&stats);
        if self.collect_stats {
            stats.record_processing_stats(&mut self.stats);
        }
    }

    /// Return statistics when collection was enabled in the config.
    pub fn get_stats(&self) -> Result<&UnwinderStats> {
        get_stats_gated(self.collect_stats, &self.stats)
    }

    /// Native unwinder statistics (frames unwound, symbols resolved, etc.).
    pub fn native_unwinder_stats(&self) -> &NativeUnwinderStats {
        self.native_unwinder.stats()
    }

    /// Detach all controlled threads and return a root-process exit captured during sampling.
    pub fn detach_and_take_root_process_exit(
        &mut self,
    ) -> Result<Option<chronon_suspend::ProcessExit>> {
        Ok(self.controller.detach_and_take_root_process_exit()?)
    }

    /// Detach the process controller while preserving any observed root exit.
    #[cfg(target_os = "linux")]
    pub fn detach(&mut self) -> Result<()> {
        Ok(self.controller.detach()?)
    }

    /// Load modules and initialize thread control for a live target.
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

    /// Drop image-specific state and load the replacement process image.
    pub fn handle_exec_transition(&mut self) -> Result<()> {
        #[cfg(target_os = "linux")]
        {
            self.process.invalidate_memory_handles();
            self.native_unwinder.reset_after_exec()?;
            self.setup_r_debug_reader();
        }
        Ok(())
    }
}
