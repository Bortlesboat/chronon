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
use crate::{InterpreterResult, Process, ProcessMemory, ThreadInfo};
use chronon_process::capture::ThreadCapture;
use chronon_process::{
    Error, ErrorContext, MergeAlignmentCause, NativeThreadId, RemoteRead, Result,
};
use chronon_python_engine::buffer::{
    get_member_address, get_member_i32, get_member_i64, get_member_u32, get_member_u64,
    RemoteStructReadSize,
};
use chronon_python_engine::constants::{
    INTERP_STATE_BUFFER_SIZE, SIZEOF_INTERP_FRAME, SIZEOF_THREAD_STATE,
};
use chronon_python_engine::offsets::{v312, PyDebugOffsets};
use chronon_python_engine::{
    FrameAddr, InterpreterStateAddr, ProfilingMode, PythonRuntime, ThreadSelection, ThreadStateAddr,
};

/// Maximum threads to prevent infinite loops from corrupted thread list.
const MAX_THREADS: usize = 4096;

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

fn required_interpreter_state_bytes(
    offsets: &PyDebugOffsets,
    runtime: PythonRuntime,
    gc_enabled: bool,
) -> usize {
    let interp = offsets.interpreter_state;
    let mut read_size = RemoteStructReadSize::new(interp.size, INTERP_STATE_BUFFER_SIZE);

    read_size
        .include::<i64>(interp.id)
        .include::<i32>(interp.gil_runtime_state_locked)
        .include::<usize>(interp.gil_runtime_state_holder)
        .include::<usize>(interp.threads_head)
        .include::<usize>(interp.next);

    if !v312::has_extended_code_object_generation(offsets) {
        read_size.include_optional::<u64>(interp.code_object_generation);
    }

    if runtime.should_check_tlbc_generation(offsets) {
        read_size.include::<u32>(interp.tlbc_generation);
    }

    if gc_enabled && offsets.gc.frame != 0 {
        read_size.include::<usize>(interp.gc + offsets.gc.frame);
    }
    if offsets.gc.collecting != 0 {
        read_size.include::<i32>(interp.gc + offsets.gc.collecting);
    }

    read_size.finish()
}

/// Parsed interpreter state from memory buffer.
/// This provides a clean abstraction over the raw memory layout.
#[derive(Debug)]
struct ParsedInterpreterState {
    interp_addr: InterpreterStateAddr,
    interpreter_id: i64,
    gc_frame: FrameAddr,
    gc_collecting: bool,
    gil_locked: bool,
    gil_holder_tstate: ThreadStateAddr,
    threads_head: ThreadStateAddr,
    next_interpreter: InterpreterStateAddr,
}

impl ParsedInterpreterState {
    /// Parse interpreter state from a memory buffer.
    // CPython offset values fit in usize on 64-bit platforms
    fn from_buffer(
        interp_addr: InterpreterStateAddr,
        buffer: &[u8],
        offsets: &PyDebugOffsets,
        gc_enabled: bool,
    ) -> Self {
        let gc_frame = if gc_enabled && offsets.gc.frame != 0 {
            let offset = offsets.interpreter_state.gc as usize + offsets.gc.frame as usize;
            FrameAddr::new(get_member_address(buffer, offset).as_usize())
        } else {
            FrameAddr::NULL
        };

        // Read gc.collecting - available in 3.13+ (global flag for all threads)
        let gc_collecting = if offsets.gc.collecting != 0 {
            let offset = offsets.interpreter_state.gc as usize + offsets.gc.collecting as usize;
            get_member_i32(buffer, offset) != 0
        } else {
            false
        };

        let interpreter_id = get_member_i64(buffer, offsets.interpreter_state.id as usize);

        let gil_locked_val = get_member_i32(
            buffer,
            offsets.interpreter_state.gil_runtime_state_locked as usize,
        );
        let gil_locked = gil_locked_val != 0;

        let gil_holder_tstate = if gil_locked {
            ThreadStateAddr::new(
                get_member_address(
                    buffer,
                    offsets.interpreter_state.gil_runtime_state_holder as usize,
                )
                .as_usize(),
            )
        } else {
            ThreadStateAddr::NULL
        };

        let threads_head = ThreadStateAddr::new(
            get_member_address(buffer, offsets.interpreter_state.threads_head as usize).as_usize(),
        );

        let next_interpreter = InterpreterStateAddr::new(
            get_member_address(buffer, offsets.interpreter_state.next as usize).as_usize(),
        );

        Self {
            interp_addr,
            interpreter_id,
            gc_frame,
            gc_collecting,
            gil_locked,
            gil_holder_tstate,
            threads_head,
            next_interpreter,
        }
    }

    /// Determine the starting thread state address based on unwinder configuration.
    fn get_starting_tstate<
        P: ProcessMemory,
        C: ThreadCapture,
        S: ControllerState,
        N: NativeState,
    >(
        &self,
        unwinder: &RemoteUnwinder<P, C, S, N>,
    ) -> Option<ThreadStateAddr> {
        if unwinder.profiling_config.only_active_thread {
            if !self.gil_locked {
                return None; // Skip this interpreter - no active thread
            }
            Some(self.gil_holder_tstate)
        } else if unwinder.tstate_addr.is_null() {
            Some(self.threads_head)
        } else {
            Some(unwinder.tstate_addr)
        }
    }

    /// Create a thread sample context for the given thread state address.
    fn make_thread_context(&self, tstate_addr: ThreadStateAddr) -> threads::ThreadSampleContext {
        threads::ThreadSampleContext {
            tstate_addr,
            gil_holder_tstate: self.gil_holder_tstate,
            gc_frame: self.gc_frame,
            gc_collecting: self.gc_collecting,
            interp_addr: self.interp_addr,
        }
    }
}

