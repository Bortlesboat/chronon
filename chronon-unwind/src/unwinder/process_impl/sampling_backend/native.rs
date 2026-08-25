//! Native unwind finalization, symbolization, and Python-stack alignment.

use chronon_process::capture::{CapturedState, ThreadCapture};
use chronon_process::Process;

use crate::native::{is_fatal_native_truncation, NativeFramehopErrorKind};
use crate::stats::SampleErrorKind;
use crate::time_phase;
use crate::types::frame::FrameList;
use crate::{Error, MergeAlignmentCause, Result};

use super::super::{
    sample_error_for_stop_reason, CapturedNativeState, Initialized, RawNativeUnwindResult,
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
        let unwinder = self
            .native_unwinder_opt_mut()
            .expect("native stack captured without a native unwinder");
        let processed = unwinder.process_stack(stack, timing);
        self.core.stats.phase_timing.symbolization += elapsed;
        processed
    }

    fn process_native_frames_into(
        &mut self,
        frames: Vec<chronon_native_engine::RawNativeFrame>,
        sink: &mut impl chronon_native_engine::SymbolizedNativeFrameSink,
    ) {
        let mut elapsed = std::time::Duration::ZERO;
        let timing = self.core.collect_stats.then_some(&mut elapsed);
        self.native_unwinder_opt_mut()
            .expect("native stack captured without a native unwinder")
            .process_frames_into(frames, sink, timing);
        self.core.stats.phase_timing.symbolization += elapsed;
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

    /// Merge native frames into a Python stack without cloning its owned frames.
    pub(super) fn merge_raw_native_stack(
        &mut self,
        frame_list: FrameList,
        unwind_result: RawNativeUnwindResult,
    ) -> Result<FrameList> {
        let mut python_frames = frame_list.into_vec();
        self.record_native_unwind_outcome(unwind_result.as_ref().map(|stack| stack.stop_reason()));
        let raw_native = match unwind_result {
            Err(_) => {
                crate::native::hybrid::clear_entry_frames(&mut python_frames);
                return Ok(FrameList::owned(python_frames));
            }
            Ok(stack) if is_fatal_native_truncation(stack.stop_reason().framehop_error_kind()) => {
                let cause =
                    MergeAlignmentCause::NativeFramehop(NativeFramehopErrorKind::CouldNotReadStack);
                if self.is_core_file() {
                    crate::native::hybrid::clear_entry_frames(&mut python_frames);
                    return Ok(FrameList::owned(python_frames));
                }
                return Err(Error::native_python_merge_alignment_failed(cause));
            }
            Ok(stack) => stack,
        };
        let native_truncated = raw_native.is_truncated();
        let hide_python_runtime = self
            .native_unwinder_opt_mut()
            .is_some_and(|unwinder| unwinder.hides_python_runtime());
        let prepared = time_phase!(
            self.core.collect_stats,
            self.core.stats.phase_timing.merge,
            crate::native::hybrid::prepare_hybrid_merge(
                python_frames,
                raw_native,
                hide_python_runtime,
            )
        );
        let (native_frames, mut sink) = match prepared {
            Ok(prepared) => prepared,
            Err((err, mut python_frames)) => {
                tracing::trace!(
                    target: "chronon::unwinder::native",
                    error = %err,
                    "stack merge failed"
                );
                if !native_truncated {
                    self.core.record_sample_error(err.error_kind());
                }
                if self.is_core_file() {
                    crate::native::hybrid::clear_entry_frames(&mut python_frames);
                    return Ok(FrameList::owned(python_frames));
                }
                return Err(Error::native_python_merge_alignment_failed(err));
            }
        };
        self.process_native_frames_into(native_frames, &mut sink);
        let frames = time_phase!(
            self.core.collect_stats,
            self.core.stats.phase_timing.merge,
            sink.finish()
        );
        Ok(FrameList::from_hybrid(frames))
    }
}
