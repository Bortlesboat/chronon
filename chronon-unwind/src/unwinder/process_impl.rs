//! Process-specific unwinder implementation.
//!
//! This module contains the implementation of `RemoteUnwinder` for the `Process` type,
//! providing methods like `init()` and `get_stack_trace()`.

use std::time::Instant;

#[cfg(target_os = "macos")]
use super::remote::MacThreadSnapshot;
use super::remote::{Initialized, RemoteUnwinder, Uninitialized};
use crate::native::{NativeFramehopErrorKind, NativeUnwindStopReason};
use crate::python::stack::prefetch::{FrameReadBuffer, ThreadStateSnapshot};
use crate::python::stack::threads;
use crate::stats::SampleErrorKind;
use crate::types::frame::FrameList;
use crate::{InterpreterResult, ProcessMemory, ThreadInfo, ThreadSample};
use crate::{ProfilingMode, ThreadSelection};
use chronon_process::capture::{CapturedState, CapturedThreadIdentity, ThreadCapture};
use chronon_process::state::CpuState;
use chronon_process::{
    Error, ErrorContext, MergeAlignmentCause, NativeThreadId, Process, RemoteRead, Result,
};
use chronon_python_engine::constants::{SIZEOF_INTERP_FRAME, SIZEOF_THREAD_STATE};
use chronon_python_engine::offsets::v312;
use chronon_python_engine::{
    FrameAddr, InterpreterStateAddr, LinkedListWalkError, RemoteInterpreterState,
    RemoteInterpreterStateReadSpec, ThreadStateAddr,
};

type NativeUnwindResult = std::result::Result<crate::native::NativeStack, Error>;

enum CapturedNativeState {
    Live(CapturedState),
    #[cfg(target_os = "macos")]
    RawUnwind(NativeUnwindResult),
    #[cfg(target_os = "linux")]
    Core(chronon_process::capture::CapturedState),
}

#[cfg(target_os = "linux")]
impl CapturedNativeState {
    fn syscall(&self) -> chronon_process::syscall::SyscallCapture {
        match self {
            Self::Live(state) | Self::Core(state) => state.syscall,
        }
    }
}

#[cfg(not(target_os = "macos"))]
struct OsThread {
    id: NativeThreadId,
}

/// State captured while a thread is stopped for unwinding.
#[derive(Default)]
struct StoppedThreadState {
    thread_id: Option<NativeThreadId>,
    stop: SamplingThreadStop,
    native_state: Option<CapturedNativeState>,
    stopped_at: Option<Instant>,
    #[cfg(target_os = "linux")]
    pre_stop: chronon_process::syscall::PreStopObservation,
    #[cfg(target_os = "linux")]
    pre_stop_syscall: chronon_process::syscall::SyscallCapture,
    #[cfg(target_os = "linux")]
    pre_stop_syscall_description: Option<Box<str>>,
}

