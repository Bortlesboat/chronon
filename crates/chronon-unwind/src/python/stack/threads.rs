//! Thread Handling - Iterating Python Threads and Checking Status.
//!
//! Threads are linked from `interpreter->threads.head`. For CPU profiling,
//! we query the shared `chronon_process::state` backend for OS thread state.

use std::rc::Rc;

use crate::python::stack::frames::{
    collect_frames, is_unmapped_frame_read, CollectedFrames, FrameReuseInput, FrameWalkContext,
};
use crate::python::stack::prefetch::read_frame_then_tstate;
use crate::python::stack::prefetch::{FrameReadBuffer, FrameSnapshot, ThreadStateSnapshot};
use crate::stats::SampleErrorKind;
use crate::unwinder::RemoteUnwinderState;
use crate::{Error, ErrorContext, ProcessMemory, Result};
use chronon_process::debug_log;
use chronon_process::state::CpuState;
pub use chronon_process::{ActivityRank, ThreadStatus};
use chronon_process::{NativeThreadId, RemoteAddress, StructOffset};
use chronon_python_engine::constants::{SIZEOF_INTERP_FRAME, SIZEOF_THREAD_STATE};
use chronon_python_engine::objects::remote::RemoteThreadState;
use chronon_python_engine::{
    read_interpreters_head, FrameAddr, InterpreterStateAddr, PythonThreadId,
    RemoteInterpreterStateReadSpec, ThreadStateAddr,
};

/// Context for sampling a thread's stack. All fields public for struct literal construction.
#[derive(Clone, Copy)]
pub(crate) struct ThreadSampleContext {
    /// Apply selection and mode filters here, or after combining interpreter segments.
    pub(crate) filter_thread: bool,
    pub(crate) track_entry_frames: bool,
    pub(crate) tstate_addr: ThreadStateAddr,
    pub(crate) gil_holder_tstate: ThreadStateAddr,
    pub(crate) gc_frame: FrameAddr,
    pub(crate) gc_collecting: bool,
    /// Expected interpreter owning this tstate. Excludes states assigned to a
    /// different interpreter before using its frames or bookmarks.
    pub(crate) interp_addr: InterpreterStateAddr,
    pub(crate) interp_id: i64,
}

/// Immutable frames retained with a task's scheduler observation.
pub(crate) struct SavedPythonStack {
    tstate: ThreadStateAddr,
    interpreter: InterpreterStateAddr,
    interpreter_id: i64,
    pub(crate) thread_id: NativeThreadId,
    frames: Rc<Vec<chronon_process::FrameInfo>>,
}

impl SavedPythonStack {
    fn matches(&self, ctx: &ThreadSampleContext, tid: NativeThreadId) -> bool {
        self.tstate == ctx.tstate_addr
            && self.interpreter == ctx.interp_addr
            && self.interpreter_id == ctx.interp_id
            && self.thread_id == tid
    }

    fn frame_list(&self) -> chronon_process::FrameList {
        chronon_process::FrameList::chain(Vec::new(), Rc::clone(&self.frames), 0)
    }
}

/// Whether to read Python frames and allow bookmark-based caller reuse.
pub(crate) enum FrameWalk<'a> {
    Skip,
    Cached,
    /// Avoid target bookmarks; optionally reuse a scheduler-validated stack.
    #[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
    Uncached {
        thread_id: NativeThreadId,
        saved_stack: Option<&'a mut Option<SavedPythonStack>>,
    },
}

