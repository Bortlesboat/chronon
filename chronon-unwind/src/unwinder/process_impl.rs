//! Process-specific unwinder implementation.
//!
//! This module contains the implementation of `RemoteUnwinder` for the `Process` type,
//! providing methods like `init()` and `get_stack_trace()`.

mod sampling_backend;

use std::time::Instant;

#[cfg(target_os = "macos")]
use super::remote::MacThreadSnapshot;
use super::remote::{Initialized, RemoteUnwinder, Uninitialized};
#[cfg(test)]
use crate::native::NativeFramehopErrorKind;
use crate::native::NativeUnwindStopReason;
use crate::python::stack::prefetch::{
    read_frame_then_interp_then_tstate, FrameReadBuffer, InterpreterReadBuffers,
    ThreadStateSnapshot,
};
use crate::python::stack::threads;
use crate::stats::{sample_error_for_framehop, SampleErrorKind};
#[cfg(test)]
use crate::types::frame::FrameList;
use crate::ThreadSelection;
use crate::{
    DumpInterpreterResult, DumpThreadResult, Error, ErrorContext, InterpreterResult, ProcessMemory,
    Result, ThreadInfo, ThreadSample,
};
use chronon_process::capture::{CapturedState, ThreadCapture};
use chronon_process::NativeThreadId;
use chronon_process::{Process, RemoteRead};
use chronon_python_engine::constants::{SIZEOF_INTERP_FRAME, SIZEOF_THREAD_STATE};
use chronon_python_engine::offsets::v312;
use chronon_python_engine::{
    FrameAddr, InterpreterStateAddr, RemoteInterpreterState, RemoteInterpreterStateReadSpec,
    ThreadStateAddr,
};

type RawNativeUnwindResult = std::result::Result<chronon_native_engine::RawNativeStack, Error>;

/// Native capture form produced by the active platform backend.
enum CapturedNativeState {
    Live(CapturedState),
    #[cfg(target_os = "macos")]
    RawUnwind(RawNativeUnwindResult),
    #[cfg(target_os = "linux")]
    Core(chronon_process::capture::CapturedState),
}

#[cfg(test)]
#[path = "process_impl_tests.rs"]
mod tests;

#[cfg(not(target_os = "macos"))]
struct OsThread {
    id: NativeThreadId,
}

/// State captured while a thread is stopped for unwinding.
#[derive(Default)]
struct StoppedThreadState {
    stop: SamplingThreadStop,
    native_state: Option<CapturedNativeState>,
    stopped_at: Option<Instant>,
    #[cfg(target_os = "linux")]
    syscall: Option<chronon_process::syscall::SyscallObservation>,
    /// Scheduler state read before the stop request, with its native thread ID.
    #[cfg(target_os = "linux")]
    stop_observation: Option<ThreadStopObservation>,
}

/// A thread ID and its scheduler state before the stop request.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
struct ThreadStopObservation {
    /// Native thread ID.
    thread_id: NativeThreadId,
    /// Whether procfs reported Linux `D` state before the stop request.
    uninterruptible: bool,
}

impl StoppedThreadState {
    /// Return the recorded D-state flag for this thread.
    /// Return `None` if no state was recorded or the thread ID does not match.
    #[cfg(target_os = "linux")]
    fn observed_uninterruptible(&self, sampled_thread_id: NativeThreadId) -> Option<bool> {
        self.stop_observation
            .filter(|observation| observation.thread_id == sampled_thread_id)
            .map(|observation| observation.uninterruptible)
    }

    #[cfg(not(target_os = "linux"))]
    fn observed_uninterruptible(&self, _sampled_thread_id: NativeThreadId) -> Option<bool> {
        None
    }
}

#[derive(Clone, Copy, Default)]
/// Ownership state of a sampling stop.
enum SamplingThreadStop {
    /// No stop was acquired. Core files and nonblocking read paths use this.
    #[default]
    Unavailable,
    /// A Linux interrupt was sent, but its stop event has not arrived.
    #[cfg(target_os = "linux")]
    Pending(u64),
    /// The controller owns a completed stop token.
    Stopped(chronon_suspend::ThreadStopped),
}

