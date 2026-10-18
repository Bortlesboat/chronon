//! Process-specific unwinder implementation.
//!
//! This module contains the implementation of `RemoteUnwinder` for the `Process` type,
//! providing methods like `init()` and `get_stack_trace()`.

pub(crate) mod interpreter_threads;
#[cfg(target_os = "linux")]
pub(super) mod quiet;
mod sampling_backend;

use std::time::Instant;

#[cfg(target_os = "macos")]
use super::remote::MacThreadSnapshot;
use super::remote::{Initialized, RemoteUnwinder, RemoteUnwinderState, Uninitialized};
#[cfg(test)]
use crate::native::NativeFramehopErrorKind;
use crate::python::stack::prefetch::{
    read_frame_then_interp_then_tstate, FrameReadBuffer, InterpreterReadBuffers,
    ThreadStateSnapshot,
};
use crate::python::stack::threads;
#[cfg(test)]
use crate::stats::sample_error_for_framehop;
use crate::stats::SampleErrorKind;
use crate::ThreadSelection;
use crate::{
    DumpInterpreterResult, DumpThreadResult, Error, ErrorContext, InterpreterResult, ProcessMemory,
    Result, ThreadInfo, ThreadSample,
};
use chronon_native_engine::capture_contract::{CapturedState, ThreadCapture};
#[cfg(test)]
use chronon_process::FrameList;
use chronon_process::NativeThreadId;
use chronon_process::{Process, RemoteRead};
use chronon_python_engine::constants::{SIZEOF_INTERP_FRAME, SIZEOF_THREAD_STATE};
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
    Core(chronon_native_engine::capture_contract::CapturedState),
}

#[cfg(test)]
#[path = "process_impl_tests.rs"]
mod tests;

#[cfg(not(target_os = "macos"))]
struct OsThread {
    id: NativeThreadId,
}

/// State captured while a thread is stopped or remains asleep during a read.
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

#[derive(Default)]
/// A sampling stop or an observation that must be validated after reading.
enum SamplingThreadStop {
    /// No stop was acquired. Core files and nonblocking read paths use this.
    #[default]
    Unavailable,
    /// A Linux interrupt was sent, but its stop event has not arrived.
    #[cfg(target_os = "linux")]
    Pending(u64),
    /// The controller owns a completed stop token.
    Stopped(chronon_suspend::ThreadStopped),
    /// A sleeping Python thread, checked again after reading its stack.
    #[cfg(target_os = "linux")]
    Quiet(quiet::QuietRead),
}

/// Options for one stack capture.
///
/// Defaults disable locals, Python reads during pending stops, and extra
/// scheduler-state reads.
#[derive(Clone, Copy, Default)]
struct CaptureOptions {
    /// Include every interpreter in this capture, regardless of profiling scope.
    subinterpreters: bool,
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
    fn frame_walk(self, stop: &mut SamplingThreadStop) -> threads::FrameWalk<'_> {
        if matches!(self, Self::Skip) && matches!(stop.state(), crate::ThreadStopState::Pending(_))
        {
            return threads::FrameWalk::Skip;
        }
        #[cfg(target_os = "linux")]
        if let SamplingThreadStop::Quiet(read) = stop {
            return threads::FrameWalk::Uncached {
                thread_id: read.tid,
                saved_stack: Some(&mut read.stack),
            };
        }
        threads::FrameWalk::Cached
    }
}

impl SamplingThreadStop {
    fn stopped(&self) -> Option<chronon_suspend::ThreadStopped> {
        match self {
            Self::Stopped(stopped) => Some(*stopped),
            Self::Unavailable => None,
            #[cfg(target_os = "linux")]
            Self::Pending(_) | Self::Quiet(_) => None,
        }
    }

    fn state(&self) -> crate::ThreadStopState {
        match self {
            Self::Unavailable => crate::ThreadStopState::None,
            #[cfg(target_os = "linux")]
            Self::Quiet(_) => crate::ThreadStopState::None,
            #[cfg(target_os = "linux")]
            Self::Pending(stop_id) => crate::ThreadStopState::Pending(*stop_id),
            Self::Stopped(stopped) => crate::ThreadStopState::Completed(stopped.stop_id()),
        }
    }
}

