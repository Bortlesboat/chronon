//! Thread-sampling orchestration.

mod capture;
mod native;
mod native_only;

use chronon_process::capture::ThreadCapture;
use chronon_process::Process;
use chronon_python_engine::LinkedListWalkError;

use crate::python::stack::prefetch::ThreadStateSnapshot;
use crate::python::stack::threads;
use crate::stats::SampleErrorKind;
use crate::time_phase;
use crate::{Error, Result, ThreadSample};

use super::{
    emit_nonempty_thread_sample, Initialized, RemoteUnwinder, SamplingThreadStop, ThreadSampleEvent,
};

impl<C: ThreadCapture> RemoteUnwinder<Process, C, Initialized> {
    pub(super) fn unwind_thread_complete(
        &mut self,
        ctx: threads::ThreadSampleContext,
        thread_snapshot: Option<ThreadStateSnapshot>,
        collect_locals: bool,
    ) -> Result<(
        threads::ThreadUnwindResult,
        Option<chronon_native_engine::RawNativeStack>,
    )> {
        if !self.needs_thread_suspension() {
            #[cfg(target_os = "linux")]
            let observation = if self.core.syscall_sampler.is_some() {
                self.get_thread_id_for_tstate(ctx.tstate_addr)?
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
                self.core
                    .syscall_sampler
                    .as_ref()
                    .map(|sampler| (tid, sampler.finish(observation, None, false)))
            });
            #[cfg(not(target_os = "linux"))]
            let cpu_state = None;
            #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
            let mut result = time_phase!(
                self.core.collect_stats,
                self.core.stats.phase_timing.python_unwind,
                threads::unwind_stack_for_thread(
                    self,
                    ctx,
                    cpu_state,
                    thread_snapshot,
                    collect_locals,
                    false,
                )
            )?;
            #[cfg(target_os = "linux")]
            if let Some((tid, syscall)) = syscall {
                if let Some(thread_info) = &mut result.thread_info {
                    if thread_info.thread_id == tid {
                        thread_info.syscall = Some(syscall);
                    }
                }
            }
            return Ok((result, None));
        }

        #[cfg(target_os = "linux")]
        let cpu_state = (!self.core.profiling_config.capture_syscalls)
            .then(|| self.precompute_cpu_state(ctx.tstate_addr))
            .flatten();
        #[cfg(not(target_os = "linux"))]
        let cpu_state = self.precompute_cpu_state(ctx.tstate_addr);
        let mut state = self.prepare_thread_for_unwind(ctx.tstate_addr)?;
        let stop_state = state.stop.state();
        #[cfg(target_os = "linux")]
        let cpu_state = state
            .syscall
            .as_ref()
            .map(chronon_process::syscall::SyscallObservation::cpu_state)
            .or(cpu_state);
        #[cfg(target_os = "linux")]
        let syscall = self.capture_syscall(&mut state);
        if self.core.profiling_config.blocking
            && !self.is_core_file()
            && matches!(state.stop, SamplingThreadStop::Unavailable)
        {
            return Err(Error::BlockingThreadNotStopped {
                tstate: ctx.tstate_addr.as_usize(),
            });
        }

        let unwind_result = time_phase!(
            self.core.collect_stats,
            self.core.stats.phase_timing.python_unwind,
            threads::unwind_stack_for_thread(
                self,
                ctx,
                cpu_state,
                None,
                collect_locals,
                matches!(stop_state, crate::ThreadStopState::Pending(_)),
            )
        );
        #[cfg(target_os = "macos")]
        self.unwind_native_while_stopped(&mut state);
        let native_state = self.finish_thread_unwind(state)?;
        let mut unwind_result = unwind_result?;
        unwind_result.stop_state = stop_state;

        #[cfg(target_os = "linux")]
        if let Some(thread_info) = &mut unwind_result.thread_info {
            thread_info.syscall = syscall;
        }

