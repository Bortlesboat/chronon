//! Thread-sampling orchestration.

mod capture;
mod native;
mod native_only;

use chronon_native_engine::capture_contract::ThreadCapture;
use chronon_process::Process;
use chronon_python_engine::LinkedListWalkError;

use crate::python::stack::prefetch::ThreadStateSnapshot;
use crate::python::stack::threads;
use crate::stats::SampleErrorKind;
use crate::time_phase;
use crate::{Error, Result, ThreadSample};

use super::{
    emit_nonempty_thread_sample, CaptureOptions, CapturedNativeState, Initialized, RemoteUnwinder,
    SamplingThreadStop, ThreadSampleEvent, ThreadUnwindOutcome,
};

impl<C: ThreadCapture> RemoteUnwinder<Process, C, Initialized> {
    /// Capture one thread and resume it before slower native processing.
    ///
    /// `options` controls Python reads during pending stops and scheduler reads
    /// before stop requests. Resumes stopped threads before returning Python
    /// errors or processing native frames. The suspension backend tracks stops
    /// that have not completed.
    pub(super) fn unwind_thread_complete(
        &mut self,
        ctx: threads::ThreadSampleContext,
        thread_snapshot: Option<ThreadStateSnapshot>,
        options: CaptureOptions,
    ) -> Result<ThreadUnwindOutcome> {
        let suspended = self.needs_thread_suspension();
        self.capture_thread(
            ctx.tstate_addr,
            options,
            |unwinder, cpu_state, skip_walk| {
                threads::unwind_stack_for_thread(
                    &mut unwinder.state,
                    ctx,
                    cpu_state,
                    if suspended { None } else { thread_snapshot },
                    options.collect_locals,
                    skip_walk,
                )
            },
        )
    }

    /// Own one OS-thread stop around all Python reads, then merge its native stack once.
    pub(super) fn capture_thread(
        &mut self,
        tstate_addr: chronon_python_engine::ThreadStateAddr,
        options: CaptureOptions,
        read_python: impl FnOnce(
            &mut Self,
            Option<chronon_process::state::CpuState>,
            bool,
        ) -> Result<threads::ThreadUnwindResult>,
    ) -> Result<ThreadUnwindOutcome> {
        if !self.needs_thread_suspension() {
            return self.unwind_running_thread(tstate_addr, read_python);
        }

        #[cfg(target_os = "linux")]
        let cpu_state = (!self.state.profiling_config.capture_syscalls)
            .then(|| self.precompute_cpu_state(tstate_addr))
            .flatten();
        #[cfg(target_os = "macos")]
        let cpu_state = self.precompute_cpu_state(tstate_addr);
        let mut state = self.prepare_thread_for_unwind(tstate_addr, options.observe_stop_state)?;
        let stop_state = state.stop.state();
        #[cfg(target_os = "linux")]
        let cpu_state = state
            .syscall
            .as_ref()
            .map(chronon_process::syscall::SyscallObservation::cpu_state)
            .or(cpu_state);
        #[cfg(target_os = "linux")]
        let syscall = self.capture_syscall(&mut state);
        if self.state.profiling_config.blocking
            && !self.is_core_file()
            && matches!(state.stop, SamplingThreadStop::Unavailable)
        {
            return Err(Error::BlockingThreadNotStopped {
                tstate: tstate_addr.as_usize(),
            });
        }

        // The thread may still be running when its stop is pending.
        let unwind_result = time_phase!(
            self.state.collect_stats,
            self.state.stats.phase_timing.python_unwind,
            read_python(
                self,
                cpu_state,
                options.pending_python.skip_walk(stop_state)
            )
        );
        // The Python thread-state read may refer to a different native thread.
        let observed_uninterruptible = unwind_result
            .as_ref()
            .ok()
            .and_then(|result| result.thread_info.as_ref())
            .and_then(|thread| state.observed_uninterruptible(thread.thread_id));
        #[cfg(target_os = "macos")]
        self.unwind_native_while_stopped(&mut state);
        // Resume before propagating a Python walk error.
        let native_state = self.finish_thread_unwind(state)?;
        #[cfg_attr(target_os = "macos", allow(unused_mut))]
        let mut unwind_result = unwind_result?;

        #[cfg(target_os = "linux")]
        if let Some(thread_info) = &mut unwind_result.thread_info {
            thread_info.syscall = syscall;
        }

        let outcome = ThreadUnwindOutcome {
            python: unwind_result,
            stop_state,
            observed_uninterruptible,
            raw_native: None,
        };
        self.finish_native_unwind(outcome, native_state)
    }