/// Options for one stack capture.
///
/// Defaults disable locals, Python reads during pending stops, and extra
/// scheduler-state reads.
#[derive(Clone, Copy, Default)]
struct CaptureOptions {
    /// Read local variables if local-variable capture is configured.
    collect_locals: bool,
    /// Read or skip Python frames while the stop is pending.
    pending_python: PendingPythonRead,
    /// Read scheduler state before requesting the stop, even without syscall
    /// capture. Do not wait for the stop event if the thread is in `D` state.
    observe_stop_state: bool,
}

/// Whether to read Python frames while a thread stop is pending.
#[derive(Clone, Copy, Default)]
enum PendingPythonRead {
    /// Do not read Python frames.
    #[default]
    Skip,
    /// Read Python frames without waiting for the stop event.
    Read,
}

impl PendingPythonRead {
    /// Return true when Python frames should be skipped for this stop state.
    fn skip_walk(self, stop_state: crate::ThreadStopState) -> bool {
        matches!(self, Self::Skip) && matches!(stop_state, crate::ThreadStopState::Pending(_))
    }
}

impl SamplingThreadStop {
    fn stopped(self) -> Option<chronon_suspend::ThreadStopped> {
        match self {
            Self::Stopped(stopped) => Some(stopped),
            Self::Unavailable => None,
            #[cfg(target_os = "linux")]
            Self::Pending(_) => None,
        }
    }

    fn state(self) -> crate::ThreadStopState {
        match self {
            Self::Unavailable => crate::ThreadStopState::None,
            #[cfg(target_os = "linux")]
            Self::Pending(stop_id) => crate::ThreadStopState::Pending(stop_id),
            Self::Stopped(stopped) => crate::ThreadStopState::Completed(stopped.stop_id()),
        }
    }
}

#[inline]
fn sample_error_for_stop_reason(reason: &NativeUnwindStopReason) -> Option<SampleErrorKind> {
    match reason {
        NativeUnwindStopReason::Complete => None,
        NativeUnwindStopReason::MaxFrames => Some(SampleErrorKind::NativeStackMaxFrames),
        NativeUnwindStopReason::FramehopError(kind) => Some(sample_error_for_framehop(*kind)),
    }
}

fn starting_tstate<P: ProcessMemory, C: ThreadCapture, S>(
    state: RemoteInterpreterState,
    unwinder: &RemoteUnwinder<P, C, S>,
) -> Option<ThreadStateAddr> {
    if matches!(unwinder.core.thread_selection, ThreadSelection::OnlyActive) {
        state.gil_locked.then_some(state.gil_holder)
    } else if unwinder.core.tstate_addr.is_null() {
        Some(state.threads_head)
    } else {
        Some(unwinder.core.tstate_addr)
    }
}

fn thread_sample_context(
    state: RemoteInterpreterState,
    tstate_addr: ThreadStateAddr,
) -> threads::ThreadSampleContext {
    threads::ThreadSampleContext {
        tstate_addr,
        gil_holder_tstate: state.gil_holder,
        gc_frame: state.gc_frame,
        gc_collecting: state.gc_collecting,
        interp_addr: state.address,
    }
}

/// Interpreter state and speculative data captured in one sampling read.
struct InterpreterRead {
    state: RemoteInterpreterState,
    thread_snapshot: Option<ThreadStateSnapshot>,
    code_object_generation: Option<u64>,
}

/// Python and native stack data from one thread.
/// Stopped threads have been resumed. The suspension backend tracks pending stops.
struct ThreadUnwindOutcome {
    /// Python thread data and the address of the next thread state.
    python: threads::ThreadUnwindResult,
    /// Stop state at the time of capture, before the thread was resumed.
    stop_state: crate::ThreadStopState,
    /// D-state flag before the stop request, or `None` if no matching state was read.
    observed_uninterruptible: Option<bool>,
    /// Native frames to process later. `None` if no native frames were captured
    /// or they were merged into the Python stack.
    raw_native: Option<chronon_native_engine::RawNativeStack>,
}