/// Returns: (`interpreter_state`, tstate) where tstate is NULL if `all_threads` is true
///
/// # Errors
/// Returns an error if reading the interpreter or thread state from remote memory fails.
pub(crate) fn populate_initial_state_data<P: ProcessMemory>(
    all_threads: bool,
    unwinder_state: &mut RemoteUnwinderState<P>,
    runtime_start_address: RemoteAddress,
) -> Result<(InterpreterStateAddr, ThreadStateAddr)> {
    debug_log!(
        "Runtime base address",
        "populate_initial_state_data: runtime_start_address = 0x{:x}",
        runtime_start_address.as_usize()
    );

    let interpreter_state_list_head = unwinder_state.debug_offsets.runtime_state.interpreters_head;

    debug_log!(
        "Interpreter head offset",
        "populate_initial_state_data: interpreter_state_list_head offset = 0x{:x}",
        interpreter_state_list_head.as_usize()
    );

    let interpreter_state = read_interpreters_head(
        &unwinder_state.handle,
        runtime_start_address,
        &unwinder_state.debug_offsets,
    )?;

    debug_log!(
        "Interpreter state address",
        "populate_initial_state_data: interpreter_state = 0x{:x}",
        interpreter_state.as_usize()
    );

    if interpreter_state.is_null() {
        // Mirrors the attach-time enrichment in unwinder/remote.rs: name the
        // address so the user can tell "interpreter finalized mid-profile"
        // apart from a chronon bug. We don't have the cookie variant at this
        // layer, so the message is shorter than the attach-time one.
        return Err(Error::NotPython(format!(
            "No interpreter state found at _PyRuntime=0x{:x}; \
             `interpreters_head` is null. Most likely the interpreter \
             finalized between attach and this read, or was never initialized.",
            runtime_start_address.as_usize()
        )));
    }

    let interpreter_state = if !all_threads || !unwinder_state.python_config.subinterpreters {
        chronon_python_engine::find_main_interpreter(
            &unwinder_state.handle,
            interpreter_state,
            &unwinder_state.debug_offsets,
        )?
    } else {
        interpreter_state
    };
    if all_threads {
        return Ok((interpreter_state, ThreadStateAddr::NULL));
    }

    let state = RemoteInterpreterStateReadSpec::new(
        &unwinder_state.debug_offsets,
        unwinder_state.runtime,
        false,
    )?
    .read(&unwinder_state.handle, interpreter_state)?;
    let tstate = match state.main_thread {
        Some(tstate) => tstate,
        None if unwinder_state.debug_offsets.minor_version() == 12 => find_python_312_main_thread(
            &unwinder_state.handle,
            runtime_start_address,
            interpreter_state,
            state.threads_head,
            &unwinder_state.debug_offsets,
        )?,
        None => {
            return Err(Error::MainThreadSelectionUnsupported {
                version: unwinder_state.debug_offsets.version_string(),
            });
        }
    };

    debug_log!(
        "Thread main offset",
        "populate_initial_state_data: threads_main offset = 0x{:x}",
        unwinder_state
            .debug_offsets
            .interpreter_state
            .threads_main
            .map_or(0, StructOffset::as_usize)
    );

    debug_log!(
        "Main thread address",
        "populate_initial_state_data: tstate = 0x{:x}",
        tstate.as_usize()
    );

    Ok((interpreter_state, tstate))
}

/// Python 3.12 exposes the main Python thread identifier on `_PyRuntime`
/// rather than a direct `PyThreadState` pointer on the interpreter. Resolve
/// that identifier through the interpreter's bounded thread-state list.
fn find_python_312_main_thread<P: ProcessMemory>(
    process: &P,
    runtime_address: RemoteAddress,
    interpreter_address: InterpreterStateAddr,
    threads_head: ThreadStateAddr,
    offsets: &chronon_python_engine::offsets::PyDebugOffsets,
) -> Result<ThreadStateAddr> {
    let main_thread_offset = std::mem::offset_of!(
        chronon_python_engine::offsets::v312::PyRuntimePrefix312,
        main_thread
    );
    let main_thread_address = runtime_address
        .checked_add(main_thread_offset)
        .ok_or(Error::IntegerOverflow("Python 3.12 main-thread address"))?;
    let main_thread_id = process
        .read_value::<u64>(main_thread_address)
        .with_context(|| "failed to read Python 3.12 main-thread identifier")?;

    let mut walk = chronon_python_engine::ThreadStateWalk::default();
    let mut next = threads_head;
    while let Some(thread_address) = walk
        .visit(next)
        .map_err(|error| Error::InvalidData(format!("corrupted CPython thread list: {error}")))?
    {
        let thread = RemoteThreadState::read(process, thread_address, offsets)?;
        next = thread.next()?;
        if thread.interp()? == interpreter_address && thread.thread_id()?.as_u64() == main_thread_id
        {
            return Ok(thread_address);
        }
    }

    Err(Error::InvalidData(format!(
        "Python 3.12 main thread {main_thread_id} was not present in the interpreter thread list"
    )))
}