    /// Read Python state without requesting a thread stop.
    ///
    /// Uses the supplied thread snapshot if present. Includes syscall data only
    /// if its thread ID matches the Python result.
    fn unwind_running_thread(
        &mut self,
        _tstate_addr: chronon_python_engine::ThreadStateAddr,
        read_python: impl FnOnce(
            &mut Self,
            Option<chronon_process::state::CpuState>,
            bool,
        ) -> Result<threads::ThreadUnwindResult>,
    ) -> Result<ThreadUnwindOutcome> {
        #[cfg(target_os = "linux")]
        let observation = if self.state.syscall_sampler.is_some() {
            self.get_thread_id_for_tstate(_tstate_addr)?
                .and_then(|tid| self.observe_syscall(tid))
        } else {
            None
        };
        #[cfg(target_os = "linux")]
        let cpu_state = observation
            .as_ref()
            .map(chronon_process::syscall::SyscallObservation::cpu_state);
        #[cfg(target_os = "linux")]
        let syscall = observation.and_then(|observation| {
            let tid = observation.thread_id();
            self.state
                .syscall_sampler
                .as_ref()
                .map(|sampler| (tid, sampler.finish(observation, None, false)))
        });
        #[cfg(target_os = "macos")]
        let cpu_state = None;
        #[cfg_attr(target_os = "macos", allow(unused_mut))]
        let mut result = time_phase!(
            self.state.collect_stats,
            self.state.stats.phase_timing.python_unwind,
            read_python(self, cpu_state, false)
        )?;
        #[cfg(target_os = "linux")]
        if let Some((tid, syscall)) = syscall {
            if let Some(thread_info) = &mut result.thread_info {
                if thread_info.thread_id == tid {
                    thread_info.syscall = Some(syscall);
                }
            }
        }
        Ok(ThreadUnwindOutcome {
            python: result,
            stop_state: crate::ThreadStopState::None,
            observed_uninterruptible: None,
            raw_native: None,
        })
    }

    /// Process native frames after the captured thread has resumed.
    ///
    /// Keeps raw native frames if processing will run later. Otherwise, merges
    /// them into the Python stack. On macOS, the native stack has already been
    /// read while the thread was stopped.
    fn finish_native_unwind(
        &mut self,
        mut outcome: ThreadUnwindOutcome,
        native_state: Option<CapturedNativeState>,
    ) -> Result<ThreadUnwindOutcome> {
        if let (Some(native_state), Some(thread_info)) =
            (native_state, &mut outcome.python.thread_info)
        {
            let Some(native_stack) = self.unwind_native_stack(native_state) else {
                return Ok(outcome);
            };
            let native_stack = match native_stack {
                Ok(raw_stack)
                    if self
                        .native_unwinder_opt_mut()
                        .is_some_and(|unwinder| unwinder.defers_processing()) =>
                {
                    self.record_native_unwind_outcome(Ok(raw_stack.stop_reason()));
                    outcome.raw_native = Some(raw_stack);
                    return Ok(outcome);
                }
                result => result,
            };
            let python_stack = std::mem::take(&mut thread_info.stack);
            thread_info.stack = self.merge_raw_native_stack(python_stack, native_stack)?;
        }

        Ok(outcome)
    }

    /// Check if thread suspension is needed for unwinding.
    pub(super) fn needs_thread_suspension(&self) -> bool {
        self.native_enabled() || self.state.profiling_config.blocking
    }

    /// Get statistics collected during unwinding.
    ///
    /// # Errors
    /// Returns an error if statistics collection was not enabled.
    pub fn get_stats(&self) -> Result<&crate::unwinder::config::UnwinderStats> {
        if !self.state.collect_stats {
            return Err(Error::StatisticsCollectionDisabled);
        }

        Ok(&self.state.stats)
    }

    pub(super) fn thread_list_error(&mut self, error: LinkedListWalkError) -> Error {
        let kind = match &error {
            LinkedListWalkError::Cycle { .. } => SampleErrorKind::ThreadListCycle,
            LinkedListWalkError::LimitExceeded { .. } => SampleErrorKind::ThreadListTooMany,
        };
        self.state.record_sample_error(kind);
        Error::InvalidPythonStructure {
            structure: "Python thread list",
            source: Box::new(error),
        }
    }

    /// Stream non-empty thread samples without collecting `Vec<ThreadInfo>`.
    ///
    /// Pending and completed stop events are emitted even when they contain no
    /// frames.
    ///
    /// # Errors
    /// Returns an error if reading thread/frame state fails or the callback returns an error.
    pub fn for_each_thread_sample<F>(&mut self, mut callback: F) -> Result<()>
    where
        F: FnMut(ThreadSample<'_>) -> Result<()>,
    {
        let options = CaptureOptions {
            subinterpreters: self.state.python_config.subinterpreters,
            ..CaptureOptions::default()
        };
        self.capture_threads(options, &mut |event| {
            let ThreadSampleEvent::Thread(sample) = event else {
                return Ok(());
            };
            emit_nonempty_thread_sample(&sample, &mut callback)
        })
    }

    #[doc(hidden)]
    pub fn capture_deferred_batch(
        &mut self,
        state: &mut crate::native::DeferredCaptureState,
        reuse: crate::native::CapturedSampleBatch,
    ) -> (crate::native::CapturedSampleBatch, u32, Result<()>) {
        let mut batch = reuse;
        let options = CaptureOptions {
            subinterpreters: self.state.python_config.subinterpreters,
            ..CaptureOptions::default()
        };
        let outcome = self.capture_threads(options, &mut |event| {
            let ThreadSampleEvent::Thread(mut sample) = event else {
                return Ok(());
            };
            if sample.thread_info.stack.is_empty()
                && sample.raw_native.is_none()
                && sample.stop_state == crate::ThreadStopState::None
            {
                return Ok(());
            }
            let raw_native = sample.raw_native.take();
            state.push(
                &mut batch,
                crate::CapturedThreadSample {
                    sample: sample.borrowed(),
                    raw_native,
                    fatal_native_truncation: if sample.interpreter_id.is_some() {
                        crate::FatalNativeTruncation::FailSample
                    } else {
                        crate::FatalNativeTruncation::DiscardStack
                    },
                },
            );
            Ok(())
        });
        // Finalize metadata even after an error so captured threads remain
        // decodable by the deferred processor.
        self.update_deferred_batch(state, &mut batch);
        let thread_count = batch.thread_count();
        (batch, thread_count, outcome)
    }
}
