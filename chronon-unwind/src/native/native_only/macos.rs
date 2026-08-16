//! macOS native-only unwinding.

use super::{
    cpu_state_to_thread_status, native_frames_to_frame_list, native_thread_sample,
    process_exit_watcher, record_stop_time, NativeOnlyUnwinder,
};
use crate::{
    time_phase, MacOSLiveCapture, NativeThreadId, NativeUnwinder, ProfilingMode, Result,
    ThreadSample, ThreadStatus, ThreadStopState, UnwinderConfig, UnwinderStats,
    MACOS_EAGER_MODULE_REFRESH_SAMPLES,
};
use chronon_process::capture::{CapturedThreadIdentity, ThreadCapture};
use chronon_process::{LibprocThreadHandle, Pid};
use chronon_suspend::ProcessController;
use std::time::Instant;

#[cfg(target_os = "macos")]
impl NativeOnlyUnwinder {
    pub fn new(pid: i32, config: UnwinderConfig) -> Result<Self> {
        let UnwinderConfig {
            profiling,
            native,
            collect_stats,
            ..
        } = config;
        let process = chronon_process::attach(Pid::from_raw(pid))?;
        let task_port = process.task_port().clone();
        let task = task_port.raw();
        let native_unwinder = NativeUnwinder::new(pid, task, native.into())?;

        Ok(Self {
            pid,
            native_unwinder,
            stats: UnwinderStats::default(),
            sample_count: 0,
            mode: profiling.mode,
            capture: MacOSLiveCapture::new(task, native.stack_size.get()),
            controller: ProcessController::new(pid, task),
            exit_watcher: process_exit_watcher(pid),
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
        self.controller
            .enumerate_threads()?
            .into_iter()
            .map(|thread_act| {
                let info = crate::get_thread_identifier(thread_act).map_err(|source| {
                    crate::Error::NativeUnwind {
                        source: Box::new(source),
                    }
                })?;
                Ok((thread_act, info.thread_id, info.thread_handle))
            })
            .collect()
    }

    fn get_thread_cpu_status(&self, thread_handle: LibprocThreadHandle) -> ThreadStatus {
        cpu_state_to_thread_status(chronon_process::state::thread_cpu_state(
            Pid::from_raw(self.pid),
            thread_handle,
        ))
    }

    fn symbolize_after_resume(
        &mut self,
        raw_result: crate::Result<crate::NativeStack>,
    ) -> Option<crate::NativeStack> {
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

        Some(time_phase!(
            self.collect_stats,
            self.stats.phase_timing.symbolization,
            self.native_unwinder.symbolize_stack(raw_stack)
        ))
    }

    /// Sample all threads and invoke the callback for each thread's stack.
    pub fn sample_all_threads<F>(&mut self, mut callback: F) -> Result<()>
    where
        F: FnMut(ThreadSample<'_>) -> Result<()>,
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
            if !matches!(self.mode, ProfilingMode::All) && cpu_status.should_skip(self.mode) {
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
                    self.native_unwinder.unwind_captured_raw(&mut captured)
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
                    tracing::trace!(
                        target: "chronon::unwinder::native",
                        tid = %tid,
                        error = %error,
                        "failed to capture native thread state"
                    );
                    continue;
                }
            };
            let native_stack = self.symbolize_after_resume(raw_result);

            let Some(native_stack) = native_stack else {
                continue;
            };

            if native_stack.is_empty() {
                continue;
            }

            let frame_list = native_frames_to_frame_list(native_stack.frames);

            if !frame_list.is_empty() {
                callback(native_thread_sample(
                    tid,
                    &frame_list,
                    cpu_status,
                    ThreadStopState::None,
                ))?;
            }
        }

        Ok(())
    }
}