struct InterpreterSample {
    buffer: Vec<u8>,
    thread_snapshot: Option<ThreadStateSnapshot>,
}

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
            matches!(self.handle, Process::CoreFile(_))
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
        crate::validate_debug_offsets(&self.debug_offsets)?;

        self.profiling_config.only_active_thread = selection == ThreadSelection::OnlyActive;

        let all_threads = selection == ThreadSelection::AllThreads;
        let runtime_start_address = self.runtime_start_address;
        let (interpreter_addr, tstate_addr) =
            threads::populate_initial_state_data(all_threads, &mut self, runtime_start_address)?;
        self.interpreter_addr = interpreter_addr;
        self.tstate_addr = tstate_addr;

        if self.is_core_file() {
            // Core files are immutable, so the frame cache cannot safely write
            // `last_profiled_frame` markers back into thread state.
            self.disable_frame_cache();
        }

        if self.is_frame_cache_enabled() {
            let _ = crate::python::stack::frames::clear_last_profiled_frames(&mut self);
        }

        // Initialize process controller for blocking mode or native unwinding.
        // Core files never use a live controller.
        let needs_controller = self.profiling_config.blocking || self.native_config.enabled;

        #[cfg(target_os = "linux")]
        if needs_controller && !self.is_core_file() && self.process_controller_mut().is_none() {
            let pid = self.handle.pid();
            self.init_process_controller(pid).with_context(|| {
                format!("failed to initialize process controller for pid {pid}")
            })?;
        }

        #[cfg(target_os = "macos")]
        if needs_controller && self.process_controller_mut().is_none() {
            let pid = self.handle.pid();
            let task = self.handle.task();
            self.init_process_controller(pid, task).with_context(|| {
                format!("failed to initialize process controller for pid {pid}")
            })?;
        }

        // Convert to Initialized state using the helper in remote.rs
        Ok(self.into_state())
    }
}

/// What a single sample needs from the `seen_thread_ids` set.
#[derive(Clone, Copy)]
enum SeenThreadTracking {
    /// Pure-Python hot path: nobody reads the set, so skip populating it.
    Skip,
    /// Native filtering reads the set, but invalidation isn't due this pass.
    Track,
    /// Invalidation is due: populate the set, then prune the cache against it.
    Invalidate,
}

impl SeenThreadTracking {
    const fn tracks_threads(self) -> bool {
        matches!(self, Self::Track | Self::Invalidate)
    }

    const fn invalidates_cache(self) -> bool {
        matches!(self, Self::Invalidate)
    }
}

/// Core sampling methods only available on Initialized unwinders.
///
/// These methods require the unwinder to have been initialized via `init()`,
/// which is enforced at compile time through the `Initialized` typestate.
impl<C: ThreadCapture, N: NativeState> RemoteUnwinder<Process, C, Initialized, N> {
    /// Advance the frame-cache invalidation throttle.
    fn should_invalidate_frame_cache(&mut self) -> bool {
        self.frame_cache_mut()
            .is_some_and(super::super::cache::frame::FrameCache::should_run_invalidation)
    }

    /// Remove stale cache entries for threads not seen in the current sample.
    fn invalidate_frame_cache(&mut self) {
        let seen = std::mem::take(&mut self.seen_thread_ids);
        if let Some(cache) = self.frame_cache_mut() {
            cache.invalidate_stale(&seen);
        }
        self.seen_thread_ids = seen;
    }

    fn begin_seen_thread_tracking(&mut self) -> SeenThreadTracking {
        let tracking = if self.should_invalidate_frame_cache() {
            SeenThreadTracking::Invalidate
        } else if self.native_config.enabled && self.native_config.include_native_threads {
            SeenThreadTracking::Track
        } else {
            SeenThreadTracking::Skip
        };

        if tracking.tracks_threads() {
            self.seen_thread_ids.clear();
        }

        tracking
    }

    fn drain_controller_and_confirm_exit_hint(&mut self) -> Result<bool> {
        let Some(controller) = self.process_controller.as_mut() else {
            return Ok(false);
        };
        Ok(chronon_suspend::drain_and_confirm_exit(
            controller,
            &mut self.process_exit_watcher,
            self.handle.pid(),
        ))
    }

    /// Detach any Linux ptrace controller and return a root exit status it consumed.
    #[cfg(target_os = "linux")]
    pub fn detach_and_take_root_process_exit(&mut self) -> Option<chronon_suspend::ProcessExit> {
        let controller = self.process_controller.as_mut()?;
        controller.detach_and_take_root_process_exit()
    }

    /// macOS does not consume spawned child wait statuses through this unwinder.
    #[cfg(not(target_os = "linux"))]
    pub fn detach_and_take_root_process_exit(&mut self) -> Option<chronon_suspend::ProcessExit> {
        self.process_controller
            .as_mut()
            .and_then(chronon_suspend::ProcessController::detach_and_take_root_process_exit)
    }

    /// Collect stack traces from all Python threads.
    ///
    /// # Errors
    /// Returns an error if reading interpreter or thread state from remote memory fails.
    pub fn get_stack_trace(&mut self) -> Result<Vec<InterpreterResult>> {
        stats_do!(self.debug_config.collect_stats, {
            self.stats.total_samples += 1;
        });

        if self.drain_controller_and_confirm_exit_hint()? {
            let pid = self.handle.pid();
            return Err(Error::ProcessNotFound(format!(
                "process {pid} exited after tracked threads were exhausted"
            )));
        }

        chronon_process::debug_log!(
            "Interpreter address",
            "interpreter_addr = 0x{:x}",
            self.interpreter_addr.as_usize()
        );

        self.maybe_refresh_native_modules();
        let tracking = self.begin_seen_thread_tracking();
        self.seen_interpreters.clear();

        let mut results: Vec<InterpreterResult> = Vec::new();
        let mut current_interpreter = self.interpreter_addr;
        // Only track the seen set when sweeping every interpreter; targeted
        // single-thread profiling visits one and would otherwise prune the rest.
        let full_sweep = self.tstate_addr.is_null();

        while !current_interpreter.is_null() {
            if full_sweep {
                self.seen_interpreters.insert(current_interpreter);
            }
            let (interp_result, next_interp, should_break) =
                self.process_single_interpreter(current_interpreter, tracking)?;

            if let Some(result) = interp_result {
                results.push(result);
            }

            if should_break {
                break;
            }
            current_interpreter = next_interp;
        }

        if full_sweep {
            self.prune_stale_interpreter_tstates();
        }

        if self.native_config.enabled && self.native_config.include_native_threads {
            let mut native_only_threads = Vec::new();
            self.sample_native_only_threads(&mut |thread_id, frame_list, status| {
                native_only_threads.push(ThreadInfo {
                    thread_id: NativeThreadId::new(thread_id),
                    status,
                    stack: crate::stack::Stack::from_frame_list(frame_list),
                    incomplete_reason: None,
                    python_frame_locals: None,
                });
                Ok(())
            })?;

            if !native_only_threads.is_empty() {
                if let Some(first_result) = results.first_mut() {
                    first_result.threads.extend(native_only_threads);
                } else {
                    results.push(InterpreterResult {
                        interpreter_id: -1,
                        threads: native_only_threads,
                    });
                }
            }
        }

        if tracking.invalidates_cache() {
            self.invalidate_frame_cache();
        }

        Ok(results)
    }

