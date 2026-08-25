//! Native unwind finalization, symbolization, and Python-stack alignment.

use chronon_process::capture::{CapturedState, ThreadCapture};
use chronon_process::Process;

use crate::native::{is_fatal_native_truncation, NativeFramehopErrorKind};
use crate::stats::SampleErrorKind;
use crate::time_phase;
use crate::types::frame::FrameList;
use crate::{Error, MergeAlignmentCause, Result};

use super::super::{
    merge_alignment_failure_cause, sample_error_for_stop_reason, CapturedNativeState, Initialized,
    NativeMergeResult, NativeUnwindResult, ProcessedNativeUnwind, RawNativeUnwindResult,
    RemoteUnwinder, SamplingThreadStop, StoppedThreadState,
};

impl<C: ThreadCapture> RemoteUnwinder<Process, C, Initialized> {
    #[cfg(target_os = "macos")]
    pub(super) fn unwind_native_while_stopped(&mut self, state: &mut StoppedThreadState) {
        let Some(CapturedNativeState::Live(mut capture)) = state.native_state.take() else {
            return;
        };

        // macOS may fall back to Mach task-memory reads outside the buffered
        // stack prefix, so raw frame walking must finish before resume.
        let native_state = time_phase!(
            self.core.collect_stats,
            self.core.stats.phase_timing.native_unwind,
            {
                match self.native_unwinder_opt_mut() {
                    Some(unwinder) => {
                        CapturedNativeState::RawUnwind(unwinder.unwind_captured_raw(&mut capture))
                    }
                    None => CapturedNativeState::RawUnwind(Err(Error::NativeUnwinderUnavailable)),
                }
            }
        );

        self.core.native_capture.recycle(capture);

        state.native_state = Some(native_state);
    }