        if let (Some(native_state), Some(thread_info)) =
            (native_state, &mut unwind_result.thread_info)
        {
            let Some(native_stack) = self.unwind_native_stack(native_state) else {
                return Ok((unwind_result, None));
            };
            match native_stack {
                Ok(raw_stack) => match self.process_native_stack_for_hybrid(raw_stack) {
                    crate::native::ProcessedNativeStack::Deferred(raw_stack) => {
                        self.record_native_unwind_outcome(Ok(raw_stack.stop_reason()));
                        return Ok((unwind_result, Some(raw_stack)));
                    }
                    crate::native::ProcessedNativeStack::Inline(native_stack) => {
                        let python_stack = std::mem::take(&mut thread_info.stack);
                        thread_info.stack = self.merge_native_stack(
                            python_stack,
                            Ok(native_stack),
                            unwind_result.entry_frame_addrs.as_slice(),
                        )?;
                    }
                },
                Err(error) => {
                    let python_stack = std::mem::take(&mut thread_info.stack);
                    thread_info.stack = self.merge_native_stack(
                        python_stack,
                        Err(error),
                        unwind_result.entry_frame_addrs.as_slice(),
                    )?;
                }
            }
        }

        Ok((unwind_result, None))
    }

    /// Check if thread suspension is needed for unwinding.
    pub(super) fn needs_thread_suspension(&self) -> bool {
        self.native_enabled() || self.core.profiling_config.blocking
    }

    /// Get statistics collected during unwinding.
    ///
    /// # Errors
    /// Returns an error if statistics collection was not enabled.
    pub fn get_stats(&self) -> Result<&crate::unwinder::config::UnwinderStats> {
        if !self.core.collect_stats {
            return Err(Error::StatisticsCollectionDisabled);
        }

        Ok(&self.core.stats)
    }

    pub(super) fn thread_list_error(&mut self, error: LinkedListWalkError) -> Error {
        let kind = match &error {
            LinkedListWalkError::Cycle { .. } => SampleErrorKind::ThreadListCycle,
            LinkedListWalkError::LimitExceeded { .. } => SampleErrorKind::ThreadListTooMany,
        };
        self.core.record_sample_error(kind);
        Error::InvalidPythonStructure {
            structure: "Python thread list",
            source: Box::new(error),
        }
    }

    /// Stream non-empty thread samples without collecting `Vec<ThreadInfo>`.
    ///
    /// # Errors
    /// Returns an error if reading thread/frame state fails or the callback returns an error.
    pub fn for_each_thread_sample<F>(&mut self, mut callback: F) -> Result<()>
    where
        F: FnMut(ThreadSample<'_>) -> Result<()>,
    {
        self.sample_threads(false, &mut |event| {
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
        let outcome = self.sample_threads(false, &mut |event| {
            let ThreadSampleEvent::Thread(sample) = event else {
                return Ok(());
            };
            let super::OwnedThreadSample {
                interpreter_id,
                thread_info,
                entry_frame_addrs,
                stop_state,
                raw_native,
            } = sample;
            if thread_info.stack.is_empty()
                && raw_native.is_none()
                && stop_state == crate::ThreadStopState::None
            {
                return Ok(());
            }
            state.push(
                &mut batch,
                crate::CapturedThreadSample {
                    interpreter_id,
                    thread_id: thread_info.thread_id,
                    status: thread_info.status,
                    frames: &thread_info.stack,
                    entry_frame_addrs: entry_frame_addrs.as_slice(),
                    raw_native,
                    fatal_native_truncation: if interpreter_id.is_some() {
                        crate::FatalNativeTruncation::FailSample
                    } else {
                        crate::FatalNativeTruncation::DiscardStack
                    },
                    incomplete_reason: thread_info.incomplete_reason.as_ref(),
                    stop_state,
                    #[cfg(target_os = "linux")]
                    syscall_description: thread_info
                        .syscall
                        .as_ref()
                        .and_then(|syscall| syscall.description.as_deref()),
                },
            );
            Ok(())
        });
        self.update_deferred_batch(state, &mut batch);
        let thread_count = batch.thread_count();
        (batch, thread_count, outcome)
    }
}