#[derive(Clone, Copy, Default)]
enum SamplingThreadStop {
    #[default]
    Unavailable,
    #[cfg(target_os = "linux")]
    Pending(u64),
    Stopped(chronon_suspend::ThreadStopped),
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

/// Result of attempting to merge native and Python stacks.
enum NativeMergeResult {
    /// Successfully merged into a hybrid stack.
    Hybrid(Vec<crate::native::HybridFrame>),
    /// Merge failed or no native unwinder available - original Python frames returned.
    PythonOnly(Vec<crate::types::frame::FrameInfo>),
    /// Native/Python stack merge alignment failed — original Python frames returned.
    MergeFailed(Vec<crate::types::frame::FrameInfo>, MergeAlignmentCause),
}

enum ProcessedNativeUnwind {
    Stack(crate::native::NativeStack),
    FatalTruncation,
    ReadError,
}

use crate::time_phase;

#[inline]
fn sample_error_for_framehop(kind: NativeFramehopErrorKind) -> SampleErrorKind {
    match kind {
        NativeFramehopErrorKind::CouldNotReadStack => SampleErrorKind::NativeStackTruncated,
        NativeFramehopErrorKind::DidNotAdvance => SampleErrorKind::NativeFramehopDidNotAdvance,
        NativeFramehopErrorKind::ReturnAddressIsNull => {
            SampleErrorKind::NativeFramehopReturnAddressNull
        }
        NativeFramehopErrorKind::FramepointerUnwindingMovedBackwards => {
            SampleErrorKind::NativeFramehopMovedBackwards
        }
        NativeFramehopErrorKind::IntegerOverflow => SampleErrorKind::NativeFramehopIntegerOverflow,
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

#[inline]
fn is_fatal_native_truncation(kind: Option<NativeFramehopErrorKind>) -> bool {
    matches!(kind, Some(NativeFramehopErrorKind::CouldNotReadStack))
}

#[inline]
fn merge_alignment_failure_cause(kind: Option<NativeFramehopErrorKind>) -> MergeAlignmentCause {
    kind.map_or(
        MergeAlignmentCause::NativeStackPreparationFailed,
        MergeAlignmentCause::NativeFramehop,
    )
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

struct InterpreterRead {
    state: RemoteInterpreterState,
    buffer: Vec<u8>,
    thread_snapshot: Option<ThreadStateSnapshot>,
}

struct OwnedThreadSample {
    interpreter_id: Option<i64>,
    thread_info: ThreadInfo,
    stop_state: crate::ThreadStopState,
}

// Keeping thread samples inline avoids a heap allocation on every sampled thread.
#[allow(clippy::large_enum_variant)]
enum ThreadSampleEvent {
    BeginInterpreter(i64),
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
            syscall: self.thread_info.syscall,
            #[cfg(target_os = "linux")]
            syscall_description: self.thread_info.syscall_description.as_deref(),
        }
    }
}

fn emit_nonempty_thread_sample<F>(sample: &OwnedThreadSample, callback: &mut F) -> Result<()>
where
    F: FnMut(ThreadSample<'_>) -> Result<()>,
{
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

        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }
}

impl<C: ThreadCapture> RemoteUnwinder<Process, C, Uninitialized> {
    fn confirm_exit_during_init(&mut self) -> bool {
        let pid = self.core.handle.pid().as_raw();
        match chronon_process::state::confirm_exit_immediate(
            &mut self.core.process_exit_watcher,
            chronon_process::Pid::from_raw(pid),
        ) {
            Ok(Some(source)) => {
                tracing::debug!(pid, source, "target exit confirmed during initialization");
                true
            }
            Ok(None) => false,
            Err(error) => {
                tracing::debug!(pid, error = %error, "process exit confirmation failed");
                false
            }
        }
    }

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
            // Core files are immutable, so the frame cache cannot safely write
            // `last_profiled_frame` markers back into thread state.
            self.disable_frame_cache();
        }

        if self.is_frame_cache_enabled() {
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
            self.init_process_exit_watcher(pid.as_raw());
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            self.init_r_debug_reader(pid.as_raw(), process);
        }

        #[cfg(target_os = "macos")]
        if needs_controller && self.process_controller_mut().is_none() {
            let pid = self.core.handle.pid();
            self.init_process_exit_watcher(pid.as_raw());
        }

        if let Err(error) = self.prepare_native_unwinder() {
            if self.confirm_exit_during_init() {
                let pid = self.core.handle.pid().as_raw();
                tracing::debug!(
                    pid,
                    error = %error,
                    "target exited during native metadata preparation"
                );
                return Err(Error::ProcessNotFound { pid });
            }
            return Err(error);
        }

        #[cfg(target_os = "linux")]
        if needs_controller && !self.is_core_file() && self.process_controller_mut().is_none() {
            let pid = self.core.handle.pid();
            self.init_process_controller(pid.as_raw())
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
        controller.detach_and_take_root_process_exit()
    }

    /// Nonblockingly resume stops already requested by this unwinder.
    #[cfg(target_os = "linux")]
    pub fn release_outstanding_stops(&mut self) -> Result<()> {
        self.core.process_controller.as_mut().map_or(
            Ok(()),
            chronon_suspend::ProcessController::release_outstanding_stops,
        )
    }

    #[cfg(target_os = "linux")]
    fn release_outstanding_stops_after_error(&mut self) {
        if let Err(error) = self.release_outstanding_stops() {
            tracing::warn!(
                target: "chronon::ptrace::thread",
                %error,
                "failed to release a completed sampling stop after an unwind error"
            );
        }
    }

    /// Collect stack traces from all Python threads.
    ///
    /// # Errors
    /// Returns an error if reading interpreter or thread state from remote memory fails.
    pub fn get_stack_trace(&mut self) -> Result<Vec<InterpreterResult>> {
        let mut results = Vec::new();
        self.sample_threads(true, &mut |event| {
            match event {
                ThreadSampleEvent::BeginInterpreter(interpreter_id) => {
                    results.push(InterpreterResult {
                        interpreter_id,
                        threads: Vec::new(),
                    });
                }
                ThreadSampleEvent::Thread(sample) => match sample.interpreter_id {
                    None => {
                        if results.is_empty() {
                            results.push(InterpreterResult {
                                interpreter_id: NATIVE_ONLY_INTERPRETER_ID,
                                threads: Vec::new(),
                            });
                        }
                        results[0].threads.push(sample.thread_info);
                    }
                    Some(interpreter_id) => {
                        let result = results.last_mut().ok_or_else(|| {
                            Error::InvalidData(
                                "thread sample arrived before its interpreter event".to_string(),
                            )
                        })?;
                        debug_assert_eq!(result.interpreter_id, interpreter_id);
                        result.threads.push(sample.thread_info);
                    }
                },
            }
            Ok(())
        })?;
        Ok(results)
    }

    /// Run one sampling traversal and transfer each owned thread to `sink`.
    /// Interpreter boundaries are emitted separately so the collected adapter can
    /// retain interpreters whose threads were all filtered out.
    fn sample_threads<F>(&mut self, collect_locals: bool, sink: &mut F) -> Result<()>
    where
        F: FnMut(ThreadSampleEvent) -> Result<()>,
    {
        if self.core.collect_stats {
            self.core.stats.total_samples += 1;
        }

        if self.drain_controller_and_confirm_exit_hint() {
            let pid = self.core.handle.pid();
            return Err(Error::ProcessNotFound { pid: pid.as_raw() });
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
        #[cfg(not(target_os = "linux"))]
        self.maybe_refresh_native_modules()?;
        self.core
            .caches
            .begin_sample(self.native_enabled() && self.core.include_native_threads);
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
                    self.sample_single_interpreter(interpreter_addr, collect_locals, sink)?;

                if should_break {
                    break;
                }
                current_interpreter = next_interp;
            }

            if full_sweep {
                self.core.caches.prune_tstates(&self.core.seen_interpreters);
            }

            if self.native_enabled() && self.core.include_native_threads {
                self.sample_native_only_threads(&mut |thread_info, stop_state| {
                    sink(ThreadSampleEvent::Thread(OwnedThreadSample {
                        interpreter_id: None,
                        thread_info,
                        stop_state,
                    }))
                })?;
            }

            Ok(())
        })();
        self.core.interpreter_walk = interpreter_walk;

