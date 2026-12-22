//! Native unwind finalization, symbolization, and Python-stack alignment.

use chronon_native_engine::capture_contract::{CapturedState, ThreadCapture};
use chronon_process::{NativeThreadId, Process};

use crate::native::{is_fatal_native_truncation, NativeFramehopErrorKind};
use crate::time_phase;
use crate::{Error, MergeAlignmentCause, Result};
use chronon_process::FrameList;

use super::super::{
    CapturedNativeState, Initialized, RawNativeUnwindResult, RemoteUnwinder, SamplingThreadStop,
    StoppedThreadState,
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
            self.state.collect_stats,
            self.state.stats.phase_timing.native_unwind,
            {
                match self.native_unwinder_opt_mut() {
                    Some(unwinder) => CapturedNativeState::RawUnwind(
                        unwinder
                            .unwind_captured_raw(&mut capture)
                            .map_err(crate::Error::from),
                    ),
                    None => CapturedNativeState::RawUnwind(Err(Error::NativeUnwinderUnavailable)),
                }
            }
        );

        self.native_capture.recycle(capture);

        state.native_state = Some(native_state);
    }

    /// Resume a stopped thread or validate a quiet read, even if unwinding failed.
    pub(super) fn finish_thread_unwind(
        &mut self,
        state: StoppedThreadState,
        #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] sampled_tid: Option<
            NativeThreadId,
        >,
    ) -> Result<Option<CapturedNativeState>> {
        let StoppedThreadState {
            stop,
            native_state,
            stopped_at,
            ..
        } = state;

        #[cfg(target_os = "linux")]
        if let SamplingThreadStop::Quiet(read) = stop {
            let tid = read.tid;
            if self.state.quiet_reads.finish(read, sampled_tid) {
                return Ok(None);
            }
            self.state.caches.invalidate();
            self.state
                .record_sample_error(crate::stats::SampleErrorKind::ThreadRanDuringRead);
            return Err(Error::ThreadRanDuringRead { tid: tid.as_u64() });
        }
        if let SamplingThreadStop::Stopped(stopped) = stop {
            let resumed = self.resume_thread(stopped);
            if let Some(stopped_at) = stopped_at {
                self.state.stats.target_stop_time += stopped_at.elapsed();
            }
            resumed?;
            return Ok(native_state);
        }
        Ok(native_state.filter(|capture| !matches!(capture, CapturedNativeState::Live(_))))
    }

    fn unwind_live_native_stack_raw(
        &mut self,
        mut capture: CapturedState,
    ) -> Option<RawNativeUnwindResult> {
        let collect_stats = self.state.collect_stats;
        let unwinder = self.native_unwinder_opt_mut()?;
        let raw_result = time_phase!(
            collect_stats,
            self.state.stats.phase_timing.native_unwind,
            unwinder
                .unwind_captured_raw(&mut capture)
                .map_err(crate::Error::from)
        );
        self.native_capture.recycle(capture);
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
                    let collect_stats = self.state.collect_stats;
                    let unwinder = self.native_unwinder_opt_mut()?;
                    Some(time_phase!(
                        collect_stats,
                        self.state.stats.phase_timing.native_unwind,
                        unwinder
                            .unwind_with_memory_reader_raw(&regs, &mut read_fn)
                            .map_err(crate::Error::from)
                    ))
                }
            }
        }
    }

    pub(super) fn process_native_stack(
        &mut self,
        stack: chronon_native_engine::RawNativeStack,
    ) -> Result<crate::native::ProcessedNativeStack> {
        let mut elapsed = std::time::Duration::ZERO;
        let timing = self.state.collect_stats.then_some(&mut elapsed);
        let unwinder = self
            .native_unwinder_opt_mut()
            .ok_or(Error::NativeUnwinderUnavailable)?;
        let processed = unwinder.process_stack(stack, timing);
        self.state.stats.phase_timing.symbolization += elapsed;
        Ok(processed)
    }

    fn process_native_frames_into(
        &mut self,
        frames: Vec<chronon_native_engine::RawNativeFrame>,
        sink: &mut impl chronon_native_engine::SymbolizedNativeFrameSink,
    ) -> Result<()> {
        let mut elapsed = std::time::Duration::ZERO;
        let timing = self.state.collect_stats.then_some(&mut elapsed);
        self.native_unwinder_opt_mut()
            .ok_or(Error::NativeUnwinderUnavailable)?
            .process_frames_into(frames, sink, timing)?;
        self.state.stats.phase_timing.symbolization += elapsed;
        Ok(())
    }

    pub(super) fn record_native_unwind_outcome(
        &self,
        result: std::result::Result<&crate::native::NativeUnwindStopReason, &Error>,
    ) {
        crate::stats::record_native_unwind_outcome(
            &self.state.stats.error_stats,
            self.state.collect_stats,
            result,
        );
    }

    /// Merge native frames into a Python stack without cloning its owned frames.
    ///
    /// A native read failure returns Python-only frames. Fatal truncation and
    /// alignment failure also fall back for core files, but fail a live sample.
    /// Entry markers are cleared on every Python-only fallback. Truncated
    /// alignment failures are not counted as ordinary merge errors.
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
            self.state.collect_stats,
            self.state.stats.phase_timing.merge,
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
                    self.state.record_sample_error(err.error_kind());
                }
                if self.is_core_file() {
                    crate::native::hybrid::clear_entry_frames(&mut python_frames);
                    return Ok(FrameList::owned(python_frames));
                }
                return Err(Error::native_python_merge_alignment_failed(err));
            }
        };
        self.process_native_frames_into(native_frames, &mut sink)?;
        let frames = time_phase!(
            self.state.collect_stats,
            self.state.stats.phase_timing.merge,
            sink.finish()
        );
        Ok(FrameList::from_hybrid(frames))
    }
}