    /// Process a single interpreter: read state, update caches, collect threads.
    /// Returns (Option<InterpreterResult>, `next_interpreter_addr`, `should_break`).
    fn process_single_interpreter(
        &mut self,
        interp_addr: InterpreterStateAddr,
        tracking: SeenThreadTracking,
    ) -> Result<(Option<InterpreterResult>, InterpreterStateAddr, bool)> {
        let InterpreterSample {
            buffer,
            thread_snapshot,
        } = self.read_interpreter_for_sample(interp_addr)?;
        let parsed = ParsedInterpreterState::from_buffer(
            interp_addr,
            &buffer,
            &self.debug_offsets,
            self.python_config.gc,
        );
        let code_object_generation = self.read_code_object_generation(interp_addr, &buffer)?;
        self.update_caches_from_interpreter(code_object_generation, &buffer);
        // Buffer no longer needed; return it to the reusable scratch slot.
        self.interpreter_scratch = buffer;

        let Some(starting_tstate) = parsed.get_starting_tstate(self) else {
            self.forget_tstate_for_interpreter(parsed.interp_addr);
            return Ok((None, parsed.next_interpreter, false));
        };
        self.remember_tstate_for_interpreter(parsed.interp_addr, starting_tstate);

        let threads = self.collect_threads_for_interpreter(
            &parsed,
            starting_tstate,
            thread_snapshot,
            tracking,
        )?;

        let result = InterpreterResult {
            interpreter_id: parsed.interpreter_id,
            threads,
        };

        let should_break = !self.tstate_addr.is_null();

        Ok((Some(result), parsed.next_interpreter, should_break))
    }