/// One callback sample with owned storage for deferred delivery.
struct OwnedThreadSample {
    interpreter_id: Option<i64>,
    thread_info: ThreadInfo,
    /// D-state flag before the stop request, or `None` if no matching state was read.
    observed_uninterruptible: Option<bool>,
    stop_state: crate::ThreadStopState,
    raw_native: Option<chronon_native_engine::RawNativeStack>,
}

// Keeping thread samples inline avoids a heap allocation on every sampled thread.
/// Events sent to a sampling callback in traversal order.
#[allow(clippy::large_enum_variant)]
enum ThreadSampleEvent {
    /// Starts the interpreter group for following thread events.
    BeginInterpreter(i64),
    /// Owns one thread sample until the callback handles it.
    Thread(OwnedThreadSample),
}

impl OwnedThreadSample {
    fn borrowed(&self) -> ThreadSample<'_> {
        ThreadSample {
            interpreter_id: self.interpreter_id,
            thread_id: self.thread_info.thread_id,
            status: self.thread_info.status,
            frames: &self.thread_info.stack,
            incomplete_reason: self.thread_info.incomplete_reason.as_ref(),
            stop_state: self.stop_state,
            #[cfg(target_os = "linux")]
            syscall_description: self
                .thread_info
                .syscall
                .as_ref()
                .and_then(|syscall| syscall.description.as_deref()),
        }
    }
}

/// Set the dump stop issue from the stop state and recorded scheduler state.
impl From<OwnedThreadSample> for DumpThreadResult {
    fn from(sample: OwnedThreadSample) -> Self {
        let stop_issue = match (sample.stop_state, sample.observed_uninterruptible) {
            (crate::ThreadStopState::Pending(_), Some(true)) => {
                Some(crate::DumpThreadStopIssue::UninterruptibleSleep)
            }
            (crate::ThreadStopState::Pending(_), Some(false)) => {
                Some(crate::DumpThreadStopIssue::Pending)
            }
            _ => None,
        };
        Self {
            thread_info: sample.thread_info,
            stop_issue,
        }
    }
}

fn emit_nonempty_thread_sample<F>(sample: &OwnedThreadSample, callback: &mut F) -> Result<()>
where
    F: FnMut(ThreadSample<'_>) -> Result<()>,
{
    // Stop-state events must reach the caller even when no stack was safe to read.
    if sample.thread_info.stack.is_empty() && sample.stop_state == crate::ThreadStopState::None {
        return Ok(());
    }
    callback(sample.borrowed())
}

const NATIVE_ONLY_INTERPRETER_ID: i64 = -1;

fn take_matching_thread_snapshot(
    snapshot: &mut Option<ThreadStateSnapshot>,
    tstate_addr: ThreadStateAddr,
) -> Option<ThreadStateSnapshot> {
    if snapshot
        .as_ref()
        .is_some_and(|snapshot| snapshot.tstate_addr() == tstate_addr)
    {
        snapshot.take()
    } else {
        None
    }
}

impl<C: ThreadCapture, S> RemoteUnwinder<Process, C, S> {
    fn is_core_file(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            matches!(self.core.handle, Process::CoreFile(_))
        }

        #[cfg(target_os = "macos")]
        {
            false
        }
    }
}

