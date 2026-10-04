//! Thread stopping, native-state capture, and syscall observation.

use std::time::Instant;

use chronon_native_engine::capture_contract::{CapturedThreadIdentity, ThreadCapture};
use chronon_process::state::CpuState;
#[cfg(target_os = "linux")]
use chronon_process::ProcessMemory;
use chronon_process::{NativeThreadId, Process};
use chronon_python_engine::ThreadStateAddr;

use crate::python::stack::threads;
use crate::stats::SampleErrorKind;
use crate::time_phase;
use crate::{Error, Result};

#[cfg(target_os = "linux")]
use super::super::ThreadStopObservation;
use super::super::{
    CapturedNativeState, Initialized, RemoteUnwinder, SamplingThreadStop, StoppedThreadState,
};

impl<C: ThreadCapture> RemoteUnwinder<Process, C, Initialized> {
    /// Get native thread ID from thread state address if the Python thread state
    /// is fully initialized and carries a usable native tid.
    pub(in crate::unwinder::process_impl) fn get_thread_id_for_tstate(
        &mut self,
        tstate_addr: ThreadStateAddr,
    ) -> Result<Option<NativeThreadId>> {
        let ts = chronon_python_engine::RemoteThreadState::read(
            &self.state.handle,
            tstate_addr,
            &self.state.debug_offsets,
        )?;
        self.state.native_thread_id(&ts)
    }

    /// Stop a thread using `ProcessController` (Linux) or `ThreadStopper` (macOS).
    ///
    /// Returns a stop token or the ID of a Linux stop still pending.
    /// For core files, threads are already frozen so this returns `Unavailable`.
    /// Caller must call `resume_thread` when done.
    fn stop_thread(
        &mut self,
        tid: NativeThreadId,
        #[cfg(target_os = "linux")] defer_immediately: bool,
    ) -> Result<SamplingThreadStop> {
        #[cfg(target_os = "linux")]
        {
            // Core file threads are already frozen; no suspension needed.
            if self.is_core_file() {
                return Ok(SamplingThreadStop::Unavailable);
            }

            if let Some(controller) = self.state.process_controller.as_mut() {
                let result = time_phase!(
                    self.state.collect_stats,
                    self.state.stats.phase_timing.suspend_control,
                    {
                        if defer_immediately {
                            controller.queue_thread_stop(tid)
                        } else {
                            controller.stop_thread_deferred(tid)
                        }
                    }
                );
                match result {
                    Ok(chronon_suspend::DeferredThreadStop::Stopped(token)) => {
                        return Ok(SamplingThreadStop::Stopped(token));
                    }
                    Ok(chronon_suspend::DeferredThreadStop::Pending(stop_id)) => {
                        return Ok(SamplingThreadStop::Pending(stop_id));
                    }
                    Err(chronon_suspend::Error::ThreadNotFound { .. }) => {
                        // Thread exited between enumeration and stop;
                        // normal race condition, not actionable by the user.
                        tracing::trace!(
                            target: "chronon::ptrace::thread",
                            tid = %tid,
                            "thread exited before native unwinding"
                        );
                        return Ok(SamplingThreadStop::Unavailable);
                    }
                    Err(e) if e.is_permission_denied() || e.is_process_gone() => {
                        return Err(e.into());
                    }
                    Err(e) => {
                        tracing::warn!(
                            target: "chronon::ptrace::thread",
                            tid = %tid,
                            "failed to stop thread for native unwinding: {e}"
                        );
                        return Ok(SamplingThreadStop::Unavailable);
                    }
                }
            }

            if self.native_enabled() || self.state.profiling_config.blocking {
                tracing::warn!(
                    target: "chronon::unwinder::native",
                    "native/blocking profiling requires process controller but it was not initialized"
                );
            }

            Ok(SamplingThreadStop::Unavailable)
        }

        #[cfg(target_os = "macos")]
        {
            let collect_stats = self.state.collect_stats;
            let cached_port = self
                .state
                .mac_threads
                .iter()
                .find(|thread| thread.id == tid)
                .map(|thread| thread.port)
                .filter(|&port| {
                    crate::native::get_thread_identifier(port)
                        .is_ok_and(|info| info.thread_id == tid)
                });

            let Some(controller) = self.process_controller_mut() else {
                if self.native_enabled() || self.state.profiling_config.blocking {
                    tracing::warn!(
                        target: "chronon::unwinder::native",
                        "native/blocking profiling requires process controller but it was not initialized"
                    );
                }
                return Ok(SamplingThreadStop::Unavailable);
            };

            let thread_act = if let Some(port) = cached_port {
                port
            } else {
                let thread_acts = match controller.enumerate_threads() {
                    Ok(thread_acts) => thread_acts,
                    Err(e) => {
                        tracing::warn!(
                            target: "chronon::mach::thread",
                            tid = %tid,
                            "failed to enumerate threads for native unwinding: {e}"
                        );
                        return Ok(SamplingThreadStop::Unavailable);
                    }
                };
                let Some(thread_act) = crate::native::find_thread_act(&thread_acts, tid) else {
                    return Ok(SamplingThreadStop::Unavailable);
                };
                thread_act
            };

            let result = time_phase!(
                collect_stats,
                self.state.stats.phase_timing.suspend_control,
                controller.stop_thread(thread_act)
            );
            Ok(match result {
                Ok(token) => SamplingThreadStop::Stopped(token),
                Err(e) => {
                    tracing::warn!(
                        target: "chronon::mach::thread",
                        tid = %tid,
                        "failed to stop thread for native unwinding: {e}"
                    );
                    SamplingThreadStop::Unavailable
                }
            })
        }
    }