#[cfg(target_os = "linux")]
/// Read live scheduler state for the Python thread's native TID.
pub(crate) fn get_thread_status<P: ProcessMemory>(
    unwinder_state: &RemoteUnwinderState<P>,
    tid: NativeThreadId,
    _python_thread_id: PythonThreadId,
) -> CpuState {
    get_native_thread_status(unwinder_state, tid)
}

#[cfg(target_os = "linux")]
/// Read scheduler state directly for a native TID.
pub(crate) fn get_native_thread_status<P: ProcessMemory>(
    unwinder_state: &RemoteUnwinderState<P>,
    tid: NativeThreadId,
) -> CpuState {
    // Core files don't have live process state - return unknown
    if unwinder_state.handle.pid().as_raw() < 0 {
        tracing::trace!(name: "Core file no state", tid = %tid, "Core file - no live process state");
        return CpuState::Unknown;
    }

    // Chronon supports Python 3.12+, where native_thread_id is the OS TID.
    // /proc/<pid>/task/<tid>/stat must use that kernel thread id.
    let state = chronon_process::state::thread_cpu_state(unwinder_state.handle.pid(), tid);
    tracing::trace!(name: "Thread CPU state", tid = %tid, ?state, "Thread CPU state");
    state
}

#[cfg(target_os = "macos")]
/// Match the Python thread ID to libproc state from the current task snapshot.
pub(crate) fn get_thread_status<P: ProcessMemory>(
    unwinder_state: &mut RemoteUnwinderState<P>,
    _tid: NativeThreadId,
    python_thread_id: PythonThreadId,
) -> CpuState {
    use chronon_process::LibprocThreadHandle;
    use libc::proc_pidinfo;

    // These constants are not exported by libc, define them manually
    const PROC_PIDLISTTHREADS: i32 = 6;
    const MAX_NATIVE_THREADS: usize = 4096;

    // On macOS, PyThreadState.thread_id differs from the libproc thread handle.
    // Compute the offset once from PROC_PIDLISTTHREADS, then reuse it for
    // PROC_PIDTHREADINFO queries.
    let source_id = python_thread_id.as_u64();
    if unwinder_state.python_to_libproc_offset.is_none() {
        let mut tids: Vec<u64> = vec![0; MAX_NATIVE_THREADS];

        // SAFETY: proc_pidinfo is a macOS system call that:
        // - Takes a valid PID from unwinder_state.handle.pid()
        // - PROC_PIDLISTTHREADS returns an array of thread IDs
        // - tids is a valid mutable buffer of MAX_NATIVE_THREADS * 8 bytes
        // - The size parameter matches the buffer size
        let n = unsafe {
            proc_pidinfo(
                unwinder_state.handle.pid().as_raw(),
                PROC_PIDLISTTHREADS,
                0,
                tids.as_mut_ptr().cast::<libc::c_void>(),
                // Buffer size fits in i32 as required by proc_pidinfo API
                (MAX_NATIVE_THREADS * std::mem::size_of::<u64>()) as i32,
            )
        } as usize
            / std::mem::size_of::<u64>();

        if n == 0 {
            return CpuState::Unknown;
        }

        let mut min_offset: u64 = u64::MAX;

        for tid in tids.iter().take(n) {
            let offset = tid.wrapping_sub(source_id);
            if offset < min_offset {
                min_offset = offset;
            }
        }

        unwinder_state.python_to_libproc_offset = Some(min_offset);
    }

    let Some(offset) = unwinder_state.python_to_libproc_offset else {
        return CpuState::Unknown;
    };
    let thread_handle = LibprocThreadHandle::new(source_id + offset);
    get_native_thread_status(unwinder_state, thread_handle)
}

