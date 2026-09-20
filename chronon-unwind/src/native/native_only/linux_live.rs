//! Live Linux native-only unwinding.

use super::{
    captured_native_thread_sample, cpu_state_to_thread_status, process_exit_watcher,
    record_stop_time, split_processed_stack, CapturedNativeSample, NativeOnlyUnwinder,
};
use crate::native::NativeProcessing;
use crate::stats::record_native_unwind_outcome;
use crate::{
    time_phase, FrameList, LinuxLiveCapture, NativeThreadId, NativeUnwinder, ProfilingMode, Result,
    ThreadStopState, UnwinderConfig, UnwinderStats,
};
use chronon_process::capture::{CapturedThreadIdentity, ThreadCapture};
use chronon_process::Pid;
use chronon_suspend::ProcessController;
use std::time::Instant;

#[cfg(target_os = "linux")]
impl NativeOnlyUnwinder {
    pub(super) fn new_with_processing(
        pid: i32,
        config: UnwinderConfig,
        processing: NativeProcessing,
    ) -> Result<Self> {
        let UnwinderConfig {
            profiling,
            native,
            attach,
            collect_stats,
            ..
        } = config;
        let capture_syscalls = profiling.capture_syscalls;
        let process = chronon_process::LinuxProcess::with_options(pid, attach)?;
        let native_unwinder =
            NativeUnwinder::with_process(process.clone(), None, native.engine, processing)?;
        let capture = LinuxLiveCapture::with_process(process.clone(), native.stack_size.get())
            .with_syscall_capture(capture_syscalls);
        let syscall_sampler = capture_syscalls
            .then_some(Pid::from_raw(pid))
            .and_then(chronon_process::syscall::SyscallSampler::new);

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
            syscall_sampler,
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            r_debug_reader: None,
        })
    }

    pub(super) fn setup_process_controller(&mut self) -> Result<()> {
        self.controller.seize_all_threads()?;
        self.setup_r_debug_reader();
        Ok(())
    }

    pub(super) fn setup_r_debug_reader(&mut self) {
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        {
            self.r_debug_reader = match crate::RDebugReader::new(self.pid, self.process.clone()) {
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
        Ok(self.controller.enumerate_threads()?)
    }

    /// Resume threads whose completed sampling stops have not been released.
    pub fn release_outstanding_stops(&mut self) -> Result<()> {
        Ok(self.controller.release_outstanding_stops()?)
    }

    /// Drain every tracked TID and resume any stop owned by this unwinder.
    pub fn drain_and_release_outstanding_stops(&mut self) -> Result<()> {
        Ok(self.controller.drain_and_release_outstanding_stops()?)
    }

    fn release_outstanding_stops_after_error(&mut self) {
        if let Err(error) = self.drain_and_release_outstanding_stops() {
            tracing::warn!(
                target: "chronon::ptrace::thread",
                %error,
                "failed to drain and release sampling stops after an unwind error"
            );
        }
    }

    /// Refresh process state, stop selected threads, and emit each usable sample.
    pub(super) fn sample_all_threads_impl<F>(&mut self, callback: &mut F) -> Result<()>
    where
        F: FnMut(crate::CapturedThreadSample<'_>) -> Result<()>,
    {
        // Drain any pending events first
        if self.drain_events() {
            return Err(chronon_process::Error::ProcessNotFound { pid: self.pid }.into());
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
        // Capture and resume every selected thread before raw unwinding. This
        // keeps symbolization and frame walking outside the stop interval.
        let mut captures = Vec::with_capacity(thread_ids.len());

        for tid in thread_ids {
            let execution =
                chronon_process::state::thread_execution_state(Pid::from_raw(self.pid), tid);
            if execution.is_some_and(|state| state.kernel_worker)
                && !self.controller.has_outstanding_stop(tid)
            {
                continue;
            }
            let mut syscall = self
                .syscall_sampler
                .as_ref()
                .map(|sampler| sampler.observe(tid));
            let cpu_state = syscall
                .as_ref()
                .map(|observation| observation.cpu_state())
                .or_else(|| execution.map(|state| state.cpu_state))
                .unwrap_or(chronon_process::state::CpuState::Unknown);
            let cpu_status = cpu_state_to_thread_status(cpu_state);
            if !self.controller.has_outstanding_stop(tid)
                && !matches!(self.mode, ProfilingMode::All)
                && cpu_status.should_skip(self.mode)
            {
                continue;
            }
            // Stop thread using ProcessController (PTRACE_INTERRUPT)
            let stop = time_phase!(
                self.collect_stats,
                self.stats.phase_timing.suspend_control,
                {
                    if syscall
                        .as_ref()
                        .is_some_and(|observation| observation.is_kernel_blocked())
                    {
                        self.controller.queue_thread_stop(tid)
                    } else {
                        self.controller.stop_thread_deferred(tid)
                    }
                }
            );
            let stopped = match stop {
                Ok(chronon_suspend::DeferredThreadStop::Stopped(stopped)) => stopped,
                Ok(chronon_suspend::DeferredThreadStop::Pending(stop_id)) => {
                    let fallback = syscall.take().and_then(|observation| {
                        self.syscall_sampler
                            .as_ref()
                            .map(|sampler| sampler.finish(observation, None, false))
                    });
                    if let Err(error) = callback(captured_native_thread_sample(
                        tid,
                        &FrameList::default(),
                        cpu_status,
                        None,
                        ThreadStopState::Pending(stop_id),
                        fallback.as_ref(),
                    )) {
                        self.release_outstanding_stops_after_error();
                        return Err(error);
                    }
                    continue;
                }
                Err(_) => continue,
            };
            let stop_id = stopped.stop_id();
            let interrupt_stop = stopped.is_interrupt_stop();
            let stopped = self.controller.guard_stopped_thread(stopped);
            let stopped_at = self.collect_stats.then(Instant::now);

            // Capture while stopped
            let captured = time_phase!(
                self.collect_stats,
                self.stats.phase_timing.native_capture,
                self.capture
                    .capture_inner(CapturedThreadIdentity::Native(tid))
            );
            let sampled_syscall = syscall.take().and_then(|observation| {
                self.syscall_sampler.as_ref().map(|sampler| {
                    sampler.finish(
                        observation,
                        captured.as_ref().ok().map(|captured| captured.syscall),
                        interrupt_stop,
                    )
                })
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
                        syscall: sampled_syscall,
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
                    if self.collect_stats {
                        self.stats
                            .error_stats
                            .record(crate::SampleErrorKind::NativeThreadCapture);
                    }
                    tracing::warn!(
                        target: "chronon::unwinder::native",
                        tid = %tid,
                        error = %error,
                        "failed to capture native thread state"
                    );
                    if let Err(callback_error) = callback(captured_native_thread_sample(
                        tid,
                        &FrameList::default(),
                        cpu_status,
                        None,
                        ThreadStopState::Completed(stop_id),
                        sampled_syscall.as_ref(),
                    )) {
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
            record_native_unwind_outcome(
                &self.stats.error_stats,
                self.collect_stats,
                raw_result.as_ref().map(|stack| stack.stop_reason()),
            );
            let (frame_list, raw_native) = match raw_result {
                Ok(raw_stack) => split_processed_stack(
                    self.native_unwinder.process_stack(
                        raw_stack,
                        self.collect_stats
                            .then_some(&mut self.stats.phase_timing.symbolization),
                    ),
                ),
                Err(e) => {
                    tracing::trace!(
                        target: "chronon::unwinder::native",
                        tid = %tid,
                        error = %e,
                        "unwind failed"
                    );
                    (FrameList::default(), None)
                }
            };
            if let Err(error) = callback(captured_native_thread_sample(
                tid,
                &frame_list,
                status,
                raw_native,
                ThreadStopState::Completed(stop_id),
                syscall.as_ref(),
            )) {
                self.release_outstanding_stops_after_error();
                return Err(error);
            }
        }

        Ok(())
    }
}
