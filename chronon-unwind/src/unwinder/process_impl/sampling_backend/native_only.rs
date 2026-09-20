//! Native-only thread streaming and operating-system thread enumeration.

use chronon_process::capture::ThreadCapture;
use chronon_process::state::CpuState;
use chronon_process::{NativeThreadId, Process};

use crate::python::stack::threads;
use crate::types::frame::FrameList;
#[cfg(target_os = "macos")]
use crate::Error;
#[cfg(target_os = "linux")]
use crate::ProcessMemory;
use crate::{ProfilingMode, Result, ThreadInfo};

#[cfg(target_os = "macos")]
use super::super::MacThreadSnapshot;
#[cfg(not(target_os = "macos"))]
use super::super::OsThread;
use super::super::{Initialized, OwnedThreadSample, RemoteUnwinder, ThreadSampleEvent};

impl<C: ThreadCapture> RemoteUnwinder<Process, C, Initialized> {
    /// Unwind a native-only thread (no Python frames).
    ///
    /// Report it only when it has frames, deferred raw data, or a stop event.
    /// `observe_stop_state` records scheduler state before the stop request.
    fn unwind_native_only_thread(
        &mut self,
        tid: NativeThreadId,
        status: threads::ThreadStatus,
        observe_stop_state: bool,
        #[cfg(target_os = "linux")] syscall: Option<chronon_process::syscall::SyscallObservation>,
    ) -> Result<Option<OwnedThreadSample>> {
        let mut state = self.prepare_native_thread(
            tid,
            observe_stop_state,
            #[cfg(target_os = "linux")]
            syscall,
        );
        let stop_state = state.stop.state();
        let observed_uninterruptible = state.observed_uninterruptible(tid);
        #[cfg(target_os = "linux")]
        let syscall = self.capture_syscall(&mut state);

        #[cfg(target_os = "macos")]
        self.unwind_native_while_stopped(&mut state);

        let native_result = self
            .finish_thread_unwind(state)?
            .and_then(|state| self.unwind_native_stack(state));
        let (stack, raw_native) = match native_result {
            // A fatally truncated stack has no usable frames. Keep the other
            // sample state, including its stop state.
            Some(Ok(raw_stack))
                if crate::native::is_fatal_native_truncation(
                    raw_stack.stop_reason().framehop_error_kind(),
                ) =>
            {
                self.record_native_unwind_outcome(Ok(raw_stack.stop_reason()));
                (FrameList::default(), None)
            }
            Some(Ok(raw_stack)) => match self.process_native_stack(raw_stack)? {
                crate::native::ProcessedNativeStack::Deferred(raw_stack) => {
                    self.record_native_unwind_outcome(Ok(raw_stack.stop_reason()));
                    (FrameList::default(), Some(raw_stack))
                }
                crate::native::ProcessedNativeStack::Inline(native_stack) => {
                    self.record_native_unwind_outcome(Ok(&native_stack.stop_reason));
                    (
                        crate::native::frame_list_from_native_stack(native_stack),
                        None,
                    )
                }
            },
            Some(Err(error)) => {
                self.record_native_unwind_outcome(Err(&error));
                (FrameList::default(), None)
            }
            None => (FrameList::default(), None),
        };
        let sample = OwnedThreadSample {
            interpreter_id: None,
            observed_uninterruptible,
            stop_state,
            raw_native,
            thread_info: ThreadInfo {
                thread_id: tid,
                status,
                stack,
                incomplete_reason: None,
                python_frame_locals: None,
                #[cfg(target_os = "linux")]
                syscall,
            },
        };
        let report = !sample.thread_info.stack.is_empty()
            || sample.raw_native.is_some()
            || sample.stop_state != crate::ThreadStopState::None;
        Ok(report.then_some(sample))
    }