#[cfg(target_os = "macos")]
pub(crate) fn get_native_thread_status<P: ProcessMemory>(
    unwinder_state: &RemoteUnwinderState<P>,
    thread_handle: chronon_process::LibprocThreadHandle,
) -> CpuState {
    let state =
        chronon_process::state::thread_cpu_state(unwinder_state.handle.pid(), thread_handle);
    tracing::trace!(name: "Thread CPU state", %thread_handle, ?state, "Thread CPU state");
    state
}

#[derive(Debug)]
/// Python or hybrid stack data for one native thread.
pub struct ThreadInfo {
    /// Native OS thread ID.
    pub thread_id: NativeThreadId,
    /// Status flags computed for the active profiling mode.
    pub status: ThreadStatus,
    /// Stack frames (Python-only or hybrid Python+Native depending on config)
    pub stack: chronon_process::FrameList,
    /// Set when frame walk was incomplete (e.g., missing memory in core file)
    pub incomplete_reason: Option<crate::IncompleteFrameWalkReason>,
    /// Python-frame locals in stack order, as an aligned prefix of non-synthetic frames.
    /// A missing tail means capture could not reserve result storage.
    pub python_frame_locals: Option<Vec<crate::python::FrameLocals>>,
    /// OpenTelemetry span the thread published as active.
    pub trace_context: Option<chronon_process::TraceContext>,
    #[cfg(target_os = "linux")]
    /// Syscall captured while the thread was stopped, when requested.
    pub syscall: Option<chronon_process::syscall::SampledSyscall>,
}

/// Result of unwinding a thread's stack.
pub(crate) struct ThreadUnwindResult {
    /// Frame collection stopped at an unmapped read, rather than a thread filter.
    /// The retry policy can inspect the acquisition diagnostics before skipping.
    pub(crate) skipped_unmapped_read: bool,
    /// Thread information (None if thread was skipped).
    pub(crate) thread_info: Option<ThreadInfo>,
    /// Valid native thread ID, including for threads filtered before frame walking.
    pub(crate) traversed_thread_id: Option<NativeThreadId>,
    /// Address of the next thread state in the linked list.
    pub(crate) next_tstate: ThreadStateAddr,
}

/// Detect thread status (GIL, CPU, exceptions) from thread state.
///
/// This encapsulates the logic for determining:
/// - Whether the thread holds the GIL (or is active in free-threaded builds)
/// - Whether the thread is currently on CPU
/// - Whether the thread has an active exception
fn detect_thread_status<P: ProcessMemory>(
    unwinder_state: &mut RemoteUnwinderState<P>,
    ts: &RemoteThreadState,
    ctx: &ThreadSampleContext,
    tid: NativeThreadId,
    cpu_state_override: Option<CpuState>,
) -> Result<ThreadStatus> {
    let mut status = ThreadStatus::empty();

    let has_gil =
        unwinder_state
            .runtime
            .thread_has_gil(ts, ctx.tstate_addr, ctx.gil_holder_tstate)?;

    // Track GIL_REQUESTED only in GIL builds when we have the offset
    if !unwinder_state.runtime.is_free_threaded() && !has_gil && ts.gil_requested()? {
        status |= ThreadStatus::GIL_REQUESTED;
    }

    if has_gil {
        status |= ThreadStatus::HAS_GIL;
    }

    // Check for active exceptions (only if offsets are available)
    // current_exception: exception being raised/propagated
    // exc_state.exc_value: exception being handled in except block
    let has_exception = {
        let has_current = unwinder_state.debug_offsets.supports_exception_detection()
            && !ts.current_exception()?.is_null();
        let has_exc_state = unwinder_state.debug_offsets.supports_exc_state_detection()
            && !ts.exc_state_exc_value()?.is_null();
        has_current || has_exc_state
    };
    if has_exception {
        status |= ThreadStatus::HAS_EXCEPTION;
    }

    // Check GC state - gc.collecting is a global flag, affects all threads
    if ctx.gc_collecting {
        status |= ThreadStatus::IN_GC;
    }

    // Check CPU state only for modes that need it (Cpu/All).
    // Reading /proc/PID/task/TID/stat is expensive - don't do it for Wall/Gil/Exception modes.
    let pthread_id = ts.thread_id()?;
    // thread IDs from kernel APIs use signed types for unsigned values
    let mode = unwinder_state.profiling_config.mode;
    let cpu_state = cpu_state_override.unwrap_or_else(|| {
        if mode.needs_cpu_state() {
            get_thread_status(unwinder_state, tid, pthread_id)
        } else {
            CpuState::Unknown
        }
    });
    status |= ThreadStatus::from_cpu_state(cpu_state, mode);
    Ok(status)
}

