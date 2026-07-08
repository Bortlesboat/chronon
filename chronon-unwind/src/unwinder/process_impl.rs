//! Process-specific unwinder implementation.
//!
//! This module contains the implementation of `RemoteUnwinder` for the `Process` type,
//! providing methods like `init()` and `get_stack_trace()`.

use std::time::Instant;

use super::remote::{ControllerState, Initialized, NativeState, RemoteUnwinder};
use crate::native::{
    CapturedWhileStopped, LiveNativeCapture, NativeFramehopErrorKind, ReadyToUnwind,
};
use crate::python::stack::prefetch::{FrameReadBuffer, ThreadStateSnapshot};
use crate::python::stack::threads;
use crate::stats::SampleErrorKind;
use crate::types::frame::FrameList;
use crate::{InterpreterResult, Process, ProcessMemory, ThreadInfo, ThreadSample};
use chronon_process::capture::ThreadCapture;
use chronon_process::{
    Error, ErrorContext, MergeAlignmentCause, NativeThreadId, RemoteRead, Result,
};
use chronon_python_engine::constants::{SIZEOF_INTERP_FRAME, SIZEOF_THREAD_STATE};
use chronon_python_engine::offsets::v312;
use chronon_python_engine::{
    FrameAddr, InterpreterStateAddr, LinkedListWalkError, ProfilingMode, RemoteInterpreterState,
    RemoteInterpreterStateReadSpec, ThreadSelection, ThreadStateAddr,
};

type NativeUnwindResult = std::result::Result<crate::native::NativeStack, Error>;

enum CapturedNativeState {
    Live(LiveNativeCapture<CapturedWhileStopped>),
    #[cfg(target_os = "macos")]
    RawUnwind(NativeUnwindResult),
    #[cfg(target_os = "linux")]
    Core(chronon_process::capture::CapturedState),
}

enum ReadyNativeState {
    Live(LiveNativeCapture<ReadyToUnwind>),
    #[cfg(target_os = "macos")]
    RawUnwind(NativeUnwindResult),
    #[cfg(target_os = "linux")]
    Core(chronon_process::capture::CapturedState),
}

#[derive(Clone, Copy)]
struct OsThread {
    id: NativeThreadId,
    #[cfg(target_os = "macos")]
    libproc_handle: chronon_process::LibprocThreadHandle,
}

/// State captured while a thread is stopped for unwinding.
struct StoppedThreadState {
    stopped: Option<chronon_suspend::ThreadStopped>,
    native_state: Option<CapturedNativeState>,
    stopped_at: Option<Instant>,
}

/// Result of attempting to merge native and Python stacks.
enum NativeMergeResult {
    /// Successfully merged into a hybrid stack.
    Hybrid(crate::native::HybridStack),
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

use crate::{stats_do, time_phase};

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
fn is_fatal_native_truncation(kind: Option<NativeFramehopErrorKind>) -> bool {
    matches!(kind, Some(NativeFramehopErrorKind::CouldNotReadStack))
}

#[inline]
fn merge_alignment_failure_cause(kind: Option<NativeFramehopErrorKind>) -> MergeAlignmentCause {
    match kind {
        Some(NativeFramehopErrorKind::CouldNotReadStack) => {
            MergeAlignmentCause::NativeStackTruncation
        }
        Some(NativeFramehopErrorKind::DidNotAdvance) => {
            MergeAlignmentCause::NativeFramehopDidNotAdvance
        }
        Some(NativeFramehopErrorKind::ReturnAddressIsNull) => {
            MergeAlignmentCause::NativeFramehopReturnAddressNull
        }
        Some(NativeFramehopErrorKind::FramepointerUnwindingMovedBackwards) => {
            MergeAlignmentCause::NativeFramehopMovedBackwards
        }
        Some(NativeFramehopErrorKind::IntegerOverflow) => {
            MergeAlignmentCause::NativeFramehopIntegerOverflow
        }
        None => MergeAlignmentCause::NativeStackPreparationFailed,
    }
}

#[inline]
fn should_include_thread_by_mode(
    status: threads::ThreadStatus,
    mode: ProfilingMode,
    skip_non_matching_threads: bool,
) -> bool {
    !skip_non_matching_threads || !status.should_skip(mode)
}

fn starting_tstate<P: ProcessMemory, C: ThreadCapture, S: ControllerState, N: NativeState>(
    state: RemoteInterpreterState,
    unwinder: &RemoteUnwinder<P, C, S, N>,
) -> Option<ThreadStateAddr> {
    if unwinder.core.profiling_config.only_active_thread {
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
}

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
        }
    }
}