#[cfg(all(test, target_os = "linux"))]
mod quiet_tests {
    use super::*;
    use crate::unwinder::process_impl::quiet::QuietRead;
    use chronon_process::{LinuxProcess, NativeThreadId};
    use chronon_python_engine::{InterpreterStateAddr, ThreadStateAddr};
    use std::io::{pipe, Read, Write};
    use std::time::{Duration, Instant};

    #[test]
    fn newly_observed_thread_permission_error_reaches_caller() {
        let pid = std::process::id() as i32;
        // SAFETY: gettid takes no pointers and has no extra preconditions.
        let tid = NativeThreadId::try_from(unsafe { libc::gettid() }).unwrap();
        let process = Process::Linux(LinuxProcess::new(pid).unwrap());
        let offsets = chronon_python_engine::offsets::test_support::debug_offsets();
        let mut unwinder = RemoteUnwinder::new_for_test(process, offsets)
            .unwrap()
            .into_initialized();
        unwinder.state.process_controller = Some(chronon_suspend::ProcessController::new(pid));
        // An untracked task belonging to this process reaches PTRACE_SEIZE.
        // Linux rejects tracing oneself; that denial must retain its type.
        let error = match unwinder.prepare_native_thread(tid, false, false, None) {
            Err(error) => error,
            Ok(_) => panic!("self-ptrace permission error was hidden"),
        };
        assert!(error.is_permission_denied(), "{error:?}");
        assert!(error.is_self_ptrace_denied(), "{error:?}");
    }