    /// Resume a thread after unwinding. Must be called even if unwinding failed.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn finish_thread_unwind(
        &mut self,
        state: StoppedThreadState,
    ) -> Result<Option<CapturedNativeState>> {
        let StoppedThreadState {
            stop,
            native_state,
            stopped_at,
            ..
        } = state;

        if let SamplingThreadStop::Stopped(stopped) = stop {
            let resumed = self.resume_thread(stopped);
            if let Some(stopped_at) = stopped_at {
                self.core.stats.target_stop_time += stopped_at.elapsed();
            }
            resumed?;
            return Ok(native_state);
        }
        Ok(native_state.filter(|capture| !matches!(capture, CapturedNativeState::Live(_))))
    }

    /// Resume a thread after unwinding (no-op on unsupported platforms).
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub(super) fn finish_thread_unwind(
        &mut self,
        state: StoppedThreadState,
    ) -> Result<Option<CapturedNativeState>> {
        let StoppedThreadState { native_state, .. } = state;
        let _ = native_state;
        Ok(None)
    }

    fn unwind_live_native_stack_raw(
        &mut self,
        mut capture: CapturedState,
    ) -> Option<RawNativeUnwindResult> {
        let collect_stats = self.core.collect_stats;
        let unwinder = self.native_unwinder_opt_mut()?;
        let raw_result = time_phase!(
            collect_stats,
            self.core.stats.phase_timing.native_unwind,
            unwinder.unwind_captured_raw(&mut capture)
        );
        self.core.native_capture.recycle(capture);
        Some(raw_result)
    }

    pub(super) fn unwind_native_stack(
        &mut self,
        captured: CapturedNativeState,
    ) -> Option<RawNativeUnwindResult> {
        #[cfg(target_os = "macos")]
        {
            match captured {
                CapturedNativeState::Live(capture) => self.unwind_live_native_stack_raw(capture),
                CapturedNativeState::RawUnwind(unwind_result) => Some(unwind_result),
            }
        }

        #[cfg(not(target_os = "macos"))]
        {
            match captured {
                CapturedNativeState::Live(capture) => self.unwind_live_native_stack_raw(capture),
                #[cfg(target_os = "linux")]
                CapturedNativeState::Core(mut capture) => {
                    let regs = capture.regs;
                    let mut read_fn = |address| capture.stack.read_u64(address).ok_or(());
                    let collect_stats = self.core.collect_stats;
                    let unwinder = self.native_unwinder_opt_mut()?;
                    Some(time_phase!(
                        collect_stats,
                        self.core.stats.phase_timing.native_unwind,
                        unwinder.unwind_with_memory_reader_raw(&regs, &mut read_fn)
                    ))
                }
            }
        }
    }

    pub(super) fn process_native_stack(
        &mut self,
        stack: chronon_native_engine::RawNativeStack,
    ) -> crate::native::ProcessedNativeStack {
        let mut elapsed = std::time::Duration::ZERO;
        let timing = self.core.collect_stats.then_some(&mut elapsed);
        let processed = self
            .native_unwinder_opt_mut()
            .expect("native stack captured without a native unwinder")
            .process_stack(stack, timing);
        self.core.stats.phase_timing.symbolization += elapsed;
        processed
    }

    pub(super) fn process_native_stack_for_hybrid(
        &mut self,
        stack: chronon_native_engine::RawNativeStack,
    ) -> crate::native::ProcessedNativeStack {
        let mut elapsed = std::time::Duration::ZERO;
        let timing = self.core.collect_stats.then_some(&mut elapsed);
        let processed = self
            .native_unwinder_opt_mut()
            .expect("native stack captured without a native unwinder")
            .process_stack_for_hybrid(stack, timing);
        self.core.stats.phase_timing.symbolization += elapsed;
        processed
    }

    pub(super) fn process_native_unwind_result(
        &mut self,
        unwind_result: NativeUnwindResult,
    ) -> ProcessedNativeUnwind {
        self.record_native_unwind_outcome(unwind_result.as_ref().map(|stack| &stack.stop_reason));
        match unwind_result {
            Err(_) => ProcessedNativeUnwind::ReadError,
            Ok(native_stack) => {
                if is_fatal_native_truncation(native_stack.framehop_error_kind()) {
                    ProcessedNativeUnwind::FatalTruncation
                } else {
                    ProcessedNativeUnwind::Stack(native_stack)
                }
            }
        }
    }

    pub(super) fn record_native_unwind_outcome(
        &self,
        result: std::result::Result<&crate::native::NativeUnwindStopReason, &Error>,
    ) {
        match result {
            Err(_) => self
                .core
                .record_sample_error(SampleErrorKind::NativeStackRead),
            Ok(stop_reason) => {
                if let Some(kind) = sample_error_for_stop_reason(stop_reason) {
                    self.core.record_sample_error(kind);
                }
            }
        }
    }

    /// Common implementation for merging native stack with Python frames.
    ///
    /// Handles native unwinding, error recording, and debug output.
    fn merge_with_native(
        &mut self,
        python_frames: Vec<crate::types::frame::FrameInfo>,
        unwind_result: NativeUnwindResult,
        entry_frame_addrs: &[chronon_python_engine::FrameAddr],
    ) -> NativeMergeResult {
        let hide_python_runtime = self
            .native_unwinder_opt_mut()
            .is_some_and(|unwinder| unwinder.hides_python_runtime());
        match self.process_native_unwind_result(unwind_result) {
            ProcessedNativeUnwind::ReadError => NativeMergeResult::PythonOnly(python_frames),
            ProcessedNativeUnwind::FatalTruncation => NativeMergeResult::MergeFailed(
                python_frames,
                merge_alignment_failure_cause(Some(NativeFramehopErrorKind::CouldNotReadStack)),
            ),
            ProcessedNativeUnwind::Stack(native_stack) => {
                let native_truncated = native_stack.is_truncated();
                let merge_result = time_phase!(
                    self.core.collect_stats,
                    self.core.stats.phase_timing.merge,
                    {
                        crate::native::hybrid::merge_stacks_by_entry_frames(
                            python_frames,
                            native_stack,
                            entry_frame_addrs,
                            hide_python_runtime,
                        )
                    }
                );
                match merge_result {
                    Ok(success) => NativeMergeResult::Hybrid(success.into_frames()),
                    Err((err, python_frames)) => {
                        tracing::trace!(
                            target: "chronon::unwinder::native",
                            error = %err,
                            "stack merge failed"
                        );
                        // Record merge error only when no native truncation explains the failure
                        if !native_truncated {
                            self.core.record_sample_error(err.error_kind());
                        }
                        NativeMergeResult::MergeFailed(
                            python_frames,
                            MergeAlignmentCause::from(err),
                        )
                    }
                }
            }
        }
    }

    /// Merge native frames into a Python stack without cloning its owned frames.
    pub(super) fn merge_native_stack(
        &mut self,
        frame_list: FrameList,
        native_stack: NativeUnwindResult,
        entry_frame_addrs: &[chronon_python_engine::FrameAddr],
    ) -> Result<FrameList> {
        let python_frames = frame_list.into_vec();
        match self.merge_with_native(python_frames, native_stack, entry_frame_addrs) {
            NativeMergeResult::Hybrid(hybrid) => Ok(FrameList::from_hybrid(hybrid)),
            NativeMergeResult::PythonOnly(frames) => Ok(FrameList::owned(frames)),
            NativeMergeResult::MergeFailed(frames, _) if self.is_core_file() => {
                Ok(FrameList::owned(frames))
            }
            NativeMergeResult::MergeFailed(_, cause) => {
                Err(Error::native_python_merge_alignment_failed(cause))
            }
        }
    }
}