fn emit_nonempty_thread_sample<F>(sample: &OwnedThreadSample, callback: &mut F) -> Result<()>
where
    F: FnMut(ThreadSample<'_>) -> Result<()>,
{
    if sample.thread_info.stack.is_empty() {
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

/// Methods that require optional controller state (can initialize controller).
impl<C: ThreadCapture, S: ControllerState, N: NativeState> RemoteUnwinder<Process, C, S, N> {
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
    ) -> Result<RemoteUnwinder<Process, C, Initialized, N>> {
        crate::validate_debug_offsets(&self.core.debug_offsets)?;

        self.core.profiling_config.only_active_thread = selection == ThreadSelection::OnlyActive;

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
        let needs_controller =
            self.core.profiling_config.blocking || self.core.native_config.enabled;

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
        Ok(self.into_state())
    }
}

/// Core sampling methods only available on Initialized unwinders.
///
/// These methods require the unwinder to have been initialized via `init()`,
/// which is enforced at compile time through the `Initialized` typestate.
impl<C: ThreadCapture, N: NativeState> RemoteUnwinder<Process, C, Initialized, N> {
    fn drain_controller_and_confirm_exit_hint(&mut self) -> Result<bool> {
        let Some(controller) = self.core.process_controller.as_mut() else {
            return Ok(false);
        };
        Ok(chronon_suspend::drain_and_confirm_exit(
            controller,
            &mut self.core.process_exit_watcher,
            self.core.handle.pid().as_raw(),
        ))
    }

    /// Detach any Linux ptrace controller and return a root exit status it consumed.
    #[cfg(target_os = "linux")]
    pub fn detach_and_take_root_process_exit(
        &mut self,
    ) -> Result<Option<chronon_suspend::ProcessExit>> {
        let Some(controller) = self.core.process_controller.as_mut() else {
            return Ok(None);
        };
        controller.detach_and_take_root_process_exit()
    }

    /// macOS does not consume spawned child wait statuses through this unwinder.
    #[cfg(not(target_os = "linux"))]
    pub fn detach_and_take_root_process_exit(
        &mut self,
    ) -> Result<Option<chronon_suspend::ProcessExit>> {
        let Some(controller) = self.core.process_controller.as_mut() else {
            return Ok(None);
        };
        controller.detach_and_take_root_process_exit()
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
        stats_do!(self.core.debug_config.collect_stats, {
            self.core.stats.total_samples += 1;
        });

        if self.drain_controller_and_confirm_exit_hint()? {
            let pid = self.core.handle.pid();
            return Err(Error::ProcessNotFound { pid: pid.as_raw() });
        }

        chronon_process::debug_log!(
            "Interpreter address",
            "interpreter_addr = 0x{:x}",
            self.core.interpreter_addr.as_usize()
        );

        self.maybe_refresh_native_modules()?;
        self.core.caches.begin_sample(
            self.core.native_config.enabled && self.core.native_config.include_native_threads,
        );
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
                self.prune_stale_interpreter_tstates();
            }

            if self.core.native_config.enabled && self.core.native_config.include_native_threads {
                self.sample_native_only_threads(&mut |thread_info| {
                    sink(ThreadSampleEvent::Thread(OwnedThreadSample {
                        interpreter_id: None,
                        thread_info,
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
                    }))?;
                }

                current_tstate = next_tstate;
                if !self.core.tstate_addr.is_null() || self.core.profiling_config.only_active_thread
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
                self.core.stats.memory_reads += 3;
                self.core.stats.memory_bytes_read +=
                    (read_size + thread_read_len + SIZEOF_INTERP_FRAME) as u64;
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

        self.core.stats.memory_reads += 2;
        self.core.stats.memory_bytes_read += (read_size + thread_read_len) as u64;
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
                self.core.stats.memory_reads += 1;
                self.core.stats.memory_bytes_read += std::mem::size_of::<u64>() as u64;
                Some(generation)
            } else {
                state.code_object_generation
            };

        if let Some(code_gen) = code_object_generation {
            self.check_code_object_generation(code_gen);
        }

        if let Some(tlbc_gen) = state.tlbc_generation {
            self.check_tlbc_generation(tlbc_gen);
        }

        Ok(())
    }

    /// Unwind a single thread, capturing both Python and native frames together.
    ///
    /// - `--blocking`: suspend -> unwind Python -> resume
    /// - `--native`: suspend -> capture native -> unwind Python + raw native -> resume -> merge
    fn unwind_thread_complete(
        &mut self,
        ctx: threads::ThreadSampleContext,
        thread_snapshot: Option<ThreadStateSnapshot>,
        collect_locals: bool,
    ) -> Result<threads::ThreadUnwindResult> {
        if !self.needs_thread_suspension() {
            return time_phase!(
                self.core.debug_config.collect_stats,
                self.core.stats.phase_timing.python_unwind,
                threads::unwind_stack_for_thread(self, ctx, None, thread_snapshot, collect_locals)
            );
        }

        let cpu_state = self.precompute_cpu_state(ctx.tstate_addr);
        let state = self.prepare_thread_for_unwind(ctx.tstate_addr)?;
        if self.core.profiling_config.blocking && !self.is_core_file() && state.stopped.is_none() {
            return Err(Error::BlockingThreadNotStopped {
                tstate: ctx.tstate_addr.as_usize(),
            });
        }

        #[cfg(target_os = "macos")]
        let mut state = state;
        let unwind_result = time_phase!(
            self.core.debug_config.collect_stats,
            self.core.stats.phase_timing.python_unwind,
            threads::unwind_stack_for_thread(self, ctx, cpu_state, None, collect_locals)
        );
        #[cfg(target_os = "macos")]
        self.unwind_native_while_stopped(&mut state);
        let native_state = self.finish_thread_unwind(state)?;
        let mut unwind_result = unwind_result?;

        if let (Some(native_state), Some(ref mut thread_info)) =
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
    /// Returns a stop token if the thread was successfully stopped.
    /// For core files, threads are already frozen so this returns `None`.
    /// Caller must call `resume_thread` when done.
    fn stop_thread(&mut self, tid: NativeThreadId) -> Option<chronon_suspend::ThreadStopped> {
        #[cfg(target_os = "linux")]
        {
            // Core file threads are already frozen — no suspension needed.
            if self.is_core_file() {
                return None;
            }

            if let Some(controller) = self.core.process_controller.as_mut() {
                let result = time_phase!(
                    self.core.debug_config.collect_stats,
                    self.core.stats.phase_timing.suspend_control,
                    controller.stop_thread(tid)
                );
                match result {
                    Ok(token) => return Some(token),
                    Err(Error::ThreadNotFound { .. }) => {
                        // Thread exited between enumeration and stop —
                        // normal race condition, not actionable by the user.
                        tracing::trace!(
                            target: "chronon::ptrace::thread",
                            tid = %tid,
                            "thread exited before native unwinding"
                        );
                        return None;
                    }
                    Err(e) => {
                        tracing::warn!(
                            target: "chronon::ptrace::thread",
                            tid = %tid,
                            "failed to stop thread for native unwinding: {e}"
                        );
                        return None;
                    }
                }
            }

            if self.core.native_config.enabled || self.core.profiling_config.blocking {
                tracing::warn!(
                    target: "chronon::unwinder::native",
                    "native/blocking profiling requires process controller but it was not initialized"
                );
            }

            None
        }

        #[cfg(target_os = "macos")]
        {
            let collect_stats = self.core.debug_config.collect_stats;

            // Find thread_act for this thread_id
            let Some(controller) = self.process_controller_mut() else {
                if self.core.native_config.enabled || self.core.profiling_config.blocking {
                    tracing::warn!(
                        target: "chronon::unwinder::native",
                        "native/blocking profiling requires process controller but it was not initialized"
                    );
                }
                return None;
            };

            // Find thread_act matching the thread_id
            let thread_acts = match controller.enumerate_threads() {
                Ok(thread_acts) => thread_acts,
                Err(e) => {
                    tracing::warn!(
                        target: "chronon::mach::thread",
                        tid = %tid,
                        "failed to enumerate threads for native unwinding: {e}"
                    );
                    return None;
                }
            };
            let thread_act = crate::native::mach::find_thread_act(&thread_acts, tid)?;

            let result = time_phase!(
                collect_stats,
                self.core.stats.phase_timing.suspend_control,
                controller.stop_thread(thread_act)
            );
            match result {
                Ok(token) => Some(token),
                Err(e) => {
                    tracing::warn!(
                        target: "chronon::mach::thread",
                        tid = %tid,
                        "failed to stop thread for native unwinding: {e}"
                    );
                    None
                }
            }
        }

        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = tid;
            None
        }
    }

    /// Resume a stopped thread.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn resume_thread(
        &mut self,
        stopped: chronon_suspend::ThreadStopped,
    ) -> Result<chronon_suspend::ThreadResumed> {
        let collect_stats = self.core.debug_config.collect_stats;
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
        let capture = self.core.native_capture.as_ref()?;
        #[cfg(target_os = "linux")]
        let result = if self.is_core_file() {
            capture.capture_inner(tid).map(CapturedNativeState::Core)
        } else {
            LiveNativeCapture::capture(capture, stopped?).map(CapturedNativeState::Live)
        };

        #[cfg(target_os = "macos")]
        let result =
            LiveNativeCapture::<CapturedWhileStopped>::capture_for_tid(capture, tid, stopped?)
                .map(CapturedNativeState::Live);

        match result {
            Ok(state) => Some(state),
            Err(error) => {
                self.core
                    .stats
                    .error_stats
                    .record_with_log(SampleErrorKind::NativeRegisterCapture, || {
                        format!("native register capture failed for tid {tid}: {error}")
                    });
                None
            }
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
            return Ok(StoppedThreadState {
                stopped: None,
                native_state: None,
                stopped_at: None,
            });
        };
        let stopped = self.stop_thread(tid);
        let stopped_at = self.core.debug_config.collect_stats.then(Instant::now);
        let native_state = if self.core.native_config.enabled {
            time_phase!(
                self.core.debug_config.collect_stats,
                self.core.stats.phase_timing.native_capture,
                self.capture_native_state(tid, stopped)
            )
        } else {
            None
        };
        Ok(StoppedThreadState {
            stopped,
            native_state,
            stopped_at,
        })
    }

    #[cfg(target_os = "macos")]
    fn unwind_native_while_stopped(&mut self, state: &mut StoppedThreadState) {
        let Some(CapturedNativeState::Live(mut capture)) = state.native_state.take() else {
            return;
        };

        let unwind_result = time_phase!(
            self.core.debug_config.collect_stats,
            self.core.stats.phase_timing.native_unwind,
            {
                match self.native_unwinder_opt_mut() {
                    Some(unwinder) => unwinder.unwind_while_stopped(&mut capture),
                    None => Err(Error::NativeUnwinderUnavailable),
                }
            }
        );

        state.native_state = Some(CapturedNativeState::RawUnwind(unwind_result));
    }

    /// Resume a thread after unwinding. Must be called even if unwinding failed.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn finish_thread_unwind(
        &mut self,
        state: StoppedThreadState,
    ) -> Result<Option<ReadyNativeState>> {
        let StoppedThreadState {
            stopped,
            native_state,
            stopped_at,
        } = state;

        if let Some(stopped) = stopped {
            let resumed = self.resume_thread(stopped);
            if let Some(stopped_at) = stopped_at {
                self.core.stats.target_stop_time += stopped_at.elapsed();
            }
            let resumed = resumed?;
            return Ok(match native_state {
                Some(CapturedNativeState::Live(capture)) => {
                    Some(ReadyNativeState::Live(capture.after_resume(resumed)?))
                }
                #[cfg(target_os = "macos")]
                Some(CapturedNativeState::RawUnwind(unwind_result)) => {
                    Some(ReadyNativeState::RawUnwind(unwind_result))
                }
                #[cfg(target_os = "linux")]
                Some(CapturedNativeState::Core(capture)) => Some(ReadyNativeState::Core(capture)),
                None => None,
            });
        }
        Ok(native_state.and_then(|capture| match capture {
            CapturedNativeState::Live(_) => None,
            #[cfg(target_os = "macos")]
            CapturedNativeState::RawUnwind(unwind_result) => {
                Some(ReadyNativeState::RawUnwind(unwind_result))
            }
            #[cfg(target_os = "linux")]
            CapturedNativeState::Core(capture) => Some(ReadyNativeState::Core(capture)),
        }))
    }

    /// Resume a thread after unwinding (no-op on unsupported platforms).
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn finish_thread_unwind(
        &mut self,
        state: StoppedThreadState,
    ) -> Result<Option<ReadyNativeState>> {
        let StoppedThreadState { native_state, .. } = state;
        let _ = native_state;
        Ok(None)
    }

    /// Check if thread suspension is needed for unwinding.
    fn needs_thread_suspension(&self) -> bool {
        self.core.native_config.enabled || self.core.profiling_config.blocking
    }

    fn unwind_live_native_stack(
        &mut self,
        mut capture: LiveNativeCapture<ReadyToUnwind>,
    ) -> Option<NativeUnwindResult> {
        let collect_stats = self.core.debug_config.collect_stats;
        let unwinder = self.native_unwinder_opt_mut()?;
        let raw_result = time_phase!(
            collect_stats,
            self.core.stats.phase_timing.native_unwind,
            unwinder.unwind_live_raw(&mut capture)
        );
        if let Some(native_capture) = self.core.native_capture.as_ref() {
            native_capture.recycle(capture.into_captured());
        }
        Some(raw_result.map(|raw_stack| self.symbolize_native_stack(raw_stack)))
    }

    /// Finalize native frames after resume.
    fn unwind_native_stack(&mut self, captured: ReadyNativeState) -> Option<NativeUnwindResult> {
        #[cfg(target_os = "macos")]
        {
            match captured {
                ReadyNativeState::Live(capture) => self.unwind_live_native_stack(capture),
                ReadyNativeState::RawUnwind(unwind_result) => {
                    Some(unwind_result.map(|raw_stack| self.symbolize_native_stack(raw_stack)))
                }
            }
        }

        #[cfg(not(target_os = "macos"))]
        {
            match captured {
                ReadyNativeState::Live(capture) => self.unwind_live_native_stack(capture),
                #[cfg(target_os = "linux")]
                ReadyNativeState::Core(mut capture) => {
                    let regs = capture.regs;
                    let mut read_fn = capture.stack.as_detailed_read_fn();
                    let collect_stats = self.core.debug_config.collect_stats;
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
        let collect_stats = self.core.debug_config.collect_stats;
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
            Err(e) => {
                self.core
                    .stats
                    .error_stats
                    .record_with_log(SampleErrorKind::NativeStackRead, || {
                        format!("native stack read failed: {e}")
                    });
                ProcessedNativeUnwind::ReadError
            }
            Ok(native_stack) => {
                if let Some(kind) = native_stack.framehop_error_kind() {
                    let truncated = is_fatal_native_truncation(Some(kind));
                    self.core.stats.error_stats.record_with_log(
                        sample_error_for_framehop(kind),
                        || {
                            format!(
                                "framehop error during native unwind: {kind:?} (fatal_truncation={truncated})"
                            )
                        },
                    );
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
                let framehop_error_kind = native_stack.framehop_error_kind();
                let mut hybrid_buf = std::mem::take(&mut self.core.hybrid_buf);
                let merge_result = time_phase!(
                    self.core.debug_config.collect_stats,
                    self.core.stats.phase_timing.merge,
                    {
                        crate::native::hybrid::merge_stacks_into(
                            python_frames,
                            native_stack,
                            &mut hybrid_buf,
                        )
                    }
                );
                match merge_result {
                    Ok(()) => NativeMergeResult::Hybrid(crate::native::HybridStack::with_frames(
                        hybrid_buf,
                    )),
                    Err((err, python_frames)) => {
                        tracing::trace!(
                            target: "chronon::unwinder::native",
                            error = %err,
                            "stack merge failed"
                        );
                        self.core.hybrid_buf = hybrid_buf;
                        // Record merge error only when no framehop error explains the failure
                        if framehop_error_kind.is_none() {
                            let (merge_kind, py_groups, eval_frames) = match &err {
                                crate::native::hybrid::MergeError::TooManyPythonFrames {
                                    python_groups,
                                    eval_frames,
                                } => (
                                    SampleErrorKind::MergeTooManyPythonFrames,
                                    *python_groups,
                                    *eval_frames,
                                ),
                                crate::native::hybrid::MergeError::TooFewPythonFrames {
                                    python_groups,
                                    eval_frames,
                                } => (
                                    SampleErrorKind::MergeTooFewPythonFrames,
                                    *python_groups,
                                    *eval_frames,
                                ),
                            };
                            self.core.stats.error_stats.record_with_log(merge_kind, || {
                                format!(
                                    "stack merge alignment failed: python_groups={py_groups}, native_eval_frames={eval_frames}"
                                )
                            });
                        }
                        let cause = match err {
                            crate::native::hybrid::MergeError::TooManyPythonFrames {
                                python_groups,
                                eval_frames,
                            } => MergeAlignmentCause::TooManyPythonFrames {
                                python_groups,
                                eval_frames,
                            },
                            crate::native::hybrid::MergeError::TooFewPythonFrames {
                                python_groups,
                                eval_frames,
                            } => MergeAlignmentCause::TooFewPythonFrames {
                                python_groups,
                                eval_frames,
                            },
                        };
                        NativeMergeResult::MergeFailed(python_frames, cause)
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
        if !self.core.debug_config.collect_stats {
            return Err(Error::StatisticsCollectionDisabled);
        }

        Ok(&self.core.stats)
    }

    /// Sample-error counters, available regardless of `collect_stats` since they are
    /// recorded on every error path and used for rate-limited debug logging.
    pub fn error_stats(&self) -> &crate::stats::SampleErrorStats {
        &self.core.stats.error_stats
    }

    /// Clean up all caches.
    pub fn cleanup(&mut self) {
        self.core.caches.cleanup_reusable();
    }

    fn thread_list_error(&mut self, error: LinkedListWalkError) -> Error {
        let kind = match error {
            LinkedListWalkError::Cycle { .. } => SampleErrorKind::ThreadListCycle,
            LinkedListWalkError::LimitExceeded { .. } => SampleErrorKind::ThreadListTooMany,
        };
        self.core
            .stats
            .error_stats
            .record_with_log(kind, || format!("invalid Python thread list: {error}"));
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
    fn precompute_cpu_state(&mut self, tstate_addr: ThreadStateAddr) -> Option<threads::CpuState> {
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
    fn unwind_native_only_thread(&mut self, tid: NativeThreadId) -> Result<Option<FrameList>> {
        let stopped = self.stop_thread(tid);
        let stopped_at = self.core.debug_config.collect_stats.then(Instant::now);
        let native_state = time_phase!(
            self.core.debug_config.collect_stats,
            self.core.stats.phase_timing.native_capture,
            self.capture_native_state(tid, stopped)
        );
        #[cfg(target_os = "macos")]
        let mut state = StoppedThreadState {
            stopped,
            native_state,
            stopped_at,
        };
        #[cfg(not(target_os = "macos"))]
        let state = StoppedThreadState {
            stopped,
            native_state,
            stopped_at,
        };

        #[cfg(target_os = "macos")]
        self.unwind_native_while_stopped(&mut state);

        let native_stack = match self
            .finish_thread_unwind(state)?
            .and_then(|state| self.unwind_native_stack(state))
            .map(|r| self.process_native_unwind_result(r))
        {
            Some(ProcessedNativeUnwind::Stack(stack)) if !stack.is_empty() => stack,
            Some(ProcessedNativeUnwind::Stack(_))
            | Some(ProcessedNativeUnwind::FatalTruncation)
            | Some(ProcessedNativeUnwind::ReadError)
            | None => return Ok(None),
        };

        let hybrid_frames: Vec<crate::native::HybridFrame> = native_stack
            .frames
            .into_iter()
            .map(crate::native::HybridFrame::Native)
            .collect();
        let hybrid_stack = crate::native::HybridStack::with_frames(hybrid_frames);
        Ok(Some(FrameList::from_hybrid(hybrid_stack)))
    }

    /// Sample pure native threads (not registered with Python's interpreter).
    ///
    /// These are threads created via `pthread_create`, `std::thread`, etc. that
    /// don't have a Python thread state.
    fn sample_native_only_threads<F>(&mut self, callback: &mut F) -> Result<()>
    where
        F: FnMut(ThreadInfo) -> Result<()>,
    {
        let os_threads = self.enumerate_os_threads()?;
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

        for thread in os_threads {
            let tid = thread.id;
            if self.core.caches.observed_thread(tid) {
                continue;
            }
            let mut status = threads::ThreadStatus::empty();
            if matches!(
                self.core.profiling_config.mode,
                ProfilingMode::Cpu | ProfilingMode::All
            ) {
                let cpu_state = {
                    #[cfg(target_os = "linux")]
                    {
                        threads::get_native_thread_status(self, tid)
                    }
                    #[cfg(target_os = "macos")]
                    {
                        threads::get_native_thread_status(self, thread.libproc_handle)
                    }
                    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                    {
                        threads::CpuState::Unknown
                    }
                };
                match cpu_state {
                    threads::CpuState::Running => status |= threads::ThreadStatus::ON_CPU,
                    threads::CpuState::Unknown
                        if self.core.profiling_config.mode == ProfilingMode::Cpu =>
                    {
                        status |= threads::ThreadStatus::UNKNOWN;
                    }
                    threads::CpuState::Idle | threads::CpuState::Unknown => {}
                }
            }

            if !should_include_thread_by_mode(
                status,
                self.core.profiling_config.mode,
                self.core.profiling_config.skip_non_matching_threads,
            ) {
                continue;
            }

            if let Some(frame_list) = self.unwind_native_only_thread(tid)? {
                if !frame_list.is_empty() {
                    self.core.caches.observe_thread(tid);
                    callback(ThreadInfo {
                        thread_id: tid,
                        status,
                        stack: frame_list,
                        incomplete_reason: None,
                        python_frame_locals: None,
                    })?;
                }
            }
        }

        Ok(())
    }

    /// Enumerate all OS-level threads for the target process.
    // Priority: core-file backends enumerate threads from ELF core notes;
    // live backends return empty and fall through to process controller or /proc.
    #[cfg(target_os = "linux")]
    fn enumerate_os_threads(&mut self) -> Result<Vec<OsThread>> {
        if let Some(capture) = self.core.native_capture.as_ref() {
            let tids = capture.thread_ids();
            if !tids.is_empty() {
                return Ok(tids.into_iter().map(|id| OsThread { id }).collect());
            }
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
    fn enumerate_os_threads(&mut self) -> Result<Vec<OsThread>> {
        let Some(controller) = self.process_controller_mut() else {
            return Ok(Vec::new());
        };
        let mut threads = Vec::new();
        for thread_act in controller.enumerate_threads()? {
            let info =
                crate::native::mach::get_thread_identifier(thread_act).map_err(|source| {
                    Error::NativeUnwind {
                        source: Box::new(source),
                    }
                })?;
            threads.push(OsThread {
                id: info.thread_id,
                libproc_handle: info.thread_handle,
            });
        }
        Ok(threads)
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
        let reason = IncompleteFrameWalkReason::BaseFrameNotReached {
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

    #[test]
    fn test_should_include_thread_by_mode_cpu() {
        let mode = ProfilingMode::Cpu;
        assert!(
            should_include_thread_by_mode(threads::ThreadStatus::ON_CPU, mode, true),
            "ON_CPU thread should be included in cpu mode"
        );
        assert!(
            !should_include_thread_by_mode(threads::ThreadStatus::empty(), mode, true),
            "idle thread should be excluded in cpu mode"
        );
        assert!(
            !should_include_thread_by_mode(threads::ThreadStatus::UNKNOWN, mode, true),
            "unknown CPU state should be excluded in cpu mode"
        );
    }
}
