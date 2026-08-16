//! Native-only unwinder for non-Python processes.
//!
//! Uses `ProcessController` for seize-once pattern with polling-based
//! library load notification.
#[cfg(target_os = "linux")]
mod linux_core;
#[cfg(target_os = "linux")]
mod linux_live;
#[cfg(target_os = "macos")]
mod macos;

use std::time::Instant;

use crate::{FrameList, ThreadSample, ThreadStatus, ThreadStopState};
use crate::{
    HybridFrame, NativeThreadId, NativeUnwinder, NativeUnwinderStats, ProfilingMode, Result,
    UnwinderStats,
};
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

/// Convert native frames into a `FrameList` for the dump pipeline.
fn native_frames_to_frame_list(frames: Vec<crate::NativeFrame>) -> FrameList {
    let hybrid_frames: Vec<HybridFrame> = frames.into_iter().map(HybridFrame::Native).collect();
    FrameList::from_hybrid(hybrid_frames)
}

fn native_thread_sample<'a>(
    thread_id: NativeThreadId,
    frames: &'a FrameList,
    status: ThreadStatus,
    stop_state: ThreadStopState,
    #[cfg(target_os = "linux")] syscall: Option<&'a chronon_process::syscall::SampledSyscall>,
) -> ThreadSample<'a> {
    ThreadSample {
        interpreter_id: None,
        thread_id,
        status,
        frames,
        incomplete_reason: None,
        stop_state,
        #[cfg(target_os = "linux")]
        syscall_description: syscall.and_then(|syscall| syscall.description.as_deref()),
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
struct CapturedNativeSample {
    thread_id: NativeThreadId,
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
        Ok(self.controller.detach_and_take_root_process_exit()?)
    }

    pub fn init(&mut self) -> Result<()> {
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
                tracing::debug!(target: "chronon::cli::native_unwinder",
                    pid = self.pid,
                    error = %error,
                    "target exited during native metadata preparation"
                );
                return Err(chronon_process::Error::ProcessNotFound { pid: self.pid }.into());
            }
            return Err(error);
        }

        self.setup_process_controller()?;
        Ok(())
    }

    pub fn init_for_dump(&mut self) -> Result<()> {
        self.native_unwinder.defer_symbol_loading();
        self.init()
    }

    fn target_exited(&mut self) -> bool {
        match chronon_process::state::confirm_exit_immediate(
            &mut self.exit_watcher,
            Pid::from_raw(self.pid),
        ) {
            Ok(Some(source)) => {
                tracing::debug!(target: "chronon::cli::native_unwinder",
                    pid = self.pid,
                    source,
                    "target exit confirmed during initialization"
                );
                true
            }
            Ok(None) => false,
            Err(error) => {
                tracing::debug!(target: "chronon::cli::native_unwinder", pid = self.pid, error = %error, "process exit confirmation failed");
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