/// Thread state and an optional frame read validated against its top pointer.
struct ThreadStateRead {
    state: RemoteThreadState,
    frame_snapshot: Option<FrameSnapshot>,
}

/// Use a matching speculative snapshot or read the thread state directly.
fn read_thread_state_for_sample<P: ProcessMemory>(
    unwinder_state: &mut RemoteUnwinderState<P>,
    current_tstate: ThreadStateAddr,
    snapshot: Option<ThreadStateSnapshot>,
    predict_frame: bool,
) -> Result<ThreadStateRead> {
    if let Some(snapshot) = snapshot {
        if snapshot.tstate_addr() == current_tstate {
            let (state, frame_snapshot) = snapshot.into_parts();
            return Ok(ThreadStateRead {
                state,
                frame_snapshot,
            });
        }
    }

    let thread_state_read = unwinder_state.thread_state_read_spec;
    let read_len = thread_state_read.byte_len();
    // Saved `[A, B, C]` predicts top A. Read A before the thread-state snapshot;
    // if `current_frame` still says A, the cache hit needs no later frame read.
    let predicted_frame = unwinder_state
        .caches
        .frame_cache()
        .filter(|_| predict_frame)
        .and_then(|cache| cache.predicted_top_frame(current_tstate));

    if let Some(frame_addr) = predicted_frame {
        let mut thread_buffer = [0u8; SIZEOF_THREAD_STATE];
        let mut frame_buffer = [0u8; SIZEOF_INTERP_FRAME];
        let read_result = read_frame_then_tstate(
            &unwinder_state.handle,
            frame_addr,
            &mut frame_buffer,
            current_tstate,
            &mut thread_buffer[..read_len],
        );

        if read_result.is_ok() {
            unwinder_state.record_memory_reads(2, (read_len + SIZEOF_INTERP_FRAME) as u64);

            let snapshot = ThreadStateSnapshot::from_buffers(
                current_tstate,
                thread_buffer,
                thread_state_read,
                Some(FrameReadBuffer::new(frame_addr, frame_buffer)),
                &unwinder_state.debug_offsets,
            )?;
            let (state, frame_snapshot) = snapshot.into_parts();

            return Ok(ThreadStateRead {
                state,
                frame_snapshot,
            });
        }
    }

    let state = thread_state_read
        .read(&unwinder_state.handle, current_tstate)
        .inspect_err(|_| {
            unwinder_state.record_sample_error(SampleErrorKind::ThreadStateReadFailure);
        })?;

    unwinder_state.record_memory_reads(1, read_len as u64);

    Ok(ThreadStateRead {
        state,
        frame_snapshot: None,
    })
}