        if result.is_ok() {
            self.core.caches.finish_sample();
        } else {
            self.core.caches.cancel_sample();
            #[cfg(target_os = "linux")]
            self.release_outstanding_stops_after_error();
        }
        result
    }

    fn sample_single_interpreter<F>(
        &mut self,
        interp_addr: InterpreterStateAddr,
        collect_locals: bool,
        sink: &mut F,
    ) -> Result<(InterpreterStateAddr, bool)>
    where
        F: FnMut(ThreadSampleEvent) -> Result<()>,
    {
        let InterpreterRead {
            state,
            buffer,
            mut thread_snapshot,
        } = self.read_interpreter_for_sample(interp_addr)?;
        // Buffer no longer needed; return it to the reusable scratch slot.
        self.core.interpreter_scratch = buffer;
        self.update_caches_from_interpreter(state)?;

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
                let threads::ThreadUnwindResult {
                    thread_info,
                    traversed_thread_id,
                    next_tstate,
                    stop_state,
                } = self.unwind_thread_complete(
                    thread_sample_context(state, tstate_addr),
                    thread_snapshot,
                    collect_locals,
                )?;

                if let Some(thread_id) = traversed_thread_id {
                    self.core.caches.observe_thread(thread_id);
                }

                if let Some(thread_info) = thread_info {
                    sink(ThreadSampleEvent::Thread(OwnedThreadSample {
                        interpreter_id: Some(state.interpreter_id),
                        thread_info,
                        stop_state,
                    }))?;
                }

                current_tstate = next_tstate;
                if !self.core.tstate_addr.is_null()
                    || matches!(self.core.thread_selection, ThreadSelection::OnlyActive)
                {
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

        // Take the reusable scratch buffer off the struct so that &mut self
        // methods can be called freely below; the caller is responsible for
        // returning it via self.core.interpreter_scratch = buffer.
        let mut scratch = std::mem::take(&mut self.core.interpreter_scratch);
        scratch.resize(read_size, 0);

        if let Some((predicted_tstate, predicted_frame)) = self.interpreter_read_prediction(addr) {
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
            buffer: scratch,
            thread_snapshot: None,
        })
    }

    fn interpreter_read_prediction(
        &self,
        addr: InterpreterStateAddr,
    ) -> Option<(ThreadStateAddr, Option<FrameAddr>)> {
        if !self.is_frame_cache_enabled() || self.needs_thread_suspension() {
            return None;
        }

        let predicted_tstate = self.predicted_tstate_for_interpreter(addr)?;
        let predicted_frame = self
            .frame_cache()
            .and_then(|cache| cache.predicted_top_frame(predicted_tstate));
        Some((predicted_tstate, predicted_frame))
    }

    fn try_read_interpreter_with_prediction(
        &mut self,
        addr: InterpreterStateAddr,
        read_spec: RemoteInterpreterStateReadSpec,
        predicted_tstate: ThreadStateAddr,
        predicted_frame: Option<FrameAddr>,
        interpreter_buffer: &mut Vec<u8>,
    ) -> Result<Option<InterpreterRead>> {
        let read_size = read_spec.byte_len();
        let thread_state_read = self.core.thread_state_read_spec;
        let thread_read_len = thread_state_read.byte_len();
        let mut thread_buffer = [0u8; SIZEOF_THREAD_STATE];

        if let Some(frame_addr) = predicted_frame {
            let mut frame_buffer = [0u8; SIZEOF_INTERP_FRAME];
            let read_succeeded = {
                let mut reads = [
                    RemoteRead::new(addr.as_remote(), &mut interpreter_buffer[..read_size]),
                    RemoteRead::new(
                        predicted_tstate.as_remote(),
                        &mut thread_buffer[..thread_read_len],
                    ),
                    RemoteRead::new(frame_addr.as_remote(), &mut frame_buffer),
                ];
                self.core.handle.read_vectored(&mut reads).is_ok()
            };
            if read_succeeded {
                self.core.record_memory_reads(
                    3,
                    (read_size + thread_read_len + SIZEOF_INTERP_FRAME) as u64,
                );
                let thread_snapshot = ThreadStateSnapshot::from_buffers(
                    predicted_tstate,
                    thread_buffer,
                    thread_state_read,
                    Some(FrameReadBuffer::new(frame_addr, frame_buffer)),
                    &self.core.debug_offsets,
                )?;
                // Move the scratch buffer into the sample; caller returns it.
                let state = read_spec.parse(addr, interpreter_buffer)?;
                let buf = std::mem::take(interpreter_buffer);
                return Ok(Some(InterpreterRead {
                    state,
                    buffer: buf,
                    thread_snapshot: Some(thread_snapshot),
                }));
            }
        }

        let read_succeeded = {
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
            // Return the scratch buffer to the struct since we won't be
            // returning it via InterpreterRead.
            self.core.interpreter_scratch = std::mem::take(interpreter_buffer);
            return Ok(None);
        }

        self.core
            .record_memory_reads(2, (read_size + thread_read_len) as u64);
        let thread_snapshot = ThreadStateSnapshot::from_buffers(
            predicted_tstate,
            thread_buffer,
            thread_state_read,
            None,
            &self.core.debug_offsets,
        )?;
        let state = read_spec.parse(addr, interpreter_buffer)?;
        let buf = std::mem::take(interpreter_buffer);
        Ok(Some(InterpreterRead {
            state,
            buffer: buf,
            thread_snapshot: Some(thread_snapshot),
        }))
    }

    /// Update code object and TLBC caches based on available generation counters.
    fn update_caches_from_interpreter(&mut self, state: RemoteInterpreterState) -> Result<()> {
        let code_object_generation =
            if v312::has_extended_code_object_generation(&self.core.debug_offsets) {
                let generation = v312::read_code_object_generation(
                    &self.core.handle,
                    state.address,
                    &self.core.debug_offsets,
                )?;
                self.core
                    .record_memory_reads(1, std::mem::size_of::<u64>() as u64);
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

    /// Unwind a single thread, capturing both Python and native frames together.
    ///
    /// - `--blocking`: suspend -> unwind Python -> resume
    /// - Linux `--native`: suspend -> capture native + unwind Python -> resume -> raw unwind -> merge
    /// - macOS `--native`: suspend -> capture native + unwind Python + raw unwind -> resume -> merge
    fn unwind_thread_complete(
        &mut self,
        ctx: threads::ThreadSampleContext,
        thread_snapshot: Option<ThreadStateSnapshot>,
        collect_locals: bool,
    ) -> Result<threads::ThreadUnwindResult> {
        if !self.needs_thread_suspension() {
            #[cfg(target_os = "linux")]
            let observation = if self.core.profiling_config.capture_syscalls {
                self.get_thread_id_for_tstate(ctx.tstate_addr)?
                    .map(|tid| (tid, self.pre_stop_observation(tid)))
            } else {
                None
            };
            #[cfg(target_os = "linux")]
            let cpu_state = observation.map(|(_, observation)| observation.cpu_state());
            #[cfg(not(target_os = "linux"))]
            let cpu_state = None;
            #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
            let mut result = time_phase!(
                self.core.collect_stats,
                self.core.stats.phase_timing.python_unwind,
                threads::unwind_stack_for_thread(
                    self,
                    ctx,
                    cpu_state,
                    thread_snapshot,
                    collect_locals,
                    false,
                )
            )?;
            #[cfg(target_os = "linux")]
            if let Some((tid, observation)) = observation {
                let syscall = self.syscall_without_ptrace(observation);
                let syscall_description = self.describe_syscall(tid, syscall);
                if let Some(thread_info) = &mut result.thread_info {
                    if thread_info.thread_id == tid {
                        thread_info.syscall = Some(syscall);
                        thread_info.syscall_description = syscall_description;
                    }
                }
            }
            return Ok(result);
        }

        #[cfg(target_os = "linux")]
        let cpu_state = (!self.core.profiling_config.capture_syscalls)
            .then(|| self.precompute_cpu_state(ctx.tstate_addr))
            .flatten();
        #[cfg(not(target_os = "linux"))]
        let cpu_state = self.precompute_cpu_state(ctx.tstate_addr);
        let mut state = self.prepare_thread_for_unwind(ctx.tstate_addr)?;
        let stop_state = state.stop.state();
        #[cfg(target_os = "linux")]
        let cpu_state = self
            .core
            .profiling_config
            .capture_syscalls
            .then_some(state.pre_stop.cpu_state())
            .or(cpu_state);
        #[cfg(target_os = "linux")]
        let syscall = self.capture_syscall(&state);
        #[cfg(target_os = "linux")]
        let syscall_description =
            syscall.and_then(|syscall| self.describe_captured_syscall(&mut state, syscall));
        if self.core.profiling_config.blocking
            && !self.is_core_file()
            && matches!(state.stop, SamplingThreadStop::Unavailable)
        {
            return Err(Error::BlockingThreadNotStopped {
                tstate: ctx.tstate_addr.as_usize(),
            });
        }

        let unwind_result = time_phase!(
            self.core.collect_stats,
            self.core.stats.phase_timing.python_unwind,
            threads::unwind_stack_for_thread(
                self,
                ctx,
                cpu_state,
                None,
                collect_locals,
                matches!(stop_state, crate::ThreadStopState::Pending(_)),
            )
        );
        #[cfg(target_os = "macos")]
        self.unwind_native_while_stopped(&mut state);
        let native_state = self.finish_thread_unwind(state)?;
        let mut unwind_result = unwind_result?;
        unwind_result.stop_state = stop_state;

        #[cfg(target_os = "linux")]
        if let Some(thread_info) = &mut unwind_result.thread_info {
            thread_info.syscall = syscall;
            thread_info.syscall_description = syscall_description;
        }

        if let (Some(native_state), Some(thread_info)) =
            (native_state, &mut unwind_result.thread_info)
        {
            let Some(native_stack) = self.unwind_native_stack(native_state) else {
                return Ok(unwind_result);
            };
            let python_stack = std::mem::take(&mut thread_info.stack);
            thread_info.stack = self.merge_native_stack(python_stack, native_stack)?;
        }

        Ok(unwind_result)
    }

    /// Get native thread ID from thread state address if the Python thread state
    /// is fully initialized and carries a usable native tid.
    fn get_thread_id_for_tstate(
        &self,
        tstate_addr: ThreadStateAddr,
    ) -> Result<Option<NativeThreadId>> {
        let ts = chronon_python_engine::RemoteThreadState::read(
            &self.core.handle,
            tstate_addr,
            &self.core.debug_offsets,
        )?;
        ts.native_thread_id()
    }

    /// Stop a thread using `ProcessController` (Linux) or `ThreadStopper` (macOS).
    ///
    /// Returns a stop token or the ID of a Linux stop still pending.
    /// For core files, threads are already frozen so this returns `None`.
    /// Caller must call `resume_thread` when done.
    fn stop_thread(
        &mut self,
        tid: NativeThreadId,
        #[cfg(target_os = "linux")] defer_immediately: bool,
    ) -> SamplingThreadStop {
        #[cfg(target_os = "linux")]
        {
            // Core file threads are already frozen — no suspension needed.
            if self.is_core_file() {
                return SamplingThreadStop::Unavailable;
            }

            if let Some(controller) = self.core.process_controller.as_mut() {
                let result = time_phase!(
                    self.core.collect_stats,
                    self.core.stats.phase_timing.suspend_control,
                    {
                        if defer_immediately {
                            controller.queue_thread_stop(tid)
                        } else {
                            controller.stop_thread_deferred(tid)
                        }
                    }
                );
                match result {
                    Ok(chronon_suspend::DeferredThreadStop::Stopped(token)) => {
                        return SamplingThreadStop::Stopped(token);
                    }
                    Ok(chronon_suspend::DeferredThreadStop::Pending(stop_id)) => {
                        return SamplingThreadStop::Pending(stop_id);
                    }
                    Err(Error::ThreadNotFound { .. }) => {
                        // Thread exited between enumeration and stop —
                        // normal race condition, not actionable by the user.
                        tracing::trace!(
                            target: "chronon::ptrace::thread",
                            tid = %tid,
                            "thread exited before native unwinding"
                        );
                        return SamplingThreadStop::Unavailable;
                    }
                    Err(e) => {
                        tracing::warn!(
                            target: "chronon::ptrace::thread",
                            tid = %tid,
                            "failed to stop thread for native unwinding: {e}"
                        );
                        return SamplingThreadStop::Unavailable;
                    }
                }
            }

            if self.native_enabled() || self.core.profiling_config.blocking {
                tracing::warn!(
                    target: "chronon::unwinder::native",
                    "native/blocking profiling requires process controller but it was not initialized"
                );
            }

            SamplingThreadStop::Unavailable
        }

        #[cfg(target_os = "macos")]
        {
            let collect_stats = self.core.collect_stats;
            let cached_port = self
                .core
                .mac_threads
                .iter()
                .find(|thread| thread.id == tid)
                .map(|thread| thread.port)
                .filter(|&port| {
                    crate::native::get_thread_identifier(port)
                        .is_ok_and(|info| info.thread_id == tid)
                });

            let Some(controller) = self.process_controller_mut() else {
                if self.native_enabled() || self.core.profiling_config.blocking {
                    tracing::warn!(
                        target: "chronon::unwinder::native",
                        "native/blocking profiling requires process controller but it was not initialized"
                    );
                }
                return SamplingThreadStop::Unavailable;
            };

            let thread_act = if let Some(port) = cached_port {
                port
            } else {
                let thread_acts = match controller.enumerate_threads() {
                    Ok(thread_acts) => thread_acts,
                    Err(e) => {
                        tracing::warn!(
                            target: "chronon::mach::thread",
                            tid = %tid,
                            "failed to enumerate threads for native unwinding: {e}"
                        );
                        return SamplingThreadStop::Unavailable;
                    }
                };
                let Some(thread_act) = crate::native::find_thread_act(&thread_acts, tid) else {
                    return SamplingThreadStop::Unavailable;
                };
                thread_act
            };

            let result = time_phase!(
                collect_stats,
                self.core.stats.phase_timing.suspend_control,
                controller.stop_thread(thread_act)
            );
            match result {
                Ok(token) => SamplingThreadStop::Stopped(token),
                Err(e) => {
                    tracing::warn!(
                        target: "chronon::mach::thread",
                        tid = %tid,
                        "failed to stop thread for native unwinding: {e}"
                    );
                    SamplingThreadStop::Unavailable
                }
            }
        }

        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = tid;
            SamplingThreadStop::Unavailable
        }
    }

    /// Resume a stopped thread.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn resume_thread(&mut self, stopped: chronon_suspend::ThreadStopped) -> Result<()> {
        let collect_stats = self.core.collect_stats;
        let controller = self
            .process_controller_mut()
            .ok_or(Error::NativeUnwinderUnavailable)?;
        time_phase!(
            collect_stats,
            self.core.stats.phase_timing.suspend_control,
            controller.continue_thread(stopped, None)
        )
    }

    /// Capture native state for a thread (assumes thread is already suspended).
    fn capture_native_state(
        &self,
        tid: NativeThreadId,
        stopped: Option<chronon_suspend::ThreadStopped>,
    ) -> Option<CapturedNativeState> {
        let capture = &self.core.native_capture;
        #[cfg(target_os = "linux")]
        let result = if self.is_core_file() {
            capture
                .capture_inner(CapturedThreadIdentity::Native(tid))
                .map(CapturedNativeState::Core)
        } else {
            let stopped = stopped?;
            capture
                .capture_inner(CapturedThreadIdentity::Native(stopped.tid()))
                .map(CapturedNativeState::Live)
        };

        #[cfg(target_os = "macos")]
        let result = {
            let stopped = stopped?;
            capture
                .capture_inner(CapturedThreadIdentity::MachThread {
                    port: stopped.tid(),
                    thread_id: tid,
                })
                .map(CapturedNativeState::Live)
        };

        match result {
            Ok(state) => Some(state),
            Err(_) => {
                self.core
                    .record_sample_error(SampleErrorKind::NativeRegisterCapture);
                None
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn pre_stop_observation(
        &self,
        tid: NativeThreadId,
    ) -> chronon_process::syscall::PreStopObservation {
        if self.is_core_file() {
            return Default::default();
        }
        self.core
            .syscall_observer
            .as_ref()
            .map_or_else(Default::default, |observer| observer.observe(tid))
    }

    #[cfg(target_os = "linux")]
    fn syscall_without_ptrace(
        &self,
        observation: chronon_process::syscall::PreStopObservation,
    ) -> chronon_process::syscall::SyscallCapture {
        self.core.syscall_observer.as_ref().map_or_else(
            || observation.without_ptrace(),
            |observer| observer.without_ptrace(observation),
        )
    }

    #[cfg(target_os = "linux")]
    fn capture_syscall(
        &self,
        state: &StoppedThreadState,
    ) -> Option<chronon_process::syscall::SyscallCapture> {
        if !self.core.profiling_config.capture_syscalls {
            return None;
        }
        let stopped = match state.stop {
            SamplingThreadStop::Stopped(stopped) => Some(stopped),
            SamplingThreadStop::Pending(_) | SamplingThreadStop::Unavailable => None,
        };
        let interrupt_stop = stopped.is_some_and(chronon_suspend::ThreadStopped::is_interrupt_stop);
        let captured = match &state.native_state {
            Some(native_state) => native_state.syscall(),
            None => {
                let Some(stopped) = stopped else {
                    return Some(self.syscall_without_ptrace(state.pre_stop));
                };
                chronon_process::syscall::SyscallSnapshot::from_stopped_thread(stopped.tid())
                    .unwrap_or_default()
            }
        };
        Some(self.core.syscall_observer.as_ref().map_or_else(
            || state.pre_stop.reconcile(captured, interrupt_stop),
            |observer| observer.reconcile(state.pre_stop, captured, interrupt_stop),
        ))
    }

    #[cfg(target_os = "linux")]
    fn describe_syscall(
        &self,
        tid: NativeThreadId,
        capture: chronon_process::syscall::SyscallCapture,
    ) -> Option<Box<str>> {
        let inspector = self.core.syscall_inspector.as_ref()?;
        match inspector.inspect_with_capture(tid, Some(capture)) {
            Ok(inspection) => inspection.description.map(String::into_boxed_str),
            Err(error) => {
                tracing::debug!(
                    target: "chronon::syscall::arguments",
                    tid = %tid,
                    %error,
                    "failed to resolve syscall arguments while thread state was stable"
                );
                None
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn describe_captured_syscall(
        &self,
        state: &mut StoppedThreadState,
        capture: chronon_process::syscall::SyscallCapture,
    ) -> Option<Box<str>> {
        if capture.snapshot().is_some() && capture.snapshot() == state.pre_stop_syscall.snapshot() {
            state.pre_stop_syscall_description.take()
        } else {
            state
                .thread_id
                .and_then(|tid| self.describe_syscall(tid, capture))
        }
    }

    /// Prepare a thread for unwinding by stopping it and capturing native state.
    ///
    /// Returns state that must be passed to `finish_thread_unwind` after unwinding.
    fn prepare_thread_for_unwind(
        &mut self,
        tstate_addr: ThreadStateAddr,
    ) -> Result<StoppedThreadState> {
        let Some(tid) = self.get_thread_id_for_tstate(tstate_addr)? else {
            return Ok(StoppedThreadState::default());
        };
        #[cfg(target_os = "linux")]
        let pre_stop = self.pre_stop_observation(tid);
        Ok(self.prepare_native_thread(
            tid,
            #[cfg(target_os = "linux")]
            pre_stop,
        ))
    }

    fn prepare_native_thread(
        &mut self,
        tid: NativeThreadId,
        #[cfg(target_os = "linux")] pre_stop: chronon_process::syscall::PreStopObservation,
    ) -> StoppedThreadState {
        #[cfg(target_os = "linux")]
        let pre_stop_syscall = self.syscall_without_ptrace(pre_stop);
        #[cfg(target_os = "linux")]
        let pre_stop_syscall_description = self.describe_syscall(tid, pre_stop_syscall);
        let stop = self.stop_thread(
            tid,
            #[cfg(target_os = "linux")]
            pre_stop.is_kernel_blocked(),
        );
        let stopped_at = self.core.collect_stats.then(Instant::now);
        let native_state = if self.native_enabled() {
            time_phase!(
                self.core.collect_stats,
                self.core.stats.phase_timing.native_capture,
                self.capture_native_state(tid, stop.stopped())
            )
        } else {
            None
        };
        StoppedThreadState {
            thread_id: Some(tid),
            stop,
            native_state,
            stopped_at,
            #[cfg(target_os = "linux")]
            pre_stop,
            #[cfg(target_os = "linux")]
            pre_stop_syscall,
            #[cfg(target_os = "linux")]
            pre_stop_syscall_description,
        }
    }

    #[cfg(target_os = "macos")]
    fn unwind_native_while_stopped(&mut self, state: &mut StoppedThreadState) {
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
    fn finish_thread_unwind(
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
    fn finish_thread_unwind(
        &mut self,
        state: StoppedThreadState,
    ) -> Result<Option<CapturedNativeState>> {
        let StoppedThreadState { native_state, .. } = state;
        let _ = native_state;
        Ok(None)
    }

    /// Check if thread suspension is needed for unwinding.
    fn needs_thread_suspension(&self) -> bool {
        self.native_enabled() || self.core.profiling_config.blocking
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
    fn unwind_native_stack(&mut self, captured: CapturedNativeState) -> Option<NativeUnwindResult> {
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

    fn process_native_unwind_result(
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
    fn merge_native_stack(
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

    /// Get statistics collected during unwinding.
    ///
    /// # Errors
    /// Returns an error if statistics collection was not enabled.
    pub fn get_stats(&self) -> Result<&super::config::UnwinderStats> {
        if !self.core.collect_stats {
            return Err(Error::StatisticsCollectionDisabled);
        }

        Ok(&self.core.stats)
    }

    fn thread_list_error(&mut self, error: LinkedListWalkError) -> Error {
        let kind = match &error {
            LinkedListWalkError::Cycle { .. } => SampleErrorKind::ThreadListCycle,
            LinkedListWalkError::LimitExceeded { .. } => SampleErrorKind::ThreadListTooMany,
        };
        self.core.record_sample_error(kind);
        Error::InvalidPythonStructure {
            structure: "Python thread list",
            source: Box::new(error),
        }
    }

    /// Stream non-empty thread samples without collecting `Vec<ThreadInfo>`.
    ///
    /// # Errors
    /// Returns an error if reading thread/frame state fails or the callback returns an error.
    pub fn for_each_thread_sample<F>(&mut self, mut callback: F) -> Result<()>
    where
        F: FnMut(ThreadSample<'_>) -> Result<()>,
    {
        self.sample_threads(false, &mut |event| {
            let ThreadSampleEvent::Thread(sample) = event else {
                return Ok(());
            };
            emit_nonempty_thread_sample(&sample, &mut callback)
        })
    }

    /// Read CPU state before suspension so cpu-mode filtering reflects the live scheduler state.
    fn precompute_cpu_state(&mut self, tstate_addr: ThreadStateAddr) -> Option<CpuState> {
        if !matches!(
            self.core.profiling_config.mode,
            ProfilingMode::Cpu | ProfilingMode::All
        ) {
            return None;
        }

        let ts = chronon_python_engine::RemoteThreadState::read(
            &self.core.handle,
            tstate_addr,
            &self.core.debug_offsets,
        )
        .ok()?;
        let tid = ts.native_thread_id().ok().flatten()?;
        let pthread_id = ts.thread_id().ok()?;

        // Use a single pre-stop scheduler read here. A second immediate read in
        // this hot path does not improve classification and only adds overhead.
        Some(threads::get_thread_status(self, tid, pthread_id))
    }

    /// Unwind a native-only thread (no Python frames).
    fn unwind_native_only_thread(
        &mut self,
        tid: NativeThreadId,
        status: threads::ThreadStatus,
        #[cfg(target_os = "linux")] pre_stop: chronon_process::syscall::PreStopObservation,
    ) -> Result<(Option<ThreadInfo>, crate::ThreadStopState)> {
        let mut state = self.prepare_native_thread(
            tid,
            #[cfg(target_os = "linux")]
            pre_stop,
        );
        let stop_state = state.stop.state();
        #[cfg(target_os = "linux")]
        let syscall = self.capture_syscall(&state);
        #[cfg(target_os = "linux")]
        let syscall_description =
            syscall.and_then(|syscall| self.describe_captured_syscall(&mut state, syscall));

        #[cfg(target_os = "macos")]
        self.unwind_native_while_stopped(&mut state);

        let stack = match self
            .finish_thread_unwind(state)?
            .and_then(|state| self.unwind_native_stack(state))
            .map(|r| self.process_native_unwind_result(r))
        {
            Some(ProcessedNativeUnwind::Stack(stack)) if !stack.is_empty() => {
                FrameList::from_hybrid(
                    stack
                        .frames
                        .into_iter()
                        .map(crate::native::HybridFrame::Native)
                        .collect(),
                )
            }
            Some(ProcessedNativeUnwind::Stack(_))
            | Some(ProcessedNativeUnwind::FatalTruncation)
            | Some(ProcessedNativeUnwind::ReadError)
            | None => FrameList::default(),
        };
        let sample = ThreadInfo {
            thread_id: tid,
            status,
            stack,
            incomplete_reason: None,
            python_frame_locals: None,
            #[cfg(target_os = "linux")]
            syscall,
            #[cfg(target_os = "linux")]
            syscall_description,
        };
        let report = !sample.stack.is_empty() || stop_state != crate::ThreadStopState::None;
        Ok((report.then_some(sample), stop_state))
    }

    /// Sample pure native threads (not registered with Python's interpreter).
    ///
    /// These are threads created via `pthread_create`, `std::thread`, etc. that
    /// don't have a Python thread state.
    fn sample_native_only_threads<F>(&mut self, callback: &mut F) -> Result<()>
    where
        F: FnMut(ThreadInfo, crate::ThreadStopState) -> Result<()>,
    {
        let os_threads = self.enumerate_os_threads()?;
        let result = (|| {
            if os_threads.is_empty() {
                return Ok(());
            }

            let total_threads = os_threads.len();
            let python_thread_count = self.core.caches.observed_thread_count();
            let native_only_count = os_threads
                .iter()
                .filter(|thread| !self.core.caches.observed_thread(thread.id))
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
                if self.core.caches.observed_thread(tid) {
                    continue;
                }
                #[cfg(target_os = "linux")]
                let pre_stop = self.pre_stop_observation(tid);
                let mut status = threads::ThreadStatus::empty();
                if matches!(
                    self.core.profiling_config.mode,
                    ProfilingMode::Cpu | ProfilingMode::All
                ) {
                    let cpu_state = {
                        #[cfg(target_os = "linux")]
                        {
                            if self.core.profiling_config.capture_syscalls {
                                pre_stop.cpu_state()
                            } else {
                                threads::get_native_thread_status(self, tid)
                            }
                        }
                        #[cfg(target_os = "macos")]
                        {
                            threads::get_native_thread_status(self, thread.libproc_handle)
                        }
                        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                        {
                            CpuState::Unknown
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
                let (sample, stop_state) = self.unwind_native_only_thread(tid, status, pre_stop)?;
                #[cfg(not(target_os = "linux"))]
                let (sample, stop_state) = self.unwind_native_only_thread(tid, status)?;
                if let Some(sample) = sample {
                    if !sample.stack.is_empty() {
                        self.core.caches.observe_thread(tid);
                    }
                    callback(sample, stop_state)?;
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

    /// Enumerate all OS-level threads for the target process.
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn enumerate_os_threads(&mut self) -> Result<Vec<OsThread>> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::IncompleteFrameWalkReason;

    fn thread_id() -> NativeThreadId {
        let Ok(thread_id) = NativeThreadId::try_from(42) else {
            panic!("valid native thread id was rejected");
        };
        thread_id
    }

    fn owned_sample(
        interpreter_id: Option<i64>,
        incomplete_reason: Option<&IncompleteFrameWalkReason>,
    ) -> OwnedThreadSample {
        OwnedThreadSample {
            interpreter_id,
            stop_state: crate::ThreadStopState::None,
            thread_info: ThreadInfo {
                thread_id: thread_id(),
                status: threads::ThreadStatus::HAS_GIL,
                stack: FrameList::owned(vec![crate::FrameInfo::synthetic("<test>")]),
                incomplete_reason: incomplete_reason.copied(),
                python_frame_locals: None,
            },
        }
    }

    #[test]
    fn borrowed_callback_preserves_interpreter_and_incomplete_reason() {
        let reason = IncompleteFrameWalkReason {
            expected_base: 0x100,
            actual: 0x80,
        };
        let sample = owned_sample(Some(17), Some(&reason));
        let mut called = false;

        emit_nonempty_thread_sample(&sample, &mut |sample| {
            called = true;
            assert_eq!(sample.interpreter_id, Some(17));
            assert_eq!(sample.thread_id, thread_id());
            assert_eq!(sample.status, threads::ThreadStatus::HAS_GIL);
            assert_eq!(sample.frames.len(), 1);
            assert_eq!(sample.incomplete_reason, Some(&reason));
            Ok(())
        })
        .unwrap();

        assert!(called);
    }

    #[test]
    fn borrowed_native_only_callback_has_no_interpreter() {
        let sample = owned_sample(None, None);

        emit_nonempty_thread_sample(&sample, &mut |sample| {
            assert_eq!(sample.interpreter_id, None);
            assert_eq!(sample.incomplete_reason, None);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn test_sample_error_for_framehop_mapping() {
        assert_eq!(
            sample_error_for_framehop(NativeFramehopErrorKind::CouldNotReadStack),
            SampleErrorKind::NativeStackTruncated
        );
        assert_eq!(
            sample_error_for_framehop(NativeFramehopErrorKind::DidNotAdvance),
            SampleErrorKind::NativeFramehopDidNotAdvance
        );
        assert_eq!(
            sample_error_for_framehop(NativeFramehopErrorKind::ReturnAddressIsNull),
            SampleErrorKind::NativeFramehopReturnAddressNull
        );
        assert_eq!(
            sample_error_for_framehop(NativeFramehopErrorKind::FramepointerUnwindingMovedBackwards),
            SampleErrorKind::NativeFramehopMovedBackwards
        );
        assert_eq!(
            sample_error_for_framehop(NativeFramehopErrorKind::IntegerOverflow),
            SampleErrorKind::NativeFramehopIntegerOverflow
        );
    }

    #[test]
    fn test_is_fatal_native_truncation() {
        assert!(is_fatal_native_truncation(Some(
            NativeFramehopErrorKind::CouldNotReadStack
        )));
        assert!(!is_fatal_native_truncation(Some(
            NativeFramehopErrorKind::DidNotAdvance
        )));
        assert!(!is_fatal_native_truncation(None));
    }
}