    /// Sample pure native threads (not registered with Python's interpreter).
    ///
    /// These are threads created via `pthread_create`, `std::thread`, etc. that
    /// don't have a Python thread state. `observe_stop_state` records their
    /// scheduler state before stopping.
    pub(in super::super) fn sample_native_only_threads<F>(
        &mut self,
        observe_stop_state: bool,
        callback: &mut F,
    ) -> Result<()>
    where
        F: FnMut(ThreadSampleEvent) -> Result<()>,
    {
        let os_threads = self.enumerate_os_threads()?;
        // Keep early errors in `result` so the macOS thread buffer is restored.
        let result = (|| {
            if os_threads.is_empty() {
                return Ok(());
            }

            let total_threads = os_threads.len();
            let python_thread_count = self.core.seen_threads.len();
            let native_only_count = os_threads
                .iter()
                .filter(|thread| !self.core.seen_threads.contains(&thread.id))
                .count();
            if native_only_count == 0 {
                return Ok(());
            }

            tracing::debug!(
                target: "chronon::unwinder::native",
                "Sampling {} native-only threads (out of {} total, {} Python)",
                native_only_count,
                total_threads,
                python_thread_count
            );

            for thread in &os_threads {
                let tid = thread.id;
                if self.core.seen_threads.contains(&tid) {
                    continue;
                }
                #[cfg(target_os = "linux")]
                let syscall = self.observe_syscall(tid);
                let mut status = threads::ThreadStatus::empty();
                if matches!(
                    self.core.profiling_config.mode,
                    ProfilingMode::Cpu | ProfilingMode::All
                ) {
                    let cpu_state = {
                        #[cfg(target_os = "linux")]
                        {
                            if self.core.profiling_config.capture_syscalls {
                                syscall
                                    .as_ref()
                                    .map_or(CpuState::Unknown, |syscall| syscall.cpu_state())
                            } else {
                                threads::get_native_thread_status(self, tid)
                            }
                        }
                        #[cfg(target_os = "macos")]
                        {
                            threads::get_native_thread_status(self, thread.libproc_handle)
                        }
                    };
                    match cpu_state {
                        CpuState::Running => status |= threads::ThreadStatus::ON_CPU,
                        CpuState::Unknown
                            if self.core.profiling_config.mode == ProfilingMode::Cpu =>
                        {
                            status |= threads::ThreadStatus::UNKNOWN;
                        }
                        CpuState::Idle | CpuState::Unknown => {}
                    }
                }

                if self.core.profiling_config.skip_non_matching_threads
                    && status.should_skip(self.core.profiling_config.mode)
                {
                    continue;
                }

                #[cfg(target_os = "linux")]
                let sample =
                    self.unwind_native_only_thread(tid, status, observe_stop_state, syscall)?;
                #[cfg(target_os = "macos")]
                let sample = self.unwind_native_only_thread(tid, status, observe_stop_state)?;
                if let Some(sample) = sample {
                    if !sample.thread_info.stack.is_empty() || sample.raw_native.is_some() {
                        self.core.seen_threads.insert(tid);
                    }
                    callback(ThreadSampleEvent::Thread(sample))?;
                }
            }

            Ok(())
        })();

        #[cfg(target_os = "macos")]
        {
            let mut os_threads = os_threads;
            os_threads.clear();
            debug_assert!(self.core.mac_threads_scratch.is_empty());
            self.core.mac_threads_scratch = os_threads;
        }

        result
    }

    /// Enumerate all OS-level threads for the target process.
    // Priority: core-file backends enumerate threads from ELF core notes;
    // live backends return empty and fall through to process controller or /proc.
    #[cfg(target_os = "linux")]
    fn enumerate_os_threads(&mut self) -> Result<Vec<OsThread>> {
        let tids = self.core.native_capture.thread_ids();
        if !tids.is_empty() {
            return Ok(tids.into_iter().map(|id| OsThread { id }).collect());
        }

        if let Some(controller) = self.process_controller_mut() {
            Ok(controller
                .enumerate_threads()?
                .into_iter()
                .map(|id| OsThread { id })
                .collect())
        } else {
            // Fallback: read /proc/PID/task directly
            let task_path = format!("/proc/{}/task", self.core.handle.pid());
            let mut threads = Vec::new();
            for entry in std::fs::read_dir(&task_path)? {
                let entry = entry?;
                let Some(id) = entry
                    .file_name()
                    .to_str()
                    .and_then(|name| name.parse::<u64>().ok())
                else {
                    continue;
                };
                threads.push(OsThread {
                    id: NativeThreadId::try_from(id)?,
                });
            }
            Ok(threads)
        }
    }

    /// Enumerate all OS-level threads for the target process.
    #[cfg(target_os = "macos")]
    fn enumerate_os_threads(&mut self) -> Result<Vec<MacThreadSnapshot>> {
        let thread_acts = match self.core.process_controller.as_ref() {
            Some(controller) => controller.enumerate_threads()?,
            None => {
                self.core.mac_threads_scratch.clear();
                return Ok(std::mem::take(&mut self.core.mac_threads_scratch));
            }
        };

        self.core.mac_threads_scratch.clear();
        for thread_act in thread_acts {
            let info = crate::native::get_thread_identifier(thread_act).map_err(|source| {
                Error::NativeUnwind {
                    source: Box::new(source),
                }
            })?;
            self.core.mac_threads_scratch.push(MacThreadSnapshot {
                port: thread_act,
                id: info.thread_id,
                libproc_handle: info.thread_handle,
            });
        }
        std::mem::swap(
            &mut self.core.mac_threads,
            &mut self.core.mac_threads_scratch,
        );
        self.core.mac_threads_scratch.clear();
        self.core
            .mac_threads_scratch
            .extend_from_slice(&self.core.mac_threads);
        Ok(std::mem::take(&mut self.core.mac_threads_scratch))
    }
}