impl<C: ThreadCapture> RemoteUnwinder<Process, C, Uninitialized> {
    /// Initialize the unwinder with the given thread selection.
    ///
    /// Consumes self and returns an initialized unwinder that can perform
    /// stack trace collection. This enforces at compile time that `init()`
    /// must be called before `get_stack_trace()`.
    ///
    /// # Errors
    /// Returns an error if validating debug offsets or reading initial state fails.
    pub fn init(
        mut self,
        selection: ThreadSelection,
    ) -> Result<RemoteUnwinder<Process, C, Initialized>> {
        if self.core.debug_offsets.cookie != *chronon_python_engine::offsets::PY_DEBUG_COOKIE {
            return Err(Error::InvalidDebugOffsetsCookie);
        }

        self.core.thread_selection = selection;

        let all_threads = selection != ThreadSelection::MainThread;
        let runtime_start_address = self.core.runtime_start_address;
        let (interpreter_addr, tstate_addr) =
            threads::populate_initial_state_data(all_threads, &mut self, runtime_start_address)?;
        self.core.interpreter_addr = interpreter_addr;
        self.core.tstate_addr = tstate_addr;

        if self.is_core_file() {
            // Core-file targets have no writable thread state for
            // `last_profiled_frame` bookmarks.
            self.disable_frame_cache();
        }

        if self.frame_cache_offsets().is_some() {
            chronon_python_engine::clear_last_profiled_frames(
                &self.core.handle,
                self.core.interpreter_addr,
                &self.core.debug_offsets,
            )?;
        }

        // Initialize process controller for blocking mode or native unwinding.
        // Core files never use a live controller.
        let needs_controller = self.core.profiling_config.blocking || self.native_enabled();

        #[cfg(target_os = "linux")]
        if needs_controller && !self.is_core_file() && self.process_controller_mut().is_none() {
            let pid = self.core.handle.pid();
            let process = match &self.core.handle {
                Process::Linux(process) => Some(process.clone()),
                _ => None,
            };
            self.init_process_controller(pid.as_raw(), process)
                .with_context(|| {
                    format!("failed to initialize process controller for pid {pid}")
                })?;
        }

        #[cfg(target_os = "macos")]
        if needs_controller && self.process_controller_mut().is_none() {
            let pid = self.core.handle.pid();
            let task = self.core.handle.task();
            self.init_process_controller(pid.as_raw(), task)
                .with_context(|| {
                    format!("failed to initialize process controller for pid {pid}")
                })?;
        }

        // Convert to Initialized state using the helper in remote.rs
        Ok(self.into_initialized())
    }
}

/// Core sampling methods only available on Initialized unwinders.
///
/// These methods require the unwinder to have been initialized via `init()`,
/// which is enforced at compile time through the `Initialized` typestate.
impl<C: ThreadCapture> RemoteUnwinder<Process, C, Initialized> {
    fn drain_controller_and_confirm_exit_hint(&mut self) -> bool {
        let Some(controller) = self.core.process_controller.as_mut() else {
            return false;
        };
        chronon_suspend::drain_and_confirm_exit(
            controller,
            &mut self.core.process_exit_watcher,
            self.core.handle.pid().as_raw(),
        )
    }

    #[cfg(target_os = "macos")]
    fn refresh_mach_threads(&mut self) {
        self.core.mac_threads.clear();
        let Some(controller) = self.core.process_controller.as_ref() else {
            return;
        };
        let Ok(thread_ports) = controller.enumerate_threads() else {
            return;
        };
        for port in thread_ports {
            if let Ok(info) = crate::native::get_thread_identifier(port) {
                self.core.mac_threads.push(MacThreadSnapshot {
                    port,
                    id: info.thread_id,
                    libproc_handle: info.thread_handle,
                });
            }
        }
        let mut active = self
            .core
            .mac_threads
            .iter()
            .map(|thread| (thread.port, thread.id));
        self.core.native_capture.retain_threads(&mut active);
    }

    /// Detach the process controller and return a root exit status it consumed.
    pub fn detach_and_take_root_process_exit(
        &mut self,
    ) -> Result<Option<chronon_suspend::ProcessExit>> {
        let Some(controller) = self.core.process_controller.as_mut() else {
            return Ok(None);
        };
        Ok(controller.detach_and_take_root_process_exit()?)
    }

    /// Detach the process controller while preserving any observed root exit.
    #[cfg(target_os = "linux")]
    pub fn detach(&mut self) -> Result<()> {
        if let Some(controller) = self.core.process_controller.as_mut() {
            controller.detach()?;
        }
        Ok(())
    }

    /// Nonblockingly resume stops already requested by this unwinder.
    #[cfg(target_os = "linux")]
    pub fn release_outstanding_stops(&mut self) -> Result<()> {
        if let Some(controller) = self.core.process_controller.as_mut() {
            controller.release_outstanding_stops()?;
        }
        Ok(())
    }

