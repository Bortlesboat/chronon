//! macOS native-only unwinding.

use super::{
    captured_native_thread_sample, record_stop_time, split_processed_stack, thread_cpu_status,
    NativeOnlyUnwinder,
};
use crate::native::NativeProcessing;
use crate::stats::record_native_unwind_outcome;
use crate::{
    time_phase, MacOSLiveCapture, NativeThreadId, NativeUnwinder, Result, ThreadStatus,
    ThreadStopState, UnwinderConfig, UnwinderStats, MACOS_EAGER_MODULE_REFRESH_SAMPLES,
};
use chronon_native_engine::capture_contract::{CapturedThreadIdentity, ThreadCapture};
use chronon_process::state::ProcessExitWatcher;
use chronon_process::{LibprocThreadHandle, Pid};
use chronon_suspend::ProcessController;
use mach2::kern_return::KERN_TERMINATED;
use mach2::message::MACH_SEND_INVALID_DEST;
use std::time::Instant;

impl NativeOnlyUnwinder {
    pub(super) fn new_with_processing(
        pid: i32,
        config: UnwinderConfig,
        processing: NativeProcessing,
    ) -> Result<Self> {
        let UnwinderConfig {
            profiling,
            native,
            collect_stats,
            ..
        } = config;
        let process = chronon_process::attach(Pid::from_raw(pid))?;
        let task_port = process.task_port().clone();
        let task = task_port.raw();
        let native_unwinder =
            NativeUnwinder::with_task(pid, task, None, native.engine, processing)?;

        Ok(Self {
            pid,
            native_unwinder,
            stats: UnwinderStats::default(),
            sample_count: 0,
            mode: profiling.mode,
            skip_non_matching_threads: profiling.skip_non_matching_threads,
            capture: MacOSLiveCapture::new(task, native.stack_size.get()),
            controller: ProcessController::new(pid, task),
            exit_watcher: ProcessExitWatcher::try_new_or_log(Pid::from_raw(pid)),
            collect_stats,
            _task_port: task_port,
        })
    }

    pub(super) fn setup_process_controller(&mut self) -> Result<()> {
        // Seize all threads
        self.controller.seize_all_threads()?;
        Ok(())
    }

    /// Refresh aggressively during early process startup so dyld-published
    /// modules become available as soon as they appear.
    fn maybe_refresh_modules(&mut self) -> Result<()> {
        if self.sample_count <= MACOS_EAGER_MODULE_REFRESH_SAMPLES {
            self.native_unwinder.refresh_modules()?;
        } else if self.native_unwinder.check_and_refresh_modules()? {
            tracing::debug!(
                target: "chronon::unwinder::native",
                "Library change detected via dyld timestamp polling"
            );
        }
        Ok(())
    }

    /// Get thread_act_t values and their corresponding thread identifiers.
    fn enumerate_threads_with_acts(
        &self,
    ) -> Result<Vec<(u32, NativeThreadId, LibprocThreadHandle)>> {
        let thread_acts = self.controller.enumerate_threads()?;
        let mut threads = Vec::with_capacity(thread_acts.len());
        for thread_act in thread_acts {
            match crate::get_thread_identifier(thread_act) {
                Ok(info) => threads.push((thread_act, info.thread_id, info.thread_handle)),
                Err(
                    error @ chronon_native_engine::Error::MachKernel {
                        code: KERN_TERMINATED | MACH_SEND_INVALID_DEST,
                        ..
                    },
                ) => {
                    tracing::debug!(
                        target: "chronon::mach::thread",
                        thread_act,
                        %error,
                        "thread exited during enumeration"
                    );
                }
                Err(error) => {
                    return Err(crate::Error::NativeUnwind {
                        source: Box::new(error),
                    });
                }
            }
        }
        Ok(threads)
    }

    fn get_thread_cpu_status(&self, thread_handle: LibprocThreadHandle) -> ThreadStatus {
        thread_cpu_status(self.mode, || {
            chronon_process::state::thread_cpu_state(Pid::from_raw(self.pid), thread_handle)
        })
    }

