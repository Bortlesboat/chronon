//! Process-specific unwinder implementation.
//!
//! This module contains the implementation of `RemoteUnwinder` for the `Process` type,
//! providing methods like `init()` and `get_stack_trace()`.

mod sampling_backend;

use std::time::Instant;

#[cfg(target_os = "macos")]
use super::remote::MacThreadSnapshot;
use super::remote::{Initialized, RemoteUnwinder, Uninitialized};
use crate::native::{NativeFramehopErrorKind, NativeUnwindStopReason};
use crate::python::stack::prefetch::{FrameReadBuffer, ThreadStateSnapshot};
use crate::python::stack::threads;
use crate::stats::SampleErrorKind;
#[cfg(test)]
use crate::types::frame::FrameList;
use crate::ThreadSelection;
use crate::{
    Error, ErrorContext, InterpreterResult, MergeAlignmentCause, ProcessMemory, Result, ThreadInfo,
    ThreadSample,
};
use chronon_process::capture::{CapturedState, ThreadCapture};
#[cfg(any(not(target_os = "macos"), test))]
use chronon_process::NativeThreadId;
use chronon_process::{Process, RemoteRead};
use chronon_python_engine::constants::{SIZEOF_INTERP_FRAME, SIZEOF_THREAD_STATE};
use chronon_python_engine::offsets::v312;
use chronon_python_engine::{
    FrameAddr, InterpreterStateAddr, RemoteInterpreterState, RemoteInterpreterStateReadSpec,
    ThreadStateAddr,
};

type NativeUnwindResult = std::result::Result<crate::native::NativeStack, Error>;

enum CapturedNativeState {
    Live(CapturedState),
    #[cfg(target_os = "macos")]
    RawUnwind(NativeUnwindResult),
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
            syscall_description: self
                .thread_info
                .syscall
                .as_ref()
                .and_then(|syscall| syscall.description.as_deref()),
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

    /// Initialize for a dump without loading native symbol maps up front.
    ///
    /// # Errors
    /// Returns an error if validating debug offsets or reading initial state fails.
    pub fn init_for_dump(
        mut self,
        selection: ThreadSelection,
    ) -> Result<RemoteUnwinder<Process, C, Initialized>> {
        self.defer_native_symbolization();
        self.init(selection)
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
                return Err(chronon_process::Error::ProcessNotFound { pid }.into());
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
        Ok(controller.detach_and_take_root_process_exit()?)
    }

    /// Nonblockingly resume stops already requested by this unwinder.
    #[cfg(target_os = "linux")]
    pub fn release_outstanding_stops(&mut self) -> Result<()> {
        if let Some(controller) = self.core.process_controller.as_mut() {
            controller.release_outstanding_stops()?;
        }
        Ok(())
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
                self.sample_native_only_threads(sink)?;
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
}
