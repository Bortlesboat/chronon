//! Thread-sampling orchestration.

mod capture;
mod native;
mod native_only;

use chronon_native_engine::capture_contract::ThreadCapture;
use chronon_process::state::CpuState;
use chronon_process::Process;
use chronon_python_engine::LinkedListWalkError;

use crate::python::stack::prefetch::ThreadStateSnapshot;
use crate::python::stack::threads;
use crate::stats::{SampleErrorKind, SampleErrorStats};
use crate::time_phase;
use crate::{Error, Result, ThreadSample};

use super::{
    emit_nonempty_thread_sample, take_matching_thread_snapshot, CaptureOptions,
    CapturedNativeState, Initialized, RemoteUnwinder, SamplingThreadStop, ThreadSampleEvent,
    ThreadUnwindOutcome,
};

/// Total Python walks per running thread state and sampling tick.
const MAX_RUNNING_WALK_ATTEMPTS: u32 = 8;

/// Acquisition failures that a thread running on can cause for one walk and
/// not the next.
const RETRYABLE_WALK_ERRORS: [SampleErrorKind; 4] = [
    SampleErrorKind::FrameUnknownOwner,
    SampleErrorKind::FrameReadFailure,
    SampleErrorKind::CodeObjectReadFailure,
    SampleErrorKind::FrameStackChanged,
];

/// Whether a returned thread has an incomplete frame walk. Skipped threads do not.
fn has_incomplete_walk(result: &threads::ThreadUnwindResult) -> bool {
    result
        .thread_info
        .as_ref()
        .is_some_and(|thread| thread.incomplete_reason.is_some())
}

/// Whether a fresh walk could plausibly avoid this attempt's failure.
/// Terminal failures, such as the target exiting or access being denied,
/// are never retried.
fn should_retry_walk(
    result: &Result<threads::ThreadUnwindResult>,
    attempt_errors: &SampleErrorStats,
) -> bool {
    match result {
        Ok(result) => {
            has_incomplete_walk(result)
                || (result.skipped_unmapped_read && has_retryable_walk_error(attempt_errors))
        }
        Err(error) => {
            !error.is_process_gone()
                && !error.is_permission_denied()
                && has_retryable_walk_error(attempt_errors)
        }
    }
}