/// Refuse cache reuse if this thread-state address now belongs to another
/// interpreter. A bookmark write through a recycled address could touch an
/// unrelated thread.
#[inline(always)]
fn frame_reuse_input_for_thread_state<P: ProcessMemory>(
    unwinder_state: &RemoteUnwinderState<P>,
    state: &RemoteThreadState,
    expected_interpreter: InterpreterStateAddr,
) -> Result<Option<FrameReuseInput>> {
    if state.interp()? != expected_interpreter {
        return Ok(None);
    }
    let Some(offsets) = unwinder_state.frame_cache_offsets() else {
        return Ok(None);
    };
    let sequence = state
        .last_profiled_frame_seq()?
        .ok_or_else(|| Error::InvalidData("frame cache requires a sequence value".to_string()))?;
    Ok(Some(FrameReuseInput {
        offsets,
        bookmark: crate::cache::FrameBookmark {
            frame: state.last_profiled_frame()?,
            sequence,
        },
    }))
}

/// Unwind the stack for a single thread.
///
/// # Errors
/// Returns an error if reading thread or frame state from remote memory fails.
pub(crate) fn unwind_stack_for_thread<P: ProcessMemory>(
    unwinder_state: &mut RemoteUnwinderState<P>,
    ctx: &ThreadSampleContext,
    cpu_state_override: Option<CpuState>,
    thread_snapshot: Option<ThreadStateSnapshot>,
    collect_locals: bool,
    mut frame_walk: FrameWalk<'_>,
) -> Result<ThreadUnwindResult> {
    let current_tstate = ctx.tstate_addr;
    let (quiet_tid, mut quiet_stack) = match &mut frame_walk {
        FrameWalk::Uncached {
            thread_id,
            saved_stack,
        } => (Some(*thread_id), saved_stack.take()),
        _ => (None, None),
    };
    // An error or skipped thread must leave no candidate for publication.
    let saved_stack = quiet_stack.as_deref_mut().and_then(Option::take);

    debug_log!(
        "Thread unwind start",
        "unwind_stack_for_thread: current_tstate = 0x{:x}",
        current_tstate.as_usize()
    );

    let ThreadStateRead {
        state: ts,
        frame_snapshot,
    } = read_thread_state_for_sample(
        unwinder_state,
        current_tstate,
        thread_snapshot,
        quiet_tid.is_none(),
    )?;

    // A shared GIL may name a holder from another interpreter. Never walk that
    // state using this interpreter's GC, cache, or ownership context.
    if ts.interp()? != ctx.interp_addr {
        if let Some(tid) = quiet_tid {
            unwinder_state.record_sample_error(SampleErrorKind::ThreadRanDuringRead);
            return Err(Error::ThreadRanDuringRead { tid: tid.as_u64() });
        }
        return Ok(ThreadUnwindResult {
            skipped_unmapped_read: false,
            thread_info: None,
            traversed_thread_id: None,
            next_tstate: ThreadStateAddr::NULL,
        });
    }

    let tid = unwinder_state.native_thread_id(&ts)?;
    if let Some(expected) = quiet_tid {
        // A thread can retire its Python state before its native task exits.
        // Its old interpreter pointer may remain, while `next` has already
        // become allocator data. Reject that state before following its link.
        if tid != Some(expected) {
            unwinder_state.record_sample_error(SampleErrorKind::ThreadRanDuringRead);
            return Err(Error::ThreadRanDuringRead {
                tid: expected.as_u64(),
            });
        }
    }

    // Per-thread gc_frame (3.12 fork) takes priority over per-interpreter gc_frame
    let per_thread_gc_frame = ts.gc_frame()?;
    let gc_frame = if !per_thread_gc_frame.is_null() {
        per_thread_gc_frame
    } else {
        ctx.gc_frame
    };

    let next_tstate = ts.next()?;
    let Some(tid) = tid else {
        tracing::debug!(
            target: "chronon::sampler::thread",
            tstate = format_args!("0x{:x}", current_tstate.as_usize()),
            "skipping thread without a native tid"
        );
        return Ok(ThreadUnwindResult {
            skipped_unmapped_read: false,
            thread_info: None,
            traversed_thread_id: None,
            next_tstate,
        });
    };
    debug_log!("Thread ID", "unwind_stack_for_thread: tid = {}", tid);

    // Decide whether this thread belongs in the sample before touching its
    // frame chain.
    // Filtered threads must not trigger frame-memory reads.
    let status = detect_thread_status(unwinder_state, &ts, ctx, tid, cpu_state_override)?;

    debug_log!(
        "Thread status",
        "unwind_stack_for_thread: status = {:?}",
        status
    );

    if ctx.filter_thread && unwinder_state.should_skip_python_thread(status) {
        debug_log!(
            "Thread skipped",
            "unwind_stack_for_thread: skipping thread {} (mode {:?}, status {:?})",
            tid,
            unwinder_state.profiling_config.mode,
            status
        );
        return Ok(ThreadUnwindResult {
            skipped_unmapped_read: false,
            thread_info: None,
            traversed_thread_id: Some(tid),
            next_tstate,
        });
    }

    if matches!(frame_walk, FrameWalk::Skip) {
        return Ok(ThreadUnwindResult {
            skipped_unmapped_read: false,
            thread_info: Some(ThreadInfo {
                thread_id: tid,
                status,
                stack: chronon_process::FrameList::default(),
                incomplete_reason: None,
                python_frame_locals: None,
                trace_context: None,
                #[cfg(target_os = "linux")]
                syscall: None,
            }),
            traversed_thread_id: Some(tid),
            next_tstate,
        });
    }

    // Read the span before the frames, close to the thread state the walk
    // starts from. On x86-64 glibc a pthread handle is the address of the
    // thread's TCB, which is also its thread pointer.
    #[cfg(target_os = "linux")]
    let trace_context = unwinder_state
        .otel_context
        .as_ref()
        .and_then(|reader| reader.read(&unwinder_state.handle, ts.thread_id().ok()?.as_u64()));
    #[cfg(not(target_os = "linux"))]
    let trace_context = None;

    // From here the thread is included, so collect its Python frames and
    // optional locals.
    let frame_addr = ts.current_frame()?;

    debug_log!(
        "Frame address",
        "unwind_stack_for_thread: frame_addr = 0x{:x}",
        frame_addr.as_usize()
    );

    let base_frame_addr = ts.base_frame()?;

    let frame_reuse_input = if matches!(frame_walk, FrameWalk::Cached) {
        frame_reuse_input_for_thread_state(unwinder_state, &ts, ctx.interp_addr)?
    } else {
        None
    };

    // Other threads can change GC markers and objects referenced by locals.
    let quiet_stack =
        quiet_stack.filter(|_| !collect_locals && !ctx.track_entry_frames && gc_frame.is_null());
    let saved_stack = saved_stack.filter(|stack| quiet_stack.is_some() && stack.matches(ctx, tid));
    let collected_frames = if let Some(stack) = &saved_stack {
        Ok(CollectedFrames::Complete(stack.frame_list()))
    } else {
        collect_frames(
            unwinder_state,
            FrameWalkContext {
                track_entry_frames: ctx.track_entry_frames || unwinder_state.native_enabled(),
                initial_frame: frame_addr,
                base_frame: base_frame_addr,
                gc_frame,
                thread_id: tid,
            },
            current_tstate,
            frame_snapshot,
            frame_reuse_input,
        )
    };
    let collected_frames = match collected_frames {
        Ok(frames) => frames,
        Err(error)
            if !unwinder_state.profiling_config.blocking && is_unmapped_frame_read(&error) =>
        {
            tracing::debug!(
                thread_id = %tid,
                tstate = format_args!("0x{:x}", current_tstate.as_usize()),
                %error,
                "skipping thread after unmapped frame read"
            );
            return Ok(ThreadUnwindResult {
                skipped_unmapped_read: true,
                thread_info: None,
                traversed_thread_id: Some(tid),
                next_tstate,
            });
        }
        Err(error) => {
            return Err(error.with_context(format!(
                "failed to collect frames for thread {} at 0x{:x}",
                tid,
                current_tstate.as_usize()
            )));
        }
    };
    let (mut frame_list, incomplete_reason) = match collected_frames {
        CollectedFrames::Complete(frames) => (frames, None),
        CollectedFrames::Incomplete { frames, reason } => (frames, Some(reason)),
    };

    if let Some(slot) = quiet_stack {
        if let Some(stack) = saved_stack {
            *slot = Some(stack);
        } else if incomplete_reason.is_none() && frame_list.iter().all(|f| !f.is_synthetic()) {
            let stack = SavedPythonStack {
                tstate: current_tstate,
                interpreter: ctx.interp_addr,
                interpreter_id: ctx.interp_id,
                thread_id: tid,
                frames: Rc::new(frame_list.into_vec()),
            };
            frame_list = stack.frame_list();
            *slot = Some(stack);
        }
    }

    // Locals use the live top. Synthetic frames do not count toward the
    // expected Python depth.
    let locals_mode = unwinder_state
        .python_config
        .locals
        .filter(|_| collect_locals);
    let python_frame_locals = locals_mode.map(|locals_mode| {
        let expected_python_frames = frame_list.iter().filter(|f| !f.is_synthetic()).count();
        crate::python::collect_thread_frame_locals(
            unwinder_state,
            frame_addr,
            expected_python_frames,
            locals_mode,
        )
    });

    debug_log!(
        "Thread frames collected",
        "unwind_stack_for_thread: collected {} frames for thread {}",
        frame_list.len(),
        tid
    );

    let thread_info = ThreadInfo {
        thread_id: tid,
        status,
        stack: frame_list,
        incomplete_reason,
        python_frame_locals,
        trace_context,
        #[cfg(target_os = "linux")]
        syscall: None,
    };

    Ok(ThreadUnwindResult {
        skipped_unmapped_read: false,
        thread_info: Some(thread_info),
        traversed_thread_id: Some(tid),
        next_tstate,
    })
}