fn starting_tstate<P: ProcessMemory>(
    state: RemoteInterpreterState,
    unwinder_state: &RemoteUnwinderState<P>,
) -> Option<ThreadStateAddr> {
    if matches!(unwinder_state.thread_selection, ThreadSelection::OnlyActive)
        && !unwinder_state.runtime.is_free_threaded()
    {
        state.gil_locked.then_some(state.gil_holder)
    } else if unwinder_state.tstate_addr.is_null() {
        Some(state.threads_head)
    } else {
        Some(unwinder_state.tstate_addr)
    }
}

fn thread_sample_context(
    state: RemoteInterpreterState,
    tstate_addr: ThreadStateAddr,
) -> threads::ThreadSampleContext {
    threads::ThreadSampleContext {
        filter_thread: true,
        track_entry_frames: false,
        tstate_addr,
        gil_holder_tstate: state.gil_holder,
        gc_frame: state.gc_frame,
        gc_collecting: state.gc_collecting,
        interp_addr: state.address,
        interp_id: state.interpreter_id,
    }
}

/// Interpreter state and speculative data captured in one sampling read.
struct InterpreterRead {
    state: RemoteInterpreterState,
    thread_snapshot: Option<ThreadStateSnapshot>,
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
            matches!(self.state.handle, Process::CoreFile(_))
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
        if self.state.debug_offsets.cookie != *chronon_python_engine::offsets::PY_DEBUG_COOKIE {
            return Err(Error::InvalidDebugOffsetsCookie);
        }

        self.state.thread_selection = selection;

        let all_threads = selection != ThreadSelection::MainThread;
        let runtime_start_address = self.state.runtime_start_address;
        let (interpreter_addr, tstate_addr) = threads::populate_initial_state_data(
            all_threads,
            &mut self.state,
            runtime_start_address,
        )?;
        self.state.interpreter_addr = interpreter_addr;
        self.state.tstate_addr = tstate_addr;

        if self.is_core_file() {
            // Core-file targets have no writable thread state for
            // `last_profiled_frame` bookmarks.
            self.state.caches.disable_frame_cache();
        }

        if self.state.frame_cache_offsets().is_some() {
            let first = if self.state.python_config.subinterpreters {
                chronon_python_engine::read_interpreters_head(
                    &self.state.handle,
                    runtime_start_address,
                    &self.state.debug_offsets,
                )?
            } else {
                self.state.interpreter_addr
            };
            chronon_python_engine::clear_last_profiled_frames(
                &self.state.handle,
                first,
                &self.state.debug_offsets,
            )?;
        }

        // Initialize process controller for blocking mode or native unwinding.
        // Core files never use a live controller.
        let needs_controller = self.state.profiling_config.blocking || self.native_enabled();

        #[cfg(target_os = "linux")]
        if needs_controller && !self.is_core_file() && self.process_controller_mut().is_none() {
            let pid = self.state.handle.pid();
            let process = match &self.state.handle {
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
            let pid = self.state.handle.pid();
            let task = self.state.handle.task();
            self.init_process_controller(pid.as_raw(), task)
                .with_context(|| {
                    format!("failed to initialize process controller for pid {pid}")
                })?;
        }

        #[cfg(target_os = "linux")]
        if matches!(&self.state.handle, Process::Linux(_)) {
            let status = std::fs::read(format!("/proc/{}/status", self.state.handle.pid()))?;
            self.state.namespace_tids =
                super::remote::namespace_thread_ids(&status).map(|_| Default::default());
            // Create thread-lifetime handles before the sampling clock starts.
            // A changing target can make this best-effort preparation fail;
            // the first capture will resolve any remaining mappings normally.
            if self.state.namespace_tids.is_some() {
                if let Err(error) = self.cache_namespace_thread_ids() {
                    tracing::debug!(%error, "Namespace thread preparation deferred to capture");
                }
            }
        }

        // Convert to Initialized state using the helper in remote.rs
        Ok(self.into_initialized())
    }