    fn process_after_resume(
        &mut self,
        raw_result: crate::Result<chronon_native_engine::RawNativeStack>,
    ) -> Option<crate::native::ProcessedNativeStack> {
        record_native_unwind_outcome(
            &self.stats.error_stats,
            self.collect_stats,
            raw_result.as_ref().map(|stack| stack.stop_reason()),
        );
        let raw_stack = match raw_result {
            Ok(stack) => stack,
            Err(e) => {
                tracing::trace!(
                    target: "chronon::unwinder::native",
                    error = %e,
                    "while-stopped native unwind failed"
                );
                return None;
            }
        };

        let timing = self
            .collect_stats
            .then_some(&mut self.stats.phase_timing.symbolization);
        Some(self.native_unwinder.process_stack(raw_stack, timing))
    }

    pub(super) fn sample_all_threads_impl<F>(&mut self, callback: &mut F) -> Result<()>
    where
        F: FnMut(crate::CapturedThreadSample<'_>) -> Result<()>,
    {
        // Drain any pending events first
        if self.drain_events() {
            return Err(chronon_process::Error::ProcessNotFound { pid: self.pid }.into());
        }
        self.maybe_refresh_modules()?;

        self.sample_count += 1;
        if self.collect_stats {
            self.stats.total_samples += 1;
        }

        // Get threads with their thread_act and thread_id
        let threads = self.enumerate_threads_with_acts()?;
        let mut active = threads
            .iter()
            .map(|&(port, thread_id, _)| (port, thread_id));
        self.capture.retain_threads(&mut active);

        for (thread_act, tid, thread_handle) in threads {
            let cpu_status = self.get_thread_cpu_status(thread_handle);
            if self.skips_thread(cpu_status) {
                continue;
            }
            // Stop thread using ProcessController
            let stopped = match time_phase!(
                self.collect_stats,
                self.stats.phase_timing.suspend_control,
                self.controller.stop_thread_scoped(thread_act)
            ) {
                Ok(stopped) => stopped,
                Err(e) => {
                    tracing::debug!(
                        target: "chronon::mach::thread",
                        tid = %tid,
                        error = %e,
                        "failed to stop thread"
                    );
                    continue;
                }
            };
            let stopped_at = self.collect_stats.then(Instant::now);

            // Capture while stopped
            let captured = time_phase!(
                self.collect_stats,
                self.stats.phase_timing.native_capture,
                self.capture
                    .capture_inner(CapturedThreadIdentity::MachThread {
                        port: thread_act,
                        thread_id: tid,
                    })
            );
            let raw_result = captured.map(|mut captured| {
                // macOS fallback stack reads access live Mach task memory, so
                // raw frame walking must finish before the thread resumes.
                let result = time_phase!(
                    self.collect_stats,
                    self.stats.phase_timing.native_unwind,
                    self.native_unwinder
                        .unwind_captured_raw(&mut captured)
                        .map_err(crate::Error::from)
                );
                self.capture.recycle(captured);
                result
            });

            let resume_result = time_phase!(
                self.collect_stats,
                self.stats.phase_timing.suspend_control,
                stopped.resume(None)
            );
            record_stop_time(&mut self.stats, stopped_at);
            if let Err(e) = resume_result {
                tracing::warn!(
                    target: "chronon::mach::thread",
                    tid = %tid,
                    error = %e,
                    "failed to resume thread"
                );
                continue;
            }

            let raw_result = match raw_result {
                Ok(raw_result) => raw_result,
                Err(error) => {
                    if self.collect_stats {
                        self.stats
                            .error_stats
                            .record(crate::SampleErrorKind::NativeThreadCapture);
                    }
                    tracing::trace!(
                        target: "chronon::unwinder::native",
                        tid = %tid,
                        error = %error,
                        "failed to capture native thread state"
                    );
                    continue;
                }
            };
            let Some(processed) = self.process_after_resume(raw_result) else {
                continue;
            };
            let (frame_list, raw_native) = split_processed_stack(processed);

            if !frame_list.is_empty() || raw_native.is_some() {
                callback(captured_native_thread_sample(
                    tid,
                    &frame_list,
                    cpu_status,
                    raw_native,
                    ThreadStopState::None,
                ))?;
            }
        }

        Ok(())
    }
}