#[cfg(test)]
mod tests {
    use super::{ActivityRank, ThreadStatus};
    use crate::ProfilingMode;

    #[test]
    fn activity_rank_classifies_each_flag() {
        use ActivityRank::*;
        let rank = |s: ThreadStatus| s.activity_rank();

        assert_eq!(rank(ThreadStatus::HAS_GIL | ThreadStatus::ON_CPU), HasGil);
        assert_eq!(rank(ThreadStatus::ON_CPU), OnCpu);
        assert_eq!(rank(ThreadStatus::GIL_REQUESTED), GilRequested);
        assert_eq!(rank(ThreadStatus::HAS_EXCEPTION), HasException);
        assert_eq!(rank(ThreadStatus::empty()), Idle);
        // UNKNOWN and IN_GC carry no per-thread activity signal.
        assert_eq!(rank(ThreadStatus::UNKNOWN), Idle);
        assert_eq!(rank(ThreadStatus::IN_GC), Idle);

        // Sanity check: derived Ord matches declaration order.
        assert!(HasGil > OnCpu && OnCpu > GilRequested);
        assert!(GilRequested > HasException && HasException > Idle);
    }

    #[test]
    fn thread_status_filtering_matches_profile_mode() {
        assert!(!ThreadStatus::ON_CPU.should_skip(ProfilingMode::Cpu));
        assert!(ThreadStatus::empty().should_skip(ProfilingMode::Cpu));
        assert!(ThreadStatus::UNKNOWN.should_skip(ProfilingMode::Cpu));
        assert!(!ThreadStatus::HAS_GIL.should_skip(ProfilingMode::Gil));
        assert!(!ThreadStatus::HAS_EXCEPTION.should_skip(ProfilingMode::Exception));
        assert!(!ThreadStatus::empty().should_skip(ProfilingMode::Wall));
        assert!(!ThreadStatus::empty().should_skip(ProfilingMode::All));
    }
}

#[cfg(test)]
#[path = "threads_tests.rs"]
mod frame_read_tests;