    #[cfg(target_os = "linux")]
    fn cache_namespace_thread_ids(&mut self) -> Result<()> {
        let read_spec = RemoteInterpreterStateReadSpec::new(
            &self.state.debug_offsets,
            self.state.runtime,
            false,
        )?;
        let mut interpreters = chronon_python_engine::InterpreterStateWalk::default();
        let mut next_interpreter = self.state.interpreter_addr;
        while let Some(address) = interpreters.visit(next_interpreter).map_err(|error| {
            Error::InvalidData(format!("corrupted CPython interpreter list: {error}"))
        })? {
            let interpreter = read_spec.read(&self.state.handle, address)?;
            next_interpreter = interpreter.next;
            let mut threads = chronon_python_engine::ThreadStateWalk::default();
            let mut next_thread = starting_tstate(interpreter, &self.state)
                .unwrap_or(chronon_python_engine::ThreadStateAddr::NULL);
            while let Some(thread_address) = threads.visit(next_thread).map_err(|error| {
                Error::InvalidData(format!("corrupted CPython thread list: {error}"))
            })? {
                let thread = chronon_python_engine::RemoteThreadState::read(
                    &self.state.handle,
                    thread_address,
                    &self.state.debug_offsets,
                )?;
                next_thread = thread.next()?;
                if thread.interp()? == address {
                    self.state.native_thread_id(&thread)?;
                }
                if !self.state.tstate_addr.is_null()
                    || (matches!(self.state.thread_selection, ThreadSelection::OnlyActive)
                        && !self.state.runtime.is_free_threaded())
                {
                    break;
                }
            }
            if !self.state.python_config.subinterpreters {
                break;
            }
        }
        Ok(())
    }
}

/// Core sampling methods only available on Initialized unwinders.
///
/// These methods require the unwinder to have been initialized via `init()`,
/// which is enforced at compile time through the `Initialized` typestate.
impl<C: ThreadCapture> RemoteUnwinder<Process, C, Initialized> {
    fn drain_controller_and_confirm_exit_hint(&mut self) -> bool {
        let Some(controller) = self.state.process_controller.as_mut() else {
            return false;
        };
        chronon_suspend::drain_and_confirm_exit(
            controller,
            &mut self.state.process_exit_watcher,
            self.state.handle.pid().as_raw(),
        )
    }

    #[cfg(target_os = "macos")]
    fn refresh_mach_threads(&mut self) {
        self.state.mac_threads.clear();
        let Some(controller) = self.state.process_controller.as_ref() else {
            return;
        };
        let Ok(thread_ports) = controller.enumerate_threads() else {
            return;
        };
        for port in thread_ports {
            if let Ok(info) = crate::native::get_thread_identifier(port) {
                self.state.mac_threads.push(MacThreadSnapshot {
                    port,
                    id: info.thread_id,
                    libproc_handle: info.thread_handle,
                });
            }
        }
        let mut active = self
            .state
            .mac_threads
            .iter()
            .map(|thread| (thread.port, thread.id));
        self.native_capture.retain_threads(&mut active);
    }

    /// Detach the process controller and return a root exit status it consumed.
    pub fn detach_and_take_root_process_exit(
        &mut self,
    ) -> Result<Option<chronon_suspend::ProcessExit>> {
        let Some(controller) = self.state.process_controller.as_mut() else {
            return Ok(None);
        };
        Ok(controller.detach_and_take_root_process_exit()?)
    }

    /// Detach the process controller while preserving any observed root exit.
    #[cfg(target_os = "linux")]
    pub fn detach(&mut self) -> Result<()> {
        if let Some(controller) = self.state.process_controller.as_mut() {
            controller.detach()?;
        }
        Ok(())
    }

    /// Nonblockingly resume stops already requested by this unwinder.
    #[cfg(target_os = "linux")]
    pub fn release_outstanding_stops(&mut self) -> Result<()> {
        if let Some(controller) = self.state.process_controller.as_mut() {
            controller.release_outstanding_stops()?;
        }
        Ok(())
    }

