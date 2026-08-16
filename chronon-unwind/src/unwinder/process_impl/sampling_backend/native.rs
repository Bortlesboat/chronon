//! Native unwind finalization, symbolization, and Python-stack alignment.

use chronon_process::capture::{CapturedState, ThreadCapture};
use chronon_process::Process;

use crate::native::NativeFramehopErrorKind;
use crate::stats::SampleErrorKind;
use crate::time_phase;
use crate::types::frame::FrameList;
use crate::{Error, MergeAlignmentCause, Result};

use super::super::{
    is_fatal_native_truncation, merge_alignment_failure_cause, sample_error_for_stop_reason,
    CapturedNativeState, Initialized, NativeMergeResult, NativeUnwindResult, ProcessedNativeUnwind,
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
        let unwind_result = time_phase!(
            self.core.collect_stats,
            self.core.stats.phase_timing.native_unwind,
            {
                match self.native_unwinder_opt_mut() {
                    Some(unwinder) => unwinder.unwind_captured_raw(&mut capture),
                    None => Err(Error::NativeUnwinderUnavailable),
                }
            }
        );

        self.core.native_capture.recycle(capture);

        state.native_state = Some(CapturedNativeState::RawUnwind(unwind_result));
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

    fn unwind_live_native_stack(
        &mut self,
        mut capture: CapturedState,
    ) -> Option<NativeUnwindResult> {
        let collect_stats = self.core.collect_stats;
        let unwinder = self.native_unwinder_opt_mut()?;
        let raw_result = time_phase!(
            collect_stats,
            self.core.stats.phase_timing.native_unwind,
            unwinder.unwind_captured_raw(&mut capture)
        );
        self.core.native_capture.recycle(capture);
        Some(raw_result.map(|raw_stack| self.symbolize_native_stack(raw_stack)))
    }

    /// Finalize native frames after resume.
    pub(super) fn unwind_native_stack(
        &mut self,
        captured: CapturedNativeState,
    ) -> Option<NativeUnwindResult> {
        #[cfg(target_os = "macos")]
        {
            match captured {
                CapturedNativeState::Live(capture) => self.unwind_live_native_stack(capture),
                CapturedNativeState::RawUnwind(unwind_result) => {
                    Some(unwind_result.map(|raw_stack| self.symbolize_native_stack(raw_stack)))
                }
            }
        }

        #[cfg(not(target_os = "macos"))]
        {
            match captured {
                CapturedNativeState::Live(capture) => self.unwind_live_native_stack(capture),
                #[cfg(target_os = "linux")]
                CapturedNativeState::Core(mut capture) => {
                    let regs = capture.regs;
                    let mut read_fn = |address| capture.stack.read_u64(address).ok_or(());
                    let collect_stats = self.core.collect_stats;
                    let unwinder = self.native_unwinder_opt_mut()?;
                    let unwind_result = time_phase!(
                        collect_stats,
                        self.core.stats.phase_timing.native_unwind,
                        unwinder.unwind_with_memory_reader(&regs, &mut read_fn)
                    );
                    Some(unwind_result)
                }
            }
        }
    }

    fn symbolize_native_stack(
        &mut self,
        stack: crate::native::NativeStack,
    ) -> crate::native::NativeStack {
        let collect_stats = self.core.collect_stats;
        let Some(unwinder) = self.native_unwinder_opt_mut() else {
            return stack;
        };
        time_phase!(
            collect_stats,
            self.core.stats.phase_timing.symbolization,
            unwinder.symbolize_stack(stack)
        )
    }

    pub(super) fn process_native_unwind_result(
        &mut self,
        unwind_result: NativeUnwindResult,
    ) -> ProcessedNativeUnwind {
        match unwind_result {
            Err(_) => {
                self.core
                    .record_sample_error(SampleErrorKind::NativeStackRead);
                ProcessedNativeUnwind::ReadError
            }
            Ok(native_stack) => {
                if let Some(kind) = sample_error_for_stop_reason(&native_stack.stop_reason) {
                    self.core.record_sample_error(kind);
                }
                if is_fatal_native_truncation(native_stack.framehop_error_kind()) {
                    ProcessedNativeUnwind::FatalTruncation
                } else {
                    ProcessedNativeUnwind::Stack(native_stack)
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
    ) -> NativeMergeResult {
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
                    { crate::native::hybrid::merge_stacks(python_frames, native_stack) }
                );
                match merge_result {
                    Ok(stack) => NativeMergeResult::Hybrid(stack),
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
    ) -> Result<FrameList> {
        let python_frames = frame_list.into_vec();
        match self.merge_with_native(python_frames, native_stack) {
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