    fn read_interpreter_for_sample(
        &mut self,
        addr: InterpreterStateAddr,
    ) -> Result<InterpreterSample> {
        let read_size = required_interpreter_state_bytes(
            &self.debug_offsets,
            self.runtime,
            self.python_config.gc,
        );

        // Take the reusable scratch buffer off the struct so that &mut self
        // methods can be called freely below; the caller is responsible for
        // returning it via self.interpreter_scratch = buffer.
        let mut scratch = std::mem::take(&mut self.interpreter_scratch);
        scratch.resize(read_size, 0);

        if let Some((predicted_tstate, predicted_frame)) = self.interpreter_read_prediction(addr) {
            if let Some(read) = self.try_read_interpreter_with_prediction(
                addr,
                read_size,
                predicted_tstate,
                predicted_frame,
                &mut scratch,
            )? {
                return Ok(read);
            }
        }

        self.handle
            .read(addr.as_remote(), &mut scratch)
            .with_context(|| {
                format!(
                    "failed to read interpreter state at 0x{:x}",
                    addr.as_usize()
                )
            })?;
        Ok(InterpreterSample {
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
        read_size: usize,
        predicted_tstate: ThreadStateAddr,
        predicted_frame: Option<FrameAddr>,
        interpreter_buffer: &mut Vec<u8>,
    ) -> Result<Option<InterpreterSample>> {
        let thread_state_read = self.thread_state_read_spec;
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
                self.handle.read_vectored(&mut reads).is_ok()
            };
            if read_succeeded {
                self.stats.memory_reads += 3;
                self.stats.memory_bytes_read +=
                    (read_size + thread_read_len + SIZEOF_INTERP_FRAME) as u64;
                let thread_snapshot = ThreadStateSnapshot::from_buffers(
                    predicted_tstate,
                    thread_buffer,
                    thread_state_read,
                    Some(FrameReadBuffer::new(frame_addr, frame_buffer)),
                    &self.debug_offsets,
                );
                // Move the scratch buffer into the sample; caller returns it.
                let buf = std::mem::take(interpreter_buffer);
                return Ok(Some(InterpreterSample {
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
            self.handle.read_vectored(&mut reads).is_ok()
        };
        if !read_succeeded {
            // Return the scratch buffer to the struct since we won't be
            // returning it via InterpreterSample.
            self.interpreter_scratch = std::mem::take(interpreter_buffer);
            return Ok(None);
        }

        self.stats.memory_reads += 2;
        self.stats.memory_bytes_read += (read_size + thread_read_len) as u64;
        let thread_snapshot = ThreadStateSnapshot::from_buffers(
            predicted_tstate,
            thread_buffer,
            thread_state_read,
            None,
            &self.debug_offsets,
        );
        let buf = std::mem::take(interpreter_buffer);
        Ok(Some(InterpreterSample {
            buffer: buf,
            thread_snapshot: Some(thread_snapshot),
        }))
    }

    fn read_code_object_generation(
        &mut self,
        interp_addr: InterpreterStateAddr,
        buffer: &[u8],
    ) -> Result<u64> {
        let generation_offset = self.debug_offsets.interpreter_state.code_object_generation;
        if generation_offset == 0 {
            return Ok(0);
        }
        if v312::has_extended_code_object_generation(&self.debug_offsets) {
            let generation =
                v312::read_code_object_generation(&self.handle, interp_addr, &self.debug_offsets)?;
            self.stats.memory_reads += 1;
            self.stats.memory_bytes_read += std::mem::size_of::<u64>() as u64;
            return Ok(generation);
        }
        Ok(get_member_u64(buffer, generation_offset as usize))
    }

    /// Update code object and TLBC caches based on generation counters.
    // CPython offset values fit in usize on 64-bit platforms
    fn update_caches_from_interpreter(&mut self, code_object_generation: u64, buffer: &[u8]) {
        self.check_code_object_generation(code_object_generation);

        if self
            .runtime
            .should_check_tlbc_generation(&self.debug_offsets)
        {
            let tlbc_gen = get_member_u32(
                buffer,
                self.debug_offsets.interpreter_state.tlbc_generation as usize,
            );
            self.check_tlbc_generation(tlbc_gen);
        }
    }

    fn collect_threads_for_interpreter(
        &mut self,
        parsed: &ParsedInterpreterState,
        starting_tstate: ThreadStateAddr,
        mut thread_snapshot: Option<ThreadStateSnapshot>,
        tracking: SeenThreadTracking,
    ) -> Result<Vec<ThreadInfo>> {
        let mut threads = Vec::new();
        let mut current_tstate = starting_tstate;
        let mut thread_count: usize = 0;

        while !current_tstate.is_null() {
            let prev_tstate = current_tstate;
            let thread_snapshot =
                take_matching_thread_snapshot(&mut thread_snapshot, current_tstate);
            let unwind_result = self.unwind_thread_complete(
                parsed.make_thread_context(current_tstate),
                thread_snapshot,
            )?;

            if let Some(thread_info) = unwind_result.thread_info {
                if tracking.tracks_threads() {
                    self.seen_thread_ids.insert(thread_info.thread_id.as_u64());
                }
                threads.push(thread_info);
            }

            current_tstate = unwind_result.next_tstate;
            thread_count += 1;

            if self.check_thread_list_health(current_tstate, prev_tstate, thread_count)? {
                break;
            }
        }

        Ok(threads)
    }

    /// Unwind a single thread, capturing both Python and native frames together.
    ///
    /// - `--blocking`: suspend -> unwind Python -> resume
    /// - `--native`: suspend -> capture native -> unwind Python + raw native -> resume -> merge
    fn unwind_thread_complete(
        &mut self,
        ctx: threads::ThreadSampleContext,
        thread_snapshot: Option<ThreadStateSnapshot>,
    ) -> Result<threads::ThreadUnwindResult> {
        if !self.needs_thread_suspension() {
            return time_phase!(
                self.debug_config.collect_stats,
                self.stats.phase_timing.python_unwind,
                threads::unwind_stack_for_thread(self, ctx, None, thread_snapshot)
            );
        }

        let cpu_state = self.precompute_cpu_state(ctx.tstate_addr);
        let state = self.prepare_thread_for_unwind(ctx.tstate_addr)?;

        #[cfg(target_os = "macos")]
        let mut state = state;
        let unwind_result = time_phase!(
            self.debug_config.collect_stats,
            self.stats.phase_timing.python_unwind,
            threads::unwind_stack_for_thread(self, ctx, cpu_state, None)
        );
        #[cfg(target_os = "macos")]
        self.unwind_native_while_stopped(&mut state);
        let native_state = self.finish_thread_unwind(state);
        let mut unwind_result = unwind_result?;

        if let (Some(native_state), Some(ref mut thread_info)) =
            (native_state, &mut unwind_result.thread_info)
        {
            let Some(native_stack) = self.unwind_native_stack(native_state) else {
                return Ok(unwind_result);
            };
            self.merge_native_stack(thread_info, native_stack)?;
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
            &self.handle,
            tstate_addr,
            &self.debug_offsets,
        )?;
        let tid = ts.native_thread_id();
        if !threads::has_usable_native_thread_id(tid) {
            tracing::trace!(
                target: "chronon::unwinder::python",
                tstate = format_args!("{:#x}", tstate_addr.as_usize()),
                tid,
                "skipping Python thread state with unusable native tid"
            );
            return Ok(None);
        }
        Ok(Some(NativeThreadId::from(tid)))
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

            let tid_i32 = tid.as_u64() as i32;

            if let Some(controller) = self.process_controller.as_mut() {
                let result = time_phase!(
                    self.debug_config.collect_stats,
                    self.stats.phase_timing.suspend_control,
                    controller.stop_thread(tid_i32)
                );
                match result {
                    Ok(token) => return Some(token),
                    Err(Error::ProcessNotFound(_)) => {
                        // Thread exited between enumeration and stop —
                        // normal race condition, not actionable by the user.
                        tracing::trace!(
                            target: "chronon::ptrace::thread",
                            tid = tid_i32,
                            "thread exited before native unwinding"
                        );
                        return None;
                    }
                    Err(e) => {
                        tracing::warn!(
                            target: "chronon::ptrace::thread",
                            tid = tid_i32,
                            "failed to stop thread for native unwinding: {e}"
                        );
                        return None;
                    }
                }
            }

            if self.native_config.enabled || self.profiling_config.blocking {
                tracing::warn!(
                    target: "chronon::unwinder::native",
                    "native/blocking profiling requires process controller but it was not initialized"
                );
            }

            None
        }

        #[cfg(target_os = "macos")]
        {
            let collect_stats = self.debug_config.collect_stats;

            // Find thread_act for this thread_id
            let Some(controller) = self.process_controller_mut() else {
                if self.native_config.enabled || self.profiling_config.blocking {
                    tracing::warn!(
                        target: "chronon::unwinder::native",
                        "native/blocking profiling requires process controller but it was not initialized"
                    );
                }
                return None;
            };

            // Find thread_act matching the thread_id
            let thread_acts = controller.enumerate_threads();
            let thread_act = crate::native::mach::find_thread_act(&thread_acts, tid.as_u64())?;

            let result = time_phase!(
                collect_stats,
                self.stats.phase_timing.suspend_control,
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
    #[cfg(target_os = "linux")]
    fn resume_thread(
        &mut self,
        stopped: chronon_suspend::ThreadStopped,
    ) -> Option<chronon_suspend::ThreadResumed> {
        if let Some(controller) = self.process_controller.as_mut() {
            let result = time_phase!(
                self.debug_config.collect_stats,
                self.stats.phase_timing.suspend_control,
                controller.continue_thread(stopped, None)
            );
            match result {
                Ok(token) => return Some(token),
                Err(e) => tracing::warn!(
                    target: "chronon::ptrace::thread",
                    tid = stopped.tid(),
                    "failed to resume thread: {e}"
                ),
            }
        }
        None
    }

    /// Resume a stopped thread.
    #[cfg(target_os = "macos")]
    fn resume_thread(
        &mut self,
        stopped: chronon_suspend::ThreadStopped,
    ) -> Option<chronon_suspend::ThreadResumed> {
        let collect_stats = self.debug_config.collect_stats;
        let controller = self.process_controller_mut()?;
        let result = time_phase!(
            collect_stats,
            self.stats.phase_timing.suspend_control,
            controller.continue_thread(stopped, None)
        );

        match result {
            Ok(token) => Some(token),
            Err(e) => {
                tracing::warn!(
                    target: "chronon::mach::thread",
                    tid = stopped.tid(),
                    "failed to resume thread: {e}"
                );
                None
            }
        }
    }

    /// Capture native state for a thread (assumes thread is already suspended).
    fn capture_native_state(
        &self,
        tid: NativeThreadId,
        stopped: Option<chronon_suspend::ThreadStopped>,
    ) -> Option<CapturedNativeState> {
        let capture = self.native_capture.as_ref()?;
        #[cfg(target_os = "linux")]
        let result = if self.is_core_file() {
            capture.capture_inner(tid).map(CapturedNativeState::Core)
        } else {
            stopped
                .and_then(|token| LiveNativeCapture::capture(capture, token))
                .map(CapturedNativeState::Live)
        };

        #[cfg(target_os = "macos")]
        let result = stopped
            .and_then(|token| {
                // macOS stop tokens carry Mach thread_act values, so capture lookup
                // must continue using the real native tid read from Python state.
                LiveNativeCapture::<CapturedWhileStopped>::capture_for_tid(capture, tid, token)
            })
            .map(CapturedNativeState::Live);

        if result.is_none() {
            self.stats
                .error_stats
                .record_with_log(SampleErrorKind::NativeRegisterCapture, || {
                    format!("native register capture failed for tid {tid}")
                });
        }
        result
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
        let stopped_at = self.debug_config.collect_stats.then(Instant::now);
        let native_state = if self.native_config.enabled {
            time_phase!(
                self.debug_config.collect_stats,
                self.stats.phase_timing.native_capture,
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
            self.debug_config.collect_stats,
            self.stats.phase_timing.native_unwind,
            {
                match self.native_unwinder_opt_mut() {
                    Some(unwinder) => unwinder.unwind_while_stopped(&mut capture),
                    None => Err(Error::RuntimeError(
                        "native unwinder unavailable during macOS native unwind".to_string(),
                    )),
                }
            }
        );

        state.native_state = Some(CapturedNativeState::RawUnwind(unwind_result));
    }

    /// Resume a thread after unwinding. Must be called even if unwinding failed.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn finish_thread_unwind(&mut self, state: StoppedThreadState) -> Option<ReadyNativeState> {
        let StoppedThreadState {
            stopped,
            native_state,
            stopped_at,
        } = state;

        if let Some(stopped) = stopped {
            let resumed = self.resume_thread(stopped);
            if let Some(stopped_at) = stopped_at {
                self.stats.target_stop_time += stopped_at.elapsed();
            }
            let resumed = resumed?;
            return match native_state {
                Some(CapturedNativeState::Live(capture)) => capture
                    .after_resume(resumed)
                    .ok()
                    .map(ReadyNativeState::Live),
                #[cfg(target_os = "macos")]
                Some(CapturedNativeState::RawUnwind(unwind_result)) => {
                    Some(ReadyNativeState::RawUnwind(unwind_result))
                }
                #[cfg(target_os = "linux")]
                Some(CapturedNativeState::Core(capture)) => Some(ReadyNativeState::Core(capture)),
                None => None,
            };
        }
        native_state.map(|capture| match capture {
            CapturedNativeState::Live(_) => unreachable!("live native capture requires stop token"),
            #[cfg(target_os = "macos")]
            CapturedNativeState::RawUnwind(unwind_result) => {
                ReadyNativeState::RawUnwind(unwind_result)
            }
            #[cfg(target_os = "linux")]
            CapturedNativeState::Core(capture) => ReadyNativeState::Core(capture),
        })
    }

    /// Resume a thread after unwinding (no-op on unsupported platforms).
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn finish_thread_unwind(&mut self, state: StoppedThreadState) -> Option<ReadyNativeState> {
        let StoppedThreadState { native_state, .. } = state;
        let _ = native_state;
        None
    }

    /// Check if thread suspension is needed for unwinding.
    fn needs_thread_suspension(&self) -> bool {
        self.native_config.enabled || self.profiling_config.blocking
    }

    fn unwind_live_native_stack(
        &mut self,
        mut capture: LiveNativeCapture<ReadyToUnwind>,
    ) -> Option<NativeUnwindResult> {
        let collect_stats = self.debug_config.collect_stats;
        let unwinder = self.native_unwinder_opt_mut()?;
        let raw_result = time_phase!(
            collect_stats,
            self.stats.phase_timing.native_unwind,
            unwinder.unwind_live_raw(&mut capture)
        );
        if let Some(native_capture) = self.native_capture.as_ref() {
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
                #[cfg(target_os = "linux")]
                ReadyNativeState::Core(_) => {
                    unreachable!("linux core capture is not used on macOS")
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
                    let mut read_fn = capture.stack.as_read_fn();
                    let collect_stats = self.debug_config.collect_stats;
                    let unwinder = self.native_unwinder_opt_mut()?;
                    let unwind_result = time_phase!(
                        collect_stats,
                        self.stats.phase_timing.native_unwind,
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
        let collect_stats = self.debug_config.collect_stats;
        let Some(unwinder) = self.native_unwinder_opt_mut() else {
            return stack;
        };
        time_phase!(
            collect_stats,
            self.stats.phase_timing.symbolization,
            unwinder.symbolize_stack(stack)
        )
    }

    fn process_native_unwind_result(
        &mut self,
        unwind_result: NativeUnwindResult,
    ) -> ProcessedNativeUnwind {
        match unwind_result {
            Err(e) => {
                self.stats
                    .error_stats
                    .record_with_log(SampleErrorKind::NativeStackRead, || {
                        format!("native stack read failed: {e}")
                    });
                ProcessedNativeUnwind::ReadError
            }
            Ok(native_stack) => {
                if let Some(kind) = native_stack.framehop_error_kind() {
                    let truncated = is_fatal_native_truncation(Some(kind));
                    self.stats.error_stats.record_with_log(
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
                let mut hybrid_buf = std::mem::take(&mut self.hybrid_buf);
                let merge_result = time_phase!(
                    self.debug_config.collect_stats,
                    self.stats.phase_timing.merge,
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
                        self.hybrid_buf = hybrid_buf;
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
                            self.stats.error_stats.record_with_log(merge_kind, || {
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

    /// Merge native stack frames into thread info.
    fn merge_native_stack(
        &mut self,
        thread_info: &mut ThreadInfo,
        native_stack: NativeUnwindResult,
    ) -> Result<()> {
        let python_frames: Vec<crate::types::frame::FrameInfo> = thread_info
            .stack
            .iter()
            .filter_map(|f| f.as_python().cloned())
            .collect();
        match self.merge_with_native(python_frames, native_stack) {
            NativeMergeResult::Hybrid(hybrid_stack) => {
                thread_info.stack = crate::stack::Stack::from(hybrid_stack);
                Ok(())
            }
            NativeMergeResult::PythonOnly(_) => Ok(()),
            NativeMergeResult::MergeFailed(_, _) if self.is_core_file() => Ok(()),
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
        if !self.debug_config.collect_stats {
            return Err(Error::RuntimeError(
                "Statistics collection was not enabled. Create RemoteUnwinder with collect_stats=true to collect statistics.".to_string(),
            ));
        }

        Ok(&self.stats)
    }

    /// Sample-error counters, available regardless of `collect_stats` since they are
    /// recorded on every error path and used for rate-limited debug logging.
    pub fn error_stats(&self) -> &crate::stats::SampleErrorStats {
        &self.stats.error_stats
    }

    /// Clean up all caches.
    pub fn cleanup(&mut self) {
        self.code_object_cache_mut().clear();
        if let Some(cache) = self.frame_cache_mut() {
            cache.clear();
        }
        if let Some(cache) = self.tlbc_cache_mut() {
            cache.clear();
        }
    }

    /// Check thread list health: detect cycles and excessive thread counts.
    ///
    /// Returns `Ok(true)` if iteration should stop (single thread mode),
    /// `Ok(false)` to continue, or `Err` if corruption detected.
    fn check_thread_list_health(
        &mut self,
        current_tstate: ThreadStateAddr,
        prev_tstate: ThreadStateAddr,
        thread_count: usize,
    ) -> Result<bool> {
        if current_tstate == prev_tstate {
            self.stats.error_stats.record_with_log(
                SampleErrorKind::ThreadListCycle,
                || {
                    format!(
                        "thread list cycle: tstate 0x{:x} self-references at thread #{thread_count}",
                        current_tstate.as_usize(),
                    )
                },
            );
            return Err(Error::RuntimeError(
                "Thread list cycle detected (corrupted remote memory)".to_string(),
            ));
        }

        if thread_count > MAX_THREADS {
            self.stats
                .error_stats
                .record_with_log(SampleErrorKind::ThreadListTooMany, || {
                    format!(
                        "thread list exceeded MAX_THREADS={MAX_THREADS} (observed {thread_count})"
                    )
                });
            return Err(Error::RuntimeError(format!(
                "Too many threads ({thread_count}) - possible corrupted thread list"
            )));
        }

        Ok(!self.tstate_addr.is_null() || self.profiling_config.only_active_thread)
    }

    /// Stream stack traces without allocating `Vec<ThreadInfo>`.
    ///
    /// This is the zero-allocation API for high-frequency sampling. The callback
    /// receives each thread's `FrameList` and `ThreadStatus` directly, which can write
    /// to a pre-allocated String buffer without any intermediate allocations.
    ///
    /// # Errors
    /// Returns an error if reading thread/frame state fails or the callback returns an error.
    pub fn for_each_thread_stack<F>(&mut self, mut callback: F) -> Result<()>
    where
        F: FnMut(u64, &FrameList, threads::ThreadStatus) -> Result<()>,
    {
        stats_do!(self.debug_config.collect_stats, {
            self.stats.total_samples += 1;
        });

        if self.drain_controller_and_confirm_exit_hint()? {
            let pid = self.handle.pid();
            return Err(Error::ProcessNotFound(format!(
                "process {pid} exited after tracked threads were exhausted"
            )));
        }

        self.maybe_refresh_native_modules();
        let tracking = self.begin_seen_thread_tracking();
        self.seen_interpreters.clear();

        let mut current_interpreter = self.interpreter_addr;
        // Only track the seen set when sweeping every interpreter; targeted
        // single-thread profiling visits one and would otherwise prune the rest.
        let full_sweep = self.tstate_addr.is_null();

        while !current_interpreter.is_null() {
            if full_sweep {
                self.seen_interpreters.insert(current_interpreter);
            }
            let InterpreterSample {
                buffer,
                mut thread_snapshot,
            } = self.read_interpreter_for_sample(current_interpreter)?;
            let parsed = ParsedInterpreterState::from_buffer(
                current_interpreter,
                &buffer,
                &self.debug_offsets,
                self.python_config.gc,
            );

            let code_object_generation =
                self.read_code_object_generation(current_interpreter, &buffer)?;
            self.update_caches_from_interpreter(code_object_generation, &buffer);
            // Buffer no longer needed; return it to the reusable scratch slot.
            self.interpreter_scratch = buffer;

            let Some(starting_tstate) = parsed.get_starting_tstate(self) else {
                self.forget_tstate_for_interpreter(parsed.interp_addr);
                current_interpreter = parsed.next_interpreter;
                continue;
            };
            self.remember_tstate_for_interpreter(parsed.interp_addr, starting_tstate);

            // Stream threads without collecting into Vec
            let mut current_tstate = starting_tstate;
            let mut thread_count: usize = 0;

            while !current_tstate.is_null() {
                let prev_tstate = current_tstate;
                let thread_snapshot =
                    take_matching_thread_snapshot(&mut thread_snapshot, current_tstate);

                let (frame_list, next_tstate, thread_id, status) = self.unwind_thread_frames_only(
                    parsed.make_thread_context(current_tstate),
                    thread_snapshot,
                )?;

                // Track every Python thread we traversed, even if filtered out or frame-less,
                // so native-only sampling doesn't re-emit it as a pure native thread.
                if tracking.tracks_threads() && thread_id != 0 {
                    self.seen_thread_ids.insert(thread_id);
                }

                // Defensive invariant: never emit a thread that doesn't match mode.
                if self.profiling_config.skip_non_matching_threads
                    && status.should_skip(self.profiling_config.mode)
                {
                    current_tstate = next_tstate;
                    thread_count += 1;

                    if self.check_thread_list_health(current_tstate, prev_tstate, thread_count)? {
                        break;
                    }
                    continue;
                }

                if !frame_list.is_empty() {
                    callback(thread_id, &frame_list, status)?;
                }

                current_tstate = next_tstate;
                thread_count += 1;

                if self.check_thread_list_health(current_tstate, prev_tstate, thread_count)? {
                    break;
                }
            }

            if !self.tstate_addr.is_null() {
                break;
            }
            current_interpreter = parsed.next_interpreter;
        }

        if full_sweep {
            self.prune_stale_interpreter_tstates();
        }

        // Sample pure native threads (not registered with Python) if enabled
        if self.native_config.enabled && self.native_config.include_native_threads {
            self.sample_native_only_threads(&mut |thread_id, frame_list, status| {
                callback(thread_id, &frame_list, status)
            })?;
        }

        if tracking.invalidates_cache() {
            self.invalidate_frame_cache();
        }

        Ok(())
    }

    /// Unwind a thread and return just the `FrameList` (no `ThreadInfo` allocation).
    fn unwind_thread_frames_only(
        &mut self,
        ctx: threads::ThreadSampleContext,
        thread_snapshot: Option<ThreadStateSnapshot>,
    ) -> Result<(FrameList, ThreadStateAddr, u64, threads::ThreadStatus)> {
        if !self.needs_thread_suspension() {
            return time_phase!(
                self.debug_config.collect_stats,
                self.stats.phase_timing.python_unwind,
                threads::unwind_frames_only(self, ctx, None, thread_snapshot)
            );
        }

        let cpu_state = self.precompute_cpu_state(ctx.tstate_addr);
        let state = self.prepare_thread_for_unwind(ctx.tstate_addr)?;

        #[cfg(target_os = "macos")]
        let mut state = state;
        let unwind_result = time_phase!(
            self.debug_config.collect_stats,
            self.stats.phase_timing.python_unwind,
            threads::unwind_frames_only(self, ctx, cpu_state, None)
        );
        #[cfg(target_os = "macos")]
        self.unwind_native_while_stopped(&mut state);
        let native_state = self.finish_thread_unwind(state);
        let (frame_list, next_tstate, thread_id, status) = unwind_result?;

        // Respect mode filtering before native merge: a filtered-out Python thread
        // must not reappear as native-only through merge_with_native().
        if self.profiling_config.skip_non_matching_threads
            && status.should_skip(self.profiling_config.mode)
        {
            return Ok((FrameList::new(), next_tstate, thread_id, status));
        }

        let frame_list = match native_state.and_then(|state| self.unwind_native_stack(state)) {
            Some(native_stack) => self.merge_native_to_frame_list(frame_list, native_stack)?,
            None => frame_list,
        };

        Ok((frame_list, next_tstate, thread_id, status))
    }

    /// Read CPU state before suspension so cpu-mode filtering reflects the live scheduler state.
    fn precompute_cpu_state(&mut self, tstate_addr: ThreadStateAddr) -> Option<threads::CpuState> {
        if !matches!(
            self.profiling_config.mode,
            ProfilingMode::Cpu | ProfilingMode::All
        ) {
            return None;
        }

        let ts = chronon_python_engine::RemoteThreadState::read(
            &self.handle,
            tstate_addr,
            &self.debug_offsets,
        )
        .ok()?;
        let tid = ts.native_thread_id();
        let pthread_id = ts.thread_id();

        if tid <= 0 {
            return Some(threads::CpuState::Unknown);
        }

        // Use a single pre-stop scheduler read here. A second immediate read in
        // this hot path does not improve classification and only adds overhead.
        Some(threads::get_thread_status(
            self,
            tid as u64,
            pthread_id as u64,
        ))
    }

    /// Merge native frames with Python frames, returning as `FrameList`.
    fn merge_native_to_frame_list(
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

    /// Unwind a native-only thread (no Python frames).
    fn unwind_native_only_thread(&mut self, tid: NativeThreadId) -> Option<FrameList> {
        let stopped = self.stop_thread(tid);
        let stopped_at = self.debug_config.collect_stats.then(Instant::now);
        let native_state = time_phase!(
            self.debug_config.collect_stats,
            self.stats.phase_timing.native_capture,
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
            .finish_thread_unwind(state)
            .and_then(|state| self.unwind_native_stack(state))
            .map(|r| self.process_native_unwind_result(r))
        {
            Some(ProcessedNativeUnwind::Stack(stack)) if !stack.is_empty() => stack,
            Some(ProcessedNativeUnwind::Stack(_))
            | Some(ProcessedNativeUnwind::FatalTruncation)
            | Some(ProcessedNativeUnwind::ReadError)
            | None => return None,
        };

        let hybrid_frames: Vec<crate::native::HybridFrame> = native_stack
            .frames
            .into_iter()
            .map(crate::native::HybridFrame::Native)
            .collect();
        let hybrid_stack = crate::native::HybridStack::with_frames(hybrid_frames);
        Some(FrameList::from_hybrid(hybrid_stack))
    }

    /// Sample pure native threads (not registered with Python's interpreter).
    ///
    /// These are threads created via `pthread_create`, `std::thread`, etc. that
    /// don't have a Python thread state.
    fn sample_native_only_threads<F>(&mut self, callback: &mut F) -> Result<()>
    where
        F: FnMut(u64, FrameList, threads::ThreadStatus) -> Result<()>,
    {
        let all_tids = self.enumerate_os_threads();
        if all_tids.is_empty() {
            return Ok(());
        }

        let total_threads = all_tids.len();
        let python_thread_count = self.seen_thread_ids.len();
        let native_only_count = all_tids
            .iter()
            .filter(|tid| !self.seen_thread_ids.contains(tid))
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

        for tid in all_tids {
            if self.seen_thread_ids.contains(&tid) {
                continue;
            }
            let mut status = threads::ThreadStatus::empty();
            if matches!(
                self.profiling_config.mode,
                ProfilingMode::Cpu | ProfilingMode::All
            ) {
                match threads::get_thread_status(self, tid, tid) {
                    threads::CpuState::Running => status |= threads::ThreadStatus::ON_CPU,
                    threads::CpuState::Unknown
                        if self.profiling_config.mode == ProfilingMode::Cpu =>
                    {
                        status |= threads::ThreadStatus::UNKNOWN;
                    }
                    threads::CpuState::Idle | threads::CpuState::Unknown => {}
                }
            }

            if !should_include_thread_by_mode(
                status,
                self.profiling_config.mode,
                self.profiling_config.skip_non_matching_threads,
            ) {
                continue;
            }

            if let Some(frame_list) = self.unwind_native_only_thread(NativeThreadId::new(tid)) {
                if !frame_list.is_empty() {
                    self.seen_thread_ids.insert(tid);
                    callback(tid, frame_list, status)?;
                }
            }
        }

        Ok(())
    }

    /// Enumerate all OS-level threads for the target process.
    // Priority: core-file backends enumerate threads from ELF core notes;
    // live backends return empty and fall through to process controller or /proc.
    #[cfg(target_os = "linux")]
    fn enumerate_os_threads(&mut self) -> Vec<u64> {
        if let Some(capture) = self.native_capture.as_ref() {
            let tids = capture.thread_ids();
            if !tids.is_empty() {
                return tids.into_iter().map(|tid| tid.as_u64()).collect();
            }
        }

        if let Some(controller) = self.process_controller_mut() {
            controller
                .enumerate_threads()
                .unwrap_or_default()
                .into_iter()
                .map(|tid| tid as u64)
                .collect()
        } else {
            // Fallback: read /proc/PID/task directly
            let task_path = format!("/proc/{}/task", self.handle.pid());
            std::fs::read_dir(&task_path)
                .into_iter()
                .flatten()
                .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<u64>().ok())
                .collect()
        }
    }

    /// Enumerate all OS-level threads for the target process.
    #[cfg(target_os = "macos")]
    fn enumerate_os_threads(&mut self) -> Vec<u64> {
        let Some(controller) = self.process_controller_mut() else {
            return Vec::new();
        };
        controller
            .enumerate_threads()
            .into_iter()
            .filter_map(|t| crate::native::mach::get_thread_id(t).ok())
            .collect()
    }

    /// Enumerate all OS-level threads for the target process.
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn enumerate_os_threads(&mut self) -> Vec<u64> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn interpreter_read_size_includes_generation_and_gc_fields() {
        let mut debug_offsets = PyDebugOffsets::default();
        debug_offsets.interpreter_state.size = INTERP_STATE_BUFFER_SIZE as u64;
        debug_offsets.interpreter_state.id = 8;
        debug_offsets.interpreter_state.gil_runtime_state_locked = 16;
        debug_offsets.interpreter_state.gil_runtime_state_holder = 24;
        debug_offsets.interpreter_state.threads_head = 32;
        debug_offsets.interpreter_state.next = 40;
        debug_offsets.interpreter_state.code_object_generation = 128;
        debug_offsets.interpreter_state.tlbc_generation = 256;
        debug_offsets.interpreter_state.gc = 400;
        debug_offsets.gc.frame = 72;
        debug_offsets.gc.collecting = 120;

        assert_eq!(
            required_interpreter_state_bytes(
                &debug_offsets,
                PythonRuntime::FreeThreaded314Plus,
                true,
            ),
            400 + 120 + std::mem::size_of::<i32>()
        );
    }

    #[test]
    fn interpreter_read_size_clamps_to_local_buffer_size() {
        let mut debug_offsets = PyDebugOffsets::default();
        debug_offsets.interpreter_state.size = (INTERP_STATE_BUFFER_SIZE * 2) as u64;
        debug_offsets.interpreter_state.gc = INTERP_STATE_BUFFER_SIZE as u64 + 64;
        debug_offsets.gc.frame = 16;

        assert_eq!(
            required_interpreter_state_bytes(&debug_offsets, PythonRuntime::Gil314Plus, true),
            INTERP_STATE_BUFFER_SIZE
        );
    }
}