    /// Drain every tracked TID and resume any stop owned by this unwinder.
    #[cfg(target_os = "linux")]
    pub fn drain_and_release_outstanding_stops(&mut self) -> Result<()> {
        if let Some(controller) = self.state.process_controller.as_mut() {
            controller.drain_and_release_outstanding_stops()?;
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn release_outstanding_stops_after_error(&mut self) {
        if let Some(controller) = self.state.process_controller.as_mut() {
            controller.release_outstanding_stops_after_error();
        }
    }

    /// Collect stack traces from all Python threads.
    ///
    /// # Errors
    /// Returns an error if reading interpreter or thread state from remote memory fails.
    pub fn get_stack_trace(&mut self) -> Result<Vec<InterpreterResult>> {
        self.collect_stack_trace(
            CaptureOptions {
                subinterpreters: self.state.python_config.subinterpreters,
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

    /// Collect thread stacks and stop issues across all interpreters for one dump attempt.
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
                subinterpreters: true,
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
        let mut interpreter_ids = Vec::new();
        let subinterpreters = options.subinterpreters;
        self.capture_threads(options, &mut |event| {
            match event {
                ThreadSampleEvent::BeginInterpreter(interpreter_id) => {
                    if subinterpreters {
                        interpreter_ids.push(interpreter_id);
                    }
                    results.push(new_interpreter(interpreter_id));
                }
                ThreadSampleEvent::Thread(sample) => match sample.interpreter_id {
                    None => {
                        if results.is_empty() {
                            if subinterpreters {
                                interpreter_ids.push(NATIVE_ONLY_INTERPRETER_ID);
                            }
                            results.push(new_interpreter(NATIVE_ONLY_INTERPRETER_ID));
                        }
                        push_thread(&mut results[0], sample);
                    }
                    Some(interpreter_id) => {
                        let result = if subinterpreters {
                            interpreter_ids
                                .iter()
                                .position(|id| *id == interpreter_id)
                                .and_then(|index| results.get_mut(index))
                        } else {
                            results.first_mut()
                        }
                        .ok_or_else(|| {
                            Error::InvalidData(
                                "thread sample arrived before its interpreter event".into(),
                            )
                        })?;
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
        if self.state.collect_stats {
            self.state.stats.total_samples += 1;
        }

        if self.drain_controller_and_confirm_exit_hint() {
            let pid = self.state.handle.pid();
            return Err(chronon_process::Error::ProcessNotFound { pid: pid.as_raw() }.into());
        }

        #[cfg(target_os = "macos")]
        self.refresh_mach_threads();

        chronon_process::debug_log!(
            "Interpreter address",
            "interpreter_addr = 0x{:x}",
            self.state.interpreter_addr.as_usize()
        );

        #[cfg(target_os = "linux")]
        if let Err(error) = self.maybe_refresh_native_modules() {
            self.release_outstanding_stops_after_error();
            return Err(error);
        }
        #[cfg(target_os = "macos")]
        self.maybe_refresh_native_modules()?;
        self.state.locals_budget =
            chronon_python_engine::CaptureBudget::new(match self.state.python_config.locals {
                Some(chronon_python_engine::LocalRenderMode::Verbose) => {
                    chronon_python_engine::CaptureLimits::VERBOSE_DUMP
                }
                Some(_) => chronon_python_engine::CaptureLimits::NORMAL_DUMP,
                None => chronon_python_engine::CaptureLimits::ZERO,
            });
        self.state.caches.begin_sample();
        self.state.seen_threads.clear();
        let result = (|| {
            #[cfg(target_os = "linux")]
            self.state.refresh_namespace_thread_ids();
            if options.subinterpreters {
                self.capture_all_interpreters(options, sink)?;
            } else if !self.state.interpreter_addr.is_null() {
                // Init resolves ID zero. CPython keeps the main interpreter in
                // static runtime storage, even when subinterpreters come and go.
                let mut read = self.read_interpreter_for_sample(self.state.interpreter_addr)?;
                if read.state.interpreter_id != 0 {
                    return Err(Error::InvalidData(
                        "main interpreter changed identity during sampling".into(),
                    ));
                }
                if read.state.threads_head.is_null() {
                    // Finalization clears the thread list before unlinking the
                    // interpreter. Do not follow a cached main-thread address.
                    self.state.seen_interpreters.clear();
                    self.state
                        .caches
                        .prune_interpreters(&self.state.seen_interpreters);
                } else {
                    self.capture_single_interpreter(&mut read, options, sink)?;
                }
            }

            if self.native_enabled() && self.state.include_native_threads {
                self.sample_native_only_threads(options.observe_stop_state, sink)?;
            }

            Ok(())
        })();
        // A completed deferred stop can belong to a thread omitted from the
        // Python walk. Resume every stop the controller still owns before
        // reporting success. A resume failure turns the sample into an error,
        // then the error cleanup below makes one more best-effort release.
        #[cfg(target_os = "linux")]
        let result = result.and_then(|()| self.release_outstanding_stops());

        if result.is_err() {
            self.state.seen_threads.clear();
            #[cfg(target_os = "linux")]
            self.release_outstanding_stops_after_error();
        }
        result
    }

    // Borrow the prefetched snapshot so this handoff does not copy its thread-state buffer.
    #[inline(always)]
    fn capture_single_interpreter<F>(
        &mut self,
        read: &mut InterpreterRead,
        options: CaptureOptions,
        sink: &mut F,
    ) -> Result<()>
    where
        F: FnMut(ThreadSampleEvent) -> Result<()>,
    {
        let state = read.state;
        let thread_snapshot = &mut read.thread_snapshot;
        self.update_caches_from_interpreter(state);

        let Some(starting_tstate) = starting_tstate(state, &self.state) else {
            self.forget_tstate_for_interpreter(state.address);
            return Ok(());
        };
        self.remember_tstate_for_interpreter(state.address, starting_tstate);
        sink(ThreadSampleEvent::BeginInterpreter(state.interpreter_id))?;

        let mut current_tstate = starting_tstate;
        let mut thread_walk = std::mem::take(&mut self.state.thread_walk);
        thread_walk.reset();
        let result = (|| {
            loop {
                let tstate_addr = match thread_walk.visit(current_tstate) {
                    Ok(Some(addr)) => addr,
                    Ok(None) => break,
                    Err(chronon_python_engine::LinkedListWalkError::Cycle { .. })
                        if self.state.tstate_addr.is_null() =>
                    {
                        self.state
                            .record_sample_error(SampleErrorKind::ThreadListCycle);
                        break;
                    }
                    Err(error) => return Err(self.thread_list_error(error)),
                };
                let thread_snapshot = take_matching_thread_snapshot(thread_snapshot, tstate_addr);
                let ThreadUnwindOutcome {
                    python:
                        threads::ThreadUnwindResult {
                            thread_info,
                            traversed_thread_id,
                            next_tstate,
                            ..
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
                    if self.native_enabled() && self.state.include_native_threads {
                        self.state.seen_threads.insert(thread_id);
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
                if !self.state.tstate_addr.is_null()
                    || (matches!(self.state.thread_selection, ThreadSelection::OnlyActive)
                        && !self.state.runtime.is_free_threaded())
                {
                    // A single-thread walk still validates the next link for a
                    // cycle or limit violation before it stops.
                    thread_walk
                        .visit(current_tstate)
                        .map_err(|error| self.thread_list_error(error))?;
                    break;
                }
            }

            Ok(())
        })();
        self.state.thread_walk = thread_walk;
        result
    }

    // Forcing this reader inline introduces extra moves of the large snapshot.
    fn read_interpreter_for_sample(
        &mut self,
        addr: InterpreterStateAddr,
    ) -> Result<InterpreterRead> {
        let read_spec = RemoteInterpreterStateReadSpec::new(
            &self.state.debug_offsets,
            self.state.runtime,
            self.state.python_config.gc,
        )?;
        let read_size = read_spec.byte_len();

        let mut scratch = std::mem::take(&mut self.state.interpreter_scratch);
        scratch.resize(read_size, 0);
        // Keep early errors in `result` so the scratch buffer is restored below.
        let result: Result<InterpreterRead> = (|| {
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

            self.state
                .handle
                .read(addr.as_remote(), &mut scratch)
                .with_context(|| {
                    format!(
                        "failed to read interpreter state at 0x{:x}",
                        addr.as_usize()
                    )
                })?;
            let state = read_spec.parse_with_gil(&self.state.handle, addr, &scratch)?;
            Ok(InterpreterRead {
                state,
                thread_snapshot: None,
            })
        })();
        self.state.interpreter_scratch = scratch;
        let mut read = result?;
        // A counter outside the prefix that the speculative batch did not
        // fetch needs its own read.
        if read.state.code_object_generation.is_none() {
            if let Some(generation) =
                read_spec.read_extended_code_object_generation(&self.state.handle, addr)?
            {
                self.state
                    .record_memory_reads(1, std::mem::size_of::<u64>() as u64);
                read.state.code_object_generation = Some(generation);
            }
        }
        Ok(read)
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
        let predicted_frame = self
            .state
            .caches
            .frame_cache()?
            .predicted_top_frame(predicted_tstate);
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
        let thread_state_read = self.state.thread_state_read_spec;
        let thread_read_len = thread_state_read.byte_len();
        let mut thread_buffer = [0u8; SIZEOF_THREAD_STATE];
        let generation_address = read_spec.extended_code_object_generation_address(addr)?;
        let mut generation_buffer = [0u8; std::mem::size_of::<u64>()];

        let mut frame_read = None;
        if let Some(frame_addr) = predicted_frame {
            let mut frame_buffer = [0u8; SIZEOF_INTERP_FRAME];
            let read_succeeded = read_frame_then_interp_then_tstate(
                &self.state.handle,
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
                self.state.record_memory_reads(
                    3 + u64::from(generation_address.is_some()),
                    (read_size + thread_read_len + SIZEOF_INTERP_FRAME + generation_read_len)
                        as u64,
                );
                frame_read = Some(FrameReadBuffer::new(frame_addr, frame_buffer));
            }
        }

        if frame_read.is_none() {
            let mut reads = [
                RemoteRead::new(addr.as_remote(), &mut interpreter_buffer[..read_size]),
                RemoteRead::new(
                    predicted_tstate.as_remote(),
                    &mut thread_buffer[..thread_read_len],
                ),
                // Issued only when the runtime has a counter outside the prefix.
                RemoteRead::new(
                    generation_address.unwrap_or(addr.as_remote()),
                    &mut generation_buffer,
                ),
            ];
            let read_count = reads.len() - usize::from(generation_address.is_none());
            if self
                .state
                .handle
                .read_vectored(&mut reads[..read_count])
                .is_err()
            {
                return Ok(None);
            }

            let generation_read_len = generation_address.map_or(0, |_| generation_buffer.len());
            self.state.record_memory_reads(
                2 + u64::from(generation_address.is_some()),
                (read_size + thread_read_len + generation_read_len) as u64,
            );
        }

        let thread_snapshot = ThreadStateSnapshot::from_buffers(
            predicted_tstate,
            thread_buffer,
            thread_state_read,
            frame_read,
            &self.state.debug_offsets,
        )?;
        let mut state = read_spec.parse_with_gil(&self.state.handle, addr, interpreter_buffer)?;
        if generation_address.is_some() {
            state.code_object_generation = Some(u64::from_ne_bytes(generation_buffer));
        }
        Ok(Some(InterpreterRead {
            state,
            thread_snapshot: Some(thread_snapshot),
        }))
    }

    /// Update code object and TLBC caches based on available generation counters.
    fn update_caches_from_interpreter(&mut self, state: RemoteInterpreterState) {
        self.state
            .caches
            .select_interpreter(state.address, state.interpreter_id);
        if let Some(code_gen) = state.code_object_generation {
            self.state.caches.check_code_object_generation(code_gen);
        }

        if let Some(tlbc_gen) = state.tlbc_generation {
            self.state.caches.check_tlbc_generation(tlbc_gen);
        }
    }
}