    /// Drain every tracked TID and resume any stop owned by this unwinder.
    #[cfg(target_os = "linux")]
    pub fn drain_and_release_outstanding_stops(&mut self) -> Result<()> {
        if let Some(controller) = self.core.process_controller.as_mut() {
            controller.drain_and_release_outstanding_stops()?;
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn release_outstanding_stops_after_error(&mut self) {
        if let Err(error) = self.drain_and_release_outstanding_stops() {
            tracing::warn!(
                target: "chronon::ptrace::thread",
                %error,
                "failed to drain and release sampling stops after an unwind error"
            );
        }
    }

    /// Collect stack traces from all Python threads.
    ///
    /// # Errors
    /// Returns an error if reading interpreter or thread state from remote memory fails.
    pub fn get_stack_trace(&mut self) -> Result<Vec<InterpreterResult>> {
        self.collect_stack_trace(
            CaptureOptions {
                collect_locals: true,
                ..CaptureOptions::default()
            },
            |interpreter_id| InterpreterResult {
                interpreter_id,
                threads: Vec::new(),
            },
            |result, sample| result.threads.push(sample.thread_info),
        )
    }

    /// Collect thread stacks and stop issues for one dump attempt.
    ///
    /// Reads Python frames even if a stop is pending. Resumes stopped threads
    /// before returning, including on error.
    ///
    /// # Errors
    /// Returns an error if reading interpreter or thread state from remote memory fails.
    #[doc(hidden)]
    pub fn get_dump_stack_trace(&mut self) -> Result<Vec<DumpInterpreterResult>> {
        self.collect_stack_trace(
            CaptureOptions {
                collect_locals: true,
                pending_python: PendingPythonRead::Read,
                observe_stop_state: true,
            },
            |interpreter_id| DumpInterpreterResult {
                interpreter_id,
                threads: Vec::new(),
            },
            |result, sample| result.threads.push(sample.into()),
        )
    }

    /// Collect captured threads into interpreter groups.
    ///
    /// Adds native-only threads to the first interpreter group. If there is no
    /// interpreter, creates a group with ID `-1`.
    /// Returns an error if a Python thread arrives before an interpreter event.
    fn collect_stack_trace<T>(
        &mut self,
        options: CaptureOptions,
        mut new_interpreter: impl FnMut(i64) -> T,
        mut push_thread: impl FnMut(&mut T, OwnedThreadSample),
    ) -> Result<Vec<T>> {
        let mut results = Vec::new();
        let mut current_interpreter_id = None;
        self.capture_threads(options, &mut |event| {
            match event {
                ThreadSampleEvent::BeginInterpreter(interpreter_id) => {
                    current_interpreter_id = Some(interpreter_id);
                    results.push(new_interpreter(interpreter_id));
                }
                ThreadSampleEvent::Thread(sample) => match sample.interpreter_id {
                    None => {
                        if results.is_empty() {
                            results.push(new_interpreter(NATIVE_ONLY_INTERPRETER_ID));
                        }
                        push_thread(&mut results[0], sample);
                    }
                    Some(interpreter_id) => {
                        let result = results.last_mut().ok_or_else(|| {
                            Error::InvalidData(
                                "thread sample arrived before its interpreter event".to_string(),
                            )
                        })?;
                        debug_assert_eq!(current_interpreter_id, Some(interpreter_id));
                        push_thread(result, sample);
                    }
                },
            }
            Ok(())
        })?;
        Ok(results)
    }

    /// Capture stacks and send interpreter and thread events to `sink`.
    /// Interpreter boundaries are emitted separately so the collected adapter can
    /// retain interpreters whose threads were all filtered out.
    fn capture_threads<F>(&mut self, options: CaptureOptions, sink: &mut F) -> Result<()>
    where
        F: FnMut(ThreadSampleEvent) -> Result<()>,
    {
        // Scratch walkers are moved out and always restored after the traversal.
        // Error cleanup also releases pending live-process stops.
        if self.core.collect_stats {
            self.core.stats.total_samples += 1;
        }

        if self.drain_controller_and_confirm_exit_hint() {
            let pid = self.core.handle.pid();
            return Err(chronon_process::Error::ProcessNotFound { pid: pid.as_raw() }.into());
        }

        #[cfg(target_os = "macos")]
        self.refresh_mach_threads();

        chronon_process::debug_log!(
            "Interpreter address",
            "interpreter_addr = 0x{:x}",
            self.core.interpreter_addr.as_usize()
        );

        #[cfg(target_os = "linux")]
        if let Err(error) = self.maybe_refresh_native_modules() {
            self.release_outstanding_stops_after_error();
            return Err(error);
        }
        #[cfg(target_os = "macos")]
        self.maybe_refresh_native_modules()?;
        self.core.caches.begin_sample();
        if self.native_enabled() && self.core.include_native_threads {
            self.core.seen_threads.clear();
        }
        let mut interpreter_walk = std::mem::take(&mut self.core.interpreter_walk);
        interpreter_walk.reset();
        let result = (|| {
            self.core.seen_interpreters.clear();

            let mut current_interpreter = self.core.interpreter_addr;
            // Only track the seen set when sweeping every interpreter; targeted
            // single-thread profiling visits one and would otherwise prune the rest.
            let full_sweep = self.core.tstate_addr.is_null();

            while let Some(interpreter_addr) =
                interpreter_walk
                    .visit(current_interpreter)
                    .map_err(|source| Error::InvalidPythonStructure {
                        structure: "Python interpreter list",
                        source: Box::new(source),
                    })?
            {
                if full_sweep {
                    self.core.seen_interpreters.insert(interpreter_addr);
                }
                let (next_interp, should_break) =
                    self.capture_single_interpreter(interpreter_addr, options, sink)?;

                if should_break {
                    break;
                }
                current_interpreter = next_interp;
            }

            if full_sweep {
                self.core.caches.prune_tstates(&self.core.seen_interpreters);
            }

            if self.native_enabled() && self.core.include_native_threads {
                self.sample_native_only_threads(options.observe_stop_state, sink)?;
            }

            Ok(())
        })();
        self.core.interpreter_walk = interpreter_walk;

        // A completed deferred stop can belong to a thread omitted from the
        // Python walk. Resume every stop the controller still owns before
        // reporting success. A resume failure turns the sample into an error,
        // then the error cleanup below makes one more best-effort release.
        #[cfg(target_os = "linux")]
        let result = result.and_then(|()| self.release_outstanding_stops());

        if result.is_err() {
            self.core.seen_threads.clear();
            #[cfg(target_os = "linux")]
            self.release_outstanding_stops_after_error();
        }
        result
    }

    fn capture_single_interpreter<F>(
        &mut self,
        interp_addr: InterpreterStateAddr,
        options: CaptureOptions,
        sink: &mut F,
    ) -> Result<(InterpreterStateAddr, bool)>
    where
        F: FnMut(ThreadSampleEvent) -> Result<()>,
    {
        let InterpreterRead {
            state,
            mut thread_snapshot,
            code_object_generation,
        } = self.read_interpreter_for_sample(interp_addr)?;
        self.update_caches_from_interpreter(state, code_object_generation)?;

        let Some(starting_tstate) = starting_tstate(state, self) else {
            self.forget_tstate_for_interpreter(state.address);
            return Ok((state.next, false));
        };
        self.remember_tstate_for_interpreter(state.address, starting_tstate);
        sink(ThreadSampleEvent::BeginInterpreter(state.interpreter_id))?;

        let mut current_tstate = starting_tstate;
        let mut thread_walk = std::mem::take(&mut self.core.thread_walk);
        thread_walk.reset();
        let result = (|| {
            while let Some(tstate_addr) = thread_walk
                .visit(current_tstate)
                .map_err(|error| self.thread_list_error(error))?
            {
                let thread_snapshot =
                    take_matching_thread_snapshot(&mut thread_snapshot, tstate_addr);
                let ThreadUnwindOutcome {
                    python:
                        threads::ThreadUnwindResult {
                            thread_info,
                            traversed_thread_id,
                            next_tstate,
                        },
                    stop_state,
                    observed_uninterruptible,
                    raw_native,
                } = self.unwind_thread_complete(
                    thread_sample_context(state, tstate_addr),
                    thread_snapshot,
                    options,
                )?;

                if let Some(thread_id) = traversed_thread_id {
                    if self.native_enabled() && self.core.include_native_threads {
                        self.core.seen_threads.insert(thread_id);
                    }
                }

                if let Some(thread_info) = thread_info {
                    sink(ThreadSampleEvent::Thread(OwnedThreadSample {
                        interpreter_id: Some(state.interpreter_id),
                        thread_info,
                        observed_uninterruptible,
                        stop_state,
                        raw_native,
                    }))?;
                }

                current_tstate = next_tstate;
                if !self.core.tstate_addr.is_null()
                    || matches!(self.core.thread_selection, ThreadSelection::OnlyActive)
                {
                    // A single-thread walk still validates the next link for a
                    // cycle or limit violation before it stops.
                    thread_walk
                        .visit(current_tstate)
                        .map_err(|error| self.thread_list_error(error))?;
                    break;
                }
            }

            let should_break = !self.core.tstate_addr.is_null();
            Ok((state.next, should_break))
        })();
        self.core.thread_walk = thread_walk;
        result
    }

    fn read_interpreter_for_sample(
        &mut self,
        addr: InterpreterStateAddr,
    ) -> Result<InterpreterRead> {
        let read_spec = RemoteInterpreterStateReadSpec::new(
            &self.core.debug_offsets,
            self.core.runtime,
            self.core.python_config.gc,
        )?;
        let read_size = read_spec.byte_len();

        let mut scratch = std::mem::take(&mut self.core.interpreter_scratch);
        scratch.resize(read_size, 0);
        // Keep early errors in `result` so the scratch buffer is restored below.
        let result = (|| {
            if let Some((predicted_tstate, predicted_frame)) =
                self.interpreter_read_prediction(addr)
            {
                if let Some(read) = self.try_read_interpreter_with_prediction(
                    addr,
                    read_spec,
                    predicted_tstate,
                    predicted_frame,
                    &mut scratch,
                )? {
                    return Ok(read);
                }
            }

            self.core
                .handle
                .read(addr.as_remote(), &mut scratch)
                .with_context(|| {
                    format!(
                        "failed to read interpreter state at 0x{:x}",
                        addr.as_usize()
                    )
                })?;
            let state = read_spec.parse(addr, &scratch)?;
            Ok(InterpreterRead {
                state,
                thread_snapshot: None,
                code_object_generation: None,
            })
        })();
        self.core.interpreter_scratch = scratch;
        result
    }

    fn interpreter_read_prediction(
        &self,
        addr: InterpreterStateAddr,
    ) -> Option<(ThreadStateAddr, Option<FrameAddr>)> {
        // Suspension provides a stable read window and does not need speculative
        // batching. Predictions are for the nonblocking path only.
        if self.needs_thread_suspension() {
            return None;
        }

        let predicted_tstate = self.predicted_tstate_for_interpreter(addr)?;
        let predicted_frame = self.frame_cache()?.predicted_top_frame(predicted_tstate);
        Some((predicted_tstate, predicted_frame))
    }

    fn try_read_interpreter_with_prediction(
        &mut self,
        addr: InterpreterStateAddr,
        read_spec: RemoteInterpreterStateReadSpec,
        predicted_tstate: ThreadStateAddr,
        predicted_frame: Option<FrameAddr>,
        interpreter_buffer: &mut [u8],
    ) -> Result<Option<InterpreterRead>> {
        // Read predicted state in one vectored operation. Any failed speculative
        // batch returns `None`, and the caller performs the normal read.
        let read_size = read_spec.byte_len();
        let thread_state_read = self.core.thread_state_read_spec;
        let thread_read_len = thread_state_read.byte_len();
        let mut thread_buffer = [0u8; SIZEOF_THREAD_STATE];
        let generation_address =
            v312::has_extended_code_object_generation(&self.core.debug_offsets)
                .then(|| v312::code_object_generation_address(addr, &self.core.debug_offsets))
                .transpose()?;
        let mut generation_buffer = [0u8; std::mem::size_of::<u64>()];

        let mut frame_read = None;
        if let Some(frame_addr) = predicted_frame {
            let mut frame_buffer = [0u8; SIZEOF_INTERP_FRAME];
            let read_succeeded = read_frame_then_interp_then_tstate(
                &self.core.handle,
                InterpreterReadBuffers {
                    frame_address: frame_addr,
                    frame_buffer: &mut frame_buffer,
                    interpreter_address: addr.as_remote(),
                    interpreter_buffer: &mut interpreter_buffer[..read_size],
                    thread_state_address: predicted_tstate,
                    thread_state_buffer: &mut thread_buffer[..thread_read_len],
                    generation: generation_address
                        .map(|address| (address, generation_buffer.as_mut_slice())),
                },
            )
            .is_ok();
            if read_succeeded {
                let generation_read_len = generation_address.map_or(0, |_| generation_buffer.len());
                self.core.record_memory_reads(
                    3 + u64::from(generation_address.is_some()),
                    (read_size + thread_read_len + SIZEOF_INTERP_FRAME + generation_read_len)
                        as u64,
                );
                frame_read = Some(FrameReadBuffer::new(frame_addr, frame_buffer));
            }
        }

        if frame_read.is_none() {
            let read_succeeded = if let Some(generation_address) = generation_address {
                let mut reads = [
                    RemoteRead::new(addr.as_remote(), &mut interpreter_buffer[..read_size]),
                    RemoteRead::new(
                        predicted_tstate.as_remote(),
                        &mut thread_buffer[..thread_read_len],
                    ),
                    RemoteRead::new(generation_address, &mut generation_buffer),
                ];
                self.core.handle.read_vectored(&mut reads).is_ok()
            } else {
                let mut reads = [
                    RemoteRead::new(addr.as_remote(), &mut interpreter_buffer[..read_size]),
                    RemoteRead::new(
                        predicted_tstate.as_remote(),
                        &mut thread_buffer[..thread_read_len],
                    ),
                ];
                self.core.handle.read_vectored(&mut reads).is_ok()
            };
            if !read_succeeded {
                return Ok(None);
            }

            let generation_read_len = generation_address.map_or(0, |_| generation_buffer.len());
            self.core.record_memory_reads(
                2 + u64::from(generation_address.is_some()),
                (read_size + thread_read_len + generation_read_len) as u64,
            );
        }

        let thread_snapshot = ThreadStateSnapshot::from_buffers(
            predicted_tstate,
            thread_buffer,
            thread_state_read,
            frame_read,
            &self.core.debug_offsets,
        )?;
        let state = read_spec.parse(addr, interpreter_buffer)?;
        Ok(Some(InterpreterRead {
            state,
            thread_snapshot: Some(thread_snapshot),
            code_object_generation: generation_address
                .map(|_| u64::from_ne_bytes(generation_buffer)),
        }))
    }

    /// Update code object and TLBC caches based on available generation counters.
    fn update_caches_from_interpreter(
        &mut self,
        state: RemoteInterpreterState,
        prefetched_code_object_generation: Option<u64>,
    ) -> Result<()> {
        let code_object_generation =
            if v312::has_extended_code_object_generation(&self.core.debug_offsets) {
                let generation = if let Some(generation) = prefetched_code_object_generation {
                    generation
                } else {
                    let generation = v312::read_code_object_generation(
                        &self.core.handle,
                        state.address,
                        &self.core.debug_offsets,
                    )?;
                    self.core
                        .record_memory_reads(1, std::mem::size_of::<u64>() as u64);
                    generation
                };
                Some(generation)
            } else {
                state.code_object_generation
            };

        if let Some(code_gen) = code_object_generation {
            self.core.caches.check_code_object_generation(code_gen);
        }

        if let Some(tlbc_gen) = state.tlbc_generation {
            self.core.caches.check_tlbc_generation(tlbc_gen);
        }

        Ok(())
    }
}