    #[test]
    fn quiet_capture_validates_sleep_reblocking_and_exit() {
        let pid = std::process::id() as i32;
        let schedstat = std::fs::read_to_string("/proc/self/schedstat").unwrap();
        if schedstat.split_ascii_whitespace().nth(2) == Some("0") {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let (mut wait, mut wake) = pipe().unwrap();
        let sleeper = std::thread::spawn(move || {
            // SAFETY: gettid has no pointer arguments or additional preconditions.
            let tid = NativeThreadId::try_from(unsafe { libc::gettid() }).unwrap();
            for _ in 0..2 {
                tx.send(tid).unwrap();
                wait.read_exact(&mut [0]).unwrap();
            }
        });
        let tid = rx.recv().unwrap();
        // The thread can be off CPU between the notification and the pipe read.
        // Wait for the read itself before taking the scheduler snapshot.
        let syscall = format!("/proc/self/task/{tid}/syscall");
        let read_syscall = format!("{} ", libc::SYS_read);
        let begin_read = || {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if std::fs::read_to_string(&syscall)
                    .unwrap()
                    .starts_with(&read_syscall)
                {
                    break QuietRead::begin(pid, tid).unwrap();
                }
                assert!(Instant::now() < deadline, "thread never went to sleep");
                std::thread::yield_now();
            }
        };
        let process = Process::Linux(LinuxProcess::new(pid).unwrap());
        let offsets = chronon_python_engine::offsets::test_support::debug_offsets();
        let mut unwinder = RemoteUnwinder::new_for_test(process, offsets)
            .unwrap()
            .into_initialized();
        let interpreter = InterpreterStateAddr::new(0x1000);
        let tstate = ThreadStateAddr::new(0x2000);
        unwinder.state.caches.remember_tstate(interpreter, tstate);

        let mut state = StoppedThreadState {
            stop: SamplingThreadStop::Quiet(begin_read()),
            ..Default::default()
        };
        assert!(matches!(
            crate::unwinder::process_impl::PendingPythonRead::Skip.frame_walk(&mut state.stop),
            crate::python::stack::threads::FrameWalk::Uncached { .. }
        ));
        assert!(unwinder
            .finish_thread_unwind(state, None)
            .unwrap()
            .is_none());
        assert_eq!(
            unwinder.state.caches.predicted_tstate(interpreter),
            Some(tstate)
        );

        // A capture without saved frames must retain the original descriptor.
        // Reopening procfs with this deliberately invalid pid would fail.
        let read = unwinder.state.quiet_reads.begin(-1, tid).unwrap();
        assert!(read.stack.is_none());
        let state = StoppedThreadState {
            stop: SamplingThreadStop::Quiet(read),
            ..Default::default()
        };
        assert!(unwinder
            .finish_thread_unwind(state, Some(tid))
            .unwrap()
            .is_none());
        let state = StoppedThreadState {
            stop: SamplingThreadStop::Quiet(unwinder.state.quiet_reads.begin(-1, tid).unwrap()),
            ..Default::default()
        };
        let different_tid = NativeThreadId::try_from(tid.as_u64() + 1).unwrap();
        assert!(matches!(
            unwinder.finish_thread_unwind(state, Some(different_tid)),
            Err(Error::ThreadRanDuringRead { tid: actual }) if actual == tid.as_u64()
        ));
        assert!(unwinder
            .state
            .caches
            .predicted_tstate(interpreter)
            .is_none());
        unwinder.state.caches.remember_tstate(interpreter, tstate);

        let state = StoppedThreadState {
            stop: SamplingThreadStop::Quiet(begin_read()),
            ..Default::default()
        };
        wake.write_all(&[1]).unwrap();
        assert_eq!(rx.recv().unwrap(), tid);
        let after_wake = StoppedThreadState {
            stop: SamplingThreadStop::Quiet(begin_read()),
            ..Default::default()
        };
        assert!(matches!(
            unwinder.finish_thread_unwind(state, Some(tid)),
            Err(Error::ThreadRanDuringRead { tid: actual }) if actual == tid.as_u64()
        ));
        assert!(unwinder
            .state
            .caches
            .predicted_tstate(interpreter)
            .is_none());
        wake.write_all(&[1]).unwrap();
        sleeper.join().unwrap();
        assert!(matches!(
            unwinder.finish_thread_unwind(after_wake, Some(tid)),
            Err(Error::ThreadRanDuringRead { tid: actual }) if actual == tid.as_u64()
        ));
    }
}