fn has_retryable_walk_error(errors: &SampleErrorStats) -> bool {
    RETRYABLE_WALK_ERRORS
        .iter()
        .any(|&kind| errors.get(kind) > 0)
}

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
        mut thread_snapshot: Option<ThreadStateSnapshot>,
        options: CaptureOptions,
    ) -> Result<ThreadUnwindOutcome> {
        let suspended = self.needs_thread_suspension();
        self.capture_thread(
            ctx.tstate_addr,
            options,
            |unwinder, cpu_state, frame_walk| {
                unwinder.unwind_python_for_capture(
                    &ctx,
                    cpu_state,
                    if suspended {
                        None
                    } else {
                        thread_snapshot.take()
                    },
                    options.collect_locals,
                    frame_walk,
                )
            },
        )
    }

    /// Read one OS thread while stopped or asleep, then merge its native stack once.
    pub(super) fn capture_thread(
        &mut self,
        tstate_addr: chronon_python_engine::ThreadStateAddr,
        options: CaptureOptions,
        mut read_python: impl FnMut(
            &mut Self,
            Option<chronon_process::state::CpuState>,
            threads::FrameWalk<'_>,
        ) -> Result<threads::ThreadUnwindResult>,
    ) -> Result<ThreadUnwindOutcome> {
        let result = self.capture_thread_attempt(tstate_addr, options, true, &mut read_python);
        #[cfg(target_os = "linux")]
        if matches!(&result, Err(Error::ThreadRanDuringRead { .. })) {
            return self.capture_thread_attempt(tstate_addr, options, false, &mut read_python);
        }
        result
    }

    fn capture_thread_attempt(
        &mut self,
        tstate_addr: chronon_python_engine::ThreadStateAddr,
        options: CaptureOptions,
        allow_quiet: bool,
        read_python: &mut impl FnMut(
            &mut Self,
            Option<chronon_process::state::CpuState>,
            threads::FrameWalk<'_>,
        ) -> Result<threads::ThreadUnwindResult>,
    ) -> Result<ThreadUnwindOutcome> {
        if !self.needs_thread_suspension() {
            return self.unwind_running_thread(tstate_addr, read_python);
        }

        #[cfg(target_os = "linux")]
        let cpu_state = (!self.state.profiling_config.capture_syscalls)
            .then(|| self.precompute_cpu_state(tstate_addr))
            .flatten();
        #[cfg(target_os = "linux")]
        let mut state =
            self.prepare_thread_for_unwind(tstate_addr, options.observe_stop_state, allow_quiet)?;
        #[cfg(target_os = "macos")]
        let (cpu_state, mut state) = {
            // Reuse one pre-stop read for scheduler lookup and suspension identity.
            let read = self.state.thread_state_read_spec;
            let thread = read.read(&self.state.handle, tstate_addr)?;
            self.state.record_memory_reads(1, read.byte_len() as u64);
            let tid = self.state.native_thread_id(&thread)?;
            let mode = self.state.profiling_config.mode;
            let cpu_state = tid
                .filter(|_| mode.needs_cpu_state())
                .map(|tid| threads::get_native_thread_status(&self.state, tid));
            if mode == crate::ProfilingMode::Cpu
                && self.state.profiling_config.skip_non_matching_threads
                && cpu_state == Some(CpuState::Idle)
            {
                return Ok(ThreadUnwindOutcome {
                    python: read_python(self, cpu_state, threads::FrameWalk::Skip)?,
                    stop_state: crate::ThreadStopState::None,
                    observed_uninterruptible: None,
                    raw_native: None,
                });
            }
            let state = match tid {
                Some(tid) => {
                    self.prepare_native_thread(tid, options.observe_stop_state, allow_quiet)?
                }
                None => super::StoppedThreadState::default(),
            };
            (cpu_state, state)
        };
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
                options.pending_python.frame_walk(&mut state.stop)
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
        let sampled_tid = unwind_result
            .as_ref()
            .ok()
            .and_then(|result| result.traversed_thread_id);
        let native_state = self.finish_thread_unwind(state, sampled_tid)?;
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
            threads::FrameWalk<'_>,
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
            read_python(self, cpu_state, threads::FrameWalk::Cached)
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

    /// Walk a Python stack for a capture, retrying only live, nonblocking reads.
    ///
    /// Captures requiring thread suspension and core files use a single walk.
    ///
    /// While the thread runs, a generator can detach its caller chain, and a
    /// frame or code object can be freed between reads. A fresh walk moments
    /// later can succeed. Each retry obtains fresh thread and frame snapshots
    /// and rereads interpreter state to refresh code-object and TLBC generations.
    /// The sampling context and CPU observation stay fixed, and caches remain
    /// usable when their generations match. At most one result is returned,
    /// and only its errors are recorded.
    pub(super) fn unwind_python_for_capture(
        &mut self,
        ctx: &threads::ThreadSampleContext,
        cpu_state: Option<CpuState>,
        mut thread_snapshot: Option<ThreadStateSnapshot>,
        collect_locals: bool,
        frame_walk: threads::FrameWalk<'_>,
    ) -> Result<threads::ThreadUnwindResult> {
        if self.needs_thread_suspension() || self.is_core_file() {
            return threads::unwind_stack_for_thread(
                &mut self.state,
                ctx,
                cpu_state,
                thread_snapshot,
                collect_locals,
                frame_walk,
            );
        }
        self.state.defer_sample_errors = true;
        self.state.deferred_sample_errors.clear();
        let mut attempts = 0;
        let result = loop {
            let result = threads::unwind_stack_for_thread(
                &mut self.state,
                ctx,
                cpu_state,
                thread_snapshot.take(),
                collect_locals,
                threads::FrameWalk::Cached,
            );
            attempts += 1;
            if attempts == MAX_RUNNING_WALK_ATTEMPTS
                || !should_retry_walk(&result, &self.state.deferred_sample_errors)
            {
                break result;
            }
            // Refresh metadata generations before discarding this attempt's
            // errors: if the refresh fails, this attempt is the final one.
            match self.refresh_before_walk_retry(ctx) {
                Ok(snapshot) => thread_snapshot = snapshot,
                Err(_) => break result,
            }
            self.state.deferred_sample_errors.clear();
            if self.state.collect_stats {
                self.state.stats.python_walk_retries += 1;
            }
        };
        self.state.defer_sample_errors = false;
        if self.state.collect_stats {
            self.state
                .deferred_sample_errors
                .drain_into(&self.state.stats.error_stats);
            if attempts > 1
                && result.as_ref().is_ok_and(|result| {
                    result.thread_info.as_ref().is_some_and(|thread| {
                        thread.incomplete_reason.is_none() && !thread.stack.is_empty()
                    })
                })
            {
                self.state.stats.python_walk_retry_recoveries += 1;
            }
        } else {
            self.state.deferred_sample_errors.clear();
        }
        result
    }

    /// Reread interpreter state so the retry sees current code-object and
    /// TLBC generations, flushing metadata cached under an older one. The same
    /// batched read may carry a fresh thread state for the retry.
    fn refresh_before_walk_retry(
        &mut self,
        ctx: &threads::ThreadSampleContext,
    ) -> Result<Option<ThreadStateSnapshot>> {
        let read = self.read_interpreter_for_sample(ctx.interp_addr)?;
        self.update_caches_from_interpreter(read.state);
        let mut snapshot = read.thread_snapshot;
        Ok(take_matching_thread_snapshot(
            &mut snapshot,
            ctx.tstate_addr,
        ))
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

#[cfg(test)]
mod tests {
    use super::*;
    use chronon_process::NativeThreadId;
    use chronon_python_engine::ThreadStateAddr;

    fn memory_error(errno: i32) -> chronon_process::Error {
        chronon_process::Error::MemoryRead {
            address: 0x1234,
            size: 8,
            source: std::io::Error::from_raw_os_error(errno),
        }
    }

    fn thread_result(
        incomplete_reason: Option<crate::IncompleteFrameWalkReason>,
    ) -> threads::ThreadUnwindResult {
        let tid = NativeThreadId::try_from(42_u64).unwrap();
        threads::ThreadUnwindResult {
            skipped_unmapped_read: false,
            thread_info: Some(threads::ThreadInfo {
                thread_id: tid,
                status: threads::ThreadStatus::empty(),
                stack: chronon_process::FrameList::default(),
                incomplete_reason,
                python_frame_locals: None,
                trace_context: None,
                #[cfg(target_os = "linux")]
                syscall: None,
            }),
            traversed_thread_id: Some(tid),
            next_tstate: ThreadStateAddr::NULL,
        }
    }

    #[test]
    fn retry_policy_accepts_recorded_acquisition_errors() {
        let cases = [
            (
                SampleErrorKind::FrameUnknownOwner,
                Error::InvalidData("unknown frame owner".into()),
            ),
            (
                SampleErrorKind::FrameReadFailure,
                memory_error(libc::EFAULT).into(),
            ),
            (
                SampleErrorKind::CodeObjectReadFailure,
                memory_error(libc::EIO).into(),
            ),
        ];
        for (kind, error) in cases {
            let errors = SampleErrorStats::default();
            errors.record(kind);
            assert!(should_retry_walk(&Err(error), &errors), "{kind:?}");
        }
    }

    #[test]
    fn retry_policy_rejects_terminal_errors_with_acquisition_diagnostics() {
        let errors = SampleErrorStats::default();
        errors.record(SampleErrorKind::FrameReadFailure);
        for errno in [libc::ESRCH, libc::EPERM, libc::EACCES] {
            let error = memory_error(errno).into();
            assert!(!should_retry_walk(&Err(error), &errors), "errno {errno}");

            let error = Error::from(chronon_python_engine::Error::from(memory_error(errno)))
                .with_context("reading a frame")
                .with_context("sampling a thread");
            assert!(
                !should_retry_walk(&Err(error), &errors),
                "wrapped errno {errno}"
            );
        }
    }

    #[test]
    fn retry_policy_requires_acquisition_diagnostics_for_errors() {
        for recorded in [
            None,
            Some(SampleErrorKind::ThreadStateReadFailure),
            Some(SampleErrorKind::FrameChainBroken),
        ] {
            let errors = SampleErrorStats::default();
            if let Some(kind) = recorded {
                errors.record(kind);
            }
            let error = Error::InvalidData("FrameReadFailure".into());
            assert!(!should_retry_walk(&Err(error), &errors), "{recorded:?}");
            assert!(!should_retry_walk(
                &Err(memory_error(libc::EFAULT).into()),
                &errors
            ));
        }
    }

    #[test]
    fn retry_policy_retries_incomplete_walks_only() {
        let errors = SampleErrorStats::default();
        let incomplete = thread_result(Some(crate::IncompleteFrameWalkReason {
            expected_base: 0x1234,
            actual: 0,
        }));
        assert!(has_incomplete_walk(&incomplete));
        assert!(should_retry_walk(&Ok(incomplete), &errors));

        // A successful walk can retain diagnostics from an internal read fallback.
        errors.record(SampleErrorKind::CodeObjectReadFailure);
        let complete = thread_result(None);
        assert!(!has_incomplete_walk(&complete));
        assert!(!should_retry_walk(&Ok(complete), &errors));

        for tid in [None, Some(NativeThreadId::try_from(42_u64).unwrap())] {
            let skipped = threads::ThreadUnwindResult {
                skipped_unmapped_read: false,
                thread_info: None,
                traversed_thread_id: tid,
                next_tstate: ThreadStateAddr::NULL,
            };
            assert!(!has_incomplete_walk(&skipped));
            assert!(!should_retry_walk(&Ok(skipped), &errors));
        }
    }
}