    /// Resume a stopped thread.
    pub(super) fn resume_thread(&mut self, stopped: chronon_suspend::ThreadStopped) -> Result<()> {
        let collect_stats = self.state.collect_stats;
        let controller = self
            .process_controller_mut()
            .ok_or(Error::NativeUnwinderUnavailable)?;
        Ok(time_phase!(
            collect_stats,
            self.state.stats.phase_timing.suspend_control,
            controller.continue_thread(stopped, None)
        )?)
    }

    /// Capture native state for a thread (assumes thread is already suspended).
    fn capture_native_state(
        &self,
        tid: NativeThreadId,
        stopped: Option<chronon_suspend::ThreadStopped>,
    ) -> Option<CapturedNativeState> {
        let capture = &self.native_capture;
        #[cfg(target_os = "linux")]
        let result = if self.is_core_file() {
            capture
                .capture_inner(CapturedThreadIdentity::Native(tid))
                .map(CapturedNativeState::Core)
        } else {
            let stopped = stopped?;
            capture
                .capture_inner(CapturedThreadIdentity::Native(stopped.tid()))
                .map(CapturedNativeState::Live)
        };

        #[cfg(target_os = "macos")]
        let result = {
            let stopped = stopped?;
            capture
                .capture_inner(CapturedThreadIdentity::MachThread {
                    port: stopped.tid(),
                    thread_id: tid,
                })
                .map(CapturedNativeState::Live)
        };

        match result {
            Ok(state) => Some(state),
            Err(_) => {
                self.state
                    .record_sample_error(SampleErrorKind::NativeRegisterCapture);
                None
            }
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn observe_syscall(
        &self,
        tid: NativeThreadId,
    ) -> Option<chronon_process::syscall::SyscallObservation> {
        if self.is_core_file() {
            return None;
        }
        self.state
            .syscall_sampler
            .as_ref()
            .map(|sampler| sampler.observe(tid))
    }

    #[cfg(target_os = "linux")]
    pub(super) fn capture_syscall(
        &self,
        state: &mut StoppedThreadState,
    ) -> Option<chronon_process::syscall::SampledSyscall> {
        let observation = state.syscall.take()?;
        let stopped = state.stop.stopped();
        let interrupt_stop = stopped.is_some_and(chronon_suspend::ThreadStopped::is_interrupt_stop);
        let captured = match (&state.native_state, stopped) {
            (Some(CapturedNativeState::Live(state) | CapturedNativeState::Core(state)), _) => {
                Some(state.syscall)
            }
            (None, Some(stopped)) => Some(
                chronon_process::syscall::SyscallSnapshot::from_stopped_thread(stopped.tid())
                    .unwrap_or_default(),
            ),
            (None, None) => None,
        };
        Some(
            self.state
                .syscall_sampler
                .as_ref()?
                .finish(observation, captured, interrupt_stop),
        )
    }

    /// Prepare a thread for unwinding by stopping it and capturing native state.
    ///
    /// Returns state that must be passed to `finish_thread_unwind` after unwinding.
    /// `observe_stop_state` records scheduler state before the stop request.
    /// Does not wait for a stop event if that state is Linux `D`.
    pub(super) fn prepare_thread_for_unwind(
        &mut self,
        tstate_addr: ThreadStateAddr,
        observe_stop_state: bool,
        allow_quiet: bool,
    ) -> Result<StoppedThreadState> {
        let Some(tid) = self.get_thread_id_for_tstate(tstate_addr)? else {
            return Ok(StoppedThreadState::default());
        };
        #[cfg(target_os = "linux")]
        let syscall = self.observe_syscall(tid);
        self.prepare_native_thread(
            tid,
            observe_stop_state,
            allow_quiet,
            #[cfg(target_os = "linux")]
            syscall,
        )
    }

    /// Prepare one thread for capture. Record its scheduler state if requested.
    ///
    /// Uses the scheduler state from the syscall read if available. Otherwise,
    /// reads procfs if `observe_stop_state` is true. Does not wait for the stop
    /// event if the state is `D` or `P`. Only `D` is uninterruptible sleep.
    pub(super) fn prepare_native_thread(
        &mut self,
        tid: NativeThreadId,
        #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] observe_stop_state: bool,
        #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] allow_quiet: bool,
        #[cfg(target_os = "linux")] syscall: Option<chronon_process::syscall::SyscallObservation>,
    ) -> Result<StoppedThreadState> {
        #[cfg(target_os = "linux")]
        let stop_observation = observe_stop_state.then(|| ThreadStopObservation {
            thread_id: tid,
            uninterruptible: syscall.as_ref().map_or_else(
                || {
                    !self.is_core_file()
                        && chronon_process::state::thread_is_uninterruptible(
                            self.state.handle.pid(),
                            tid,
                        )
                },
                chronon_process::syscall::SyscallObservation::is_uninterruptible,
            ),
        });
        #[cfg(target_os = "linux")]
        if allow_quiet
            && self.state.profiling_config.blocking
            && !self.native_enabled()
            && !self.is_core_file()
            && self
                .state
                .process_controller
                .as_ref()
                .is_some_and(|controller| !controller.has_outstanding_stop(tid))
        {
            let read = self
                .state
                .quiet_reads
                .begin(self.state.handle.pid().as_raw(), tid);
            if let Some(read) = read {
                return Ok(StoppedThreadState {
                    stop: SamplingThreadStop::Quiet(read),
                    syscall,
                    stop_observation,
                    ..StoppedThreadState::default()
                });
            }
        }
        #[cfg(target_os = "linux")]
        let defer_immediately = syscall
            .as_ref()
            .is_some_and(chronon_process::syscall::SyscallObservation::is_kernel_blocked)
            || stop_observation.is_some_and(|observation| observation.uninterruptible);
        let stop = self.stop_thread(
            tid,
            #[cfg(target_os = "linux")]
            defer_immediately,
        )?;
        let stopped_at = self.state.collect_stats.then(Instant::now);
        let native_state = if self.native_enabled() {
            time_phase!(
                self.state.collect_stats,
                self.state.stats.phase_timing.native_capture,
                self.capture_native_state(tid, stop.stopped())
            )
        } else {
            None
        };
        Ok(StoppedThreadState {
            stop,
            native_state,
            stopped_at,
            #[cfg(target_os = "linux")]
            syscall,
            #[cfg(target_os = "linux")]
            stop_observation,
        })
    }

    /// Read CPU state before suspension so cpu-mode filtering reflects the live scheduler state.
    pub(super) fn precompute_cpu_state(
        &mut self,
        tstate_addr: ThreadStateAddr,
    ) -> Option<CpuState> {
        if !self.state.profiling_config.mode.needs_cpu_state() {
            return None;
        }

        let ts = chronon_python_engine::RemoteThreadState::read(
            &self.state.handle,
            tstate_addr,
            &self.state.debug_offsets,
        )
        .ok()?;
        let tid = self.state.native_thread_id(&ts).ok().flatten()?;
        let pthread_id = ts.thread_id().ok()?;

        // Use a single pre-stop scheduler read here. A second immediate read in
        // this hot path does not improve classification and only adds overhead.
        // A second read before suspension would still describe an arbitrary
        // pre-stop instant, so one scheduler read is enough for this sample.
        // macOS caches the libproc thread-id offset here; Linux only reads.
        let core = &mut self.state;
        Some(threads::get_thread_status(core, tid, pthread_id))
    }
}
