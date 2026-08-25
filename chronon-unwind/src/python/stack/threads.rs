//! Thread Handling - Iterating Python Threads and Checking Status.
//!
//! Threads are linked from `interpreter->threads.head`. For CPU profiling,
//! we query the shared `chronon_process::state` backend for OS thread state.

use bitflags::bitflags;

use crate::python::stack::frames::{copy_stack_chunks, FrameWalker};
use crate::python::stack::prefetch::{FrameReadBuffer, FrameSnapshot, ThreadStateSnapshot};
use crate::stats::SampleErrorKind;
use crate::types::frame::EntryFrameAddrs;
use crate::types::FrameWalkContext;
use crate::unwinder::RemoteUnwinder;
use crate::{Error, ErrorContext, ProcessMemory, ProfilingMode, Result};
use chronon_process::capture::ThreadCapture;
use chronon_process::debug_log;
use chronon_process::state::CpuState;
use chronon_process::{NativeThreadId, RemoteAddress, RemoteRead, StructOffset};
use chronon_python_engine::constants::{
    FRAME_CACHE_MAX_FRAMES, SIZEOF_INTERP_FRAME, SIZEOF_THREAD_STATE,
};
use chronon_python_engine::objects::remote::RemoteThreadState;
use chronon_python_engine::{
    read_interpreters_head, FrameAddr, InterpreterStateAddr, PythonThreadId,
    RemoteInterpreterStateReadSpec, ThreadStateAddr,
};

bitflags! {
    /// Thread status flags indicating various runtime states.
    ///
    /// These flags can be combined to represent multiple simultaneous states.
    /// Flag order matches the canonical Python _remote_debugging module.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
    pub struct ThreadStatus: u32 {
        const HAS_GIL = 1 << 0;
        const ON_CPU = 1 << 1;
        const UNKNOWN = 1 << 2;
        const GIL_REQUESTED = 1 << 3;
        const HAS_EXCEPTION = 1 << 4;
        const IN_GC = 1 << 5;
    }
}

impl ThreadStatus {
    #[must_use]
    pub fn should_skip(&self, mode: ProfilingMode) -> bool {
        match mode {
            ProfilingMode::Cpu => !self.contains(ThreadStatus::ON_CPU),
            ProfilingMode::Gil => !self.contains(ThreadStatus::HAS_GIL),
            ProfilingMode::Exception => !self.contains(ThreadStatus::HAS_EXCEPTION),
            ProfilingMode::Wall | ProfilingMode::All => false,
        }
    }

    /// Coarse activity classification for sorting threads in `chronon dump`
    /// so the interesting thread surfaces first under `| head`. `IN_GC` is a
    /// global flag and `UNKNOWN` carries no signal, so both fall through to
    /// `Idle`.
    #[must_use]
    pub fn activity_rank(&self) -> ActivityRank {
        if self.contains(ThreadStatus::HAS_GIL) {
            ActivityRank::HasGil
        } else if self.contains(ThreadStatus::ON_CPU) {
            ActivityRank::OnCpu
        } else if self.contains(ThreadStatus::GIL_REQUESTED) {
            ActivityRank::GilRequested
        } else if self.contains(ThreadStatus::HAS_EXCEPTION) {
            ActivityRank::HasException
        } else {
            ActivityRank::Idle
        }
    }
}

/// Relative activity of a thread, used as a sort key in `chronon dump`.
///
/// Variants are declared in ascending order of activity, so the derived `Ord`
/// makes `Reverse(rank)` put the most-active thread first. Do not reorder
/// without updating callers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ActivityRank {
    Idle,
    HasException,
    GilRequested,
    OnCpu,
    HasGil,
}

/// Context for sampling a thread's stack. All fields public for struct literal construction.
pub(crate) struct ThreadSampleContext {
    pub(crate) tstate_addr: ThreadStateAddr,
    pub(crate) gil_holder_tstate: ThreadStateAddr,
    pub(crate) gc_frame: FrameAddr,
    pub(crate) gc_collecting: bool,
    /// Expected interpreter owning this tstate. Used to validate tstate->interp
    /// before writing last_profiled_frame; a freed tstate's interp back-pointer
    /// will not match.
    pub(crate) interp_addr: InterpreterStateAddr,
}

/// Returns: (`interpreter_state`, tstate) where tstate is NULL if `all_threads` is true
///
/// # Errors
/// Returns an error if reading the interpreter or thread state from remote memory fails.
pub(crate) fn populate_initial_state_data<P: ProcessMemory, C: ThreadCapture, S>(
    all_threads: bool,
    unwinder: &mut RemoteUnwinder<P, C, S>,
    runtime_start_address: RemoteAddress,
) -> Result<(InterpreterStateAddr, ThreadStateAddr)> {
    debug_log!(
        "Runtime base address",
        "populate_initial_state_data: runtime_start_address = 0x{:x}",
        runtime_start_address.as_usize()
    );

    let interpreter_state_list_head = unwinder.core.debug_offsets.runtime_state.interpreters_head;

    debug_log!(
        "Interpreter head offset",
        "populate_initial_state_data: interpreter_state_list_head offset = 0x{:x}",
        interpreter_state_list_head.as_usize()
    );

    let interpreter_state = read_interpreters_head(
        &unwinder.core.handle,
        runtime_start_address,
        &unwinder.core.debug_offsets,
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

    if all_threads {
        return Ok((interpreter_state, ThreadStateAddr::NULL));
    }

    let state = RemoteInterpreterStateReadSpec::new(
        &unwinder.core.debug_offsets,
        unwinder.core.runtime,
        false,
    )?
    .read(&unwinder.core.handle, interpreter_state)?;
    let tstate = match state.main_thread {
        Some(tstate) => tstate,
        None if unwinder.core.debug_offsets.minor_version() == 12 => find_python_312_main_thread(
            &unwinder.core.handle,
            runtime_start_address,
            interpreter_state,
            state.threads_head,
            &unwinder.core.debug_offsets,
        )?,
        None => {
            return Err(Error::MainThreadSelectionUnsupported {
                version: unwinder.core.debug_offsets.version_string(),
            });
        }
    };

    debug_log!(
        "Thread main offset",
        "populate_initial_state_data: threads_main offset = 0x{:x}",
        unwinder
            .core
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
pub(crate) fn get_thread_status<P: ProcessMemory, C: ThreadCapture, S>(
    unwinder: &RemoteUnwinder<P, C, S>,
    tid: NativeThreadId,
    _python_thread_id: PythonThreadId,
) -> CpuState {
    get_native_thread_status(unwinder, tid)
}

#[cfg(target_os = "linux")]
pub(crate) fn get_native_thread_status<P: ProcessMemory, C: ThreadCapture, S>(
    unwinder: &RemoteUnwinder<P, C, S>,
    tid: NativeThreadId,
) -> CpuState {
    // Core files don't have live process state - return unknown
    if unwinder.core.handle.pid().as_raw() < 0 {
        tracing::trace!(name: "Core file no state", tid = %tid, "Core file - no live process state");
        return CpuState::Unknown;
    }

    // Chronon supports Python 3.12+, where native_thread_id is the OS TID.
    // /proc/<pid>/task/<tid>/stat must use that kernel thread id.
    let state = chronon_process::state::thread_cpu_state(unwinder.core.handle.pid(), tid);
    tracing::trace!(name: "Thread CPU state", tid = %tid, ?state, "Thread CPU state");
    state
}

#[cfg(target_os = "macos")]
pub(crate) fn get_thread_status<P: ProcessMemory, C: ThreadCapture, S>(
    unwinder: &mut RemoteUnwinder<P, C, S>,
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
    if unwinder.core.python_to_libproc_offset.is_none() {
        let mut tids: Vec<u64> = vec![0; MAX_NATIVE_THREADS];

        // SAFETY: proc_pidinfo is a macOS system call that:
        // - Takes a valid PID from unwinder.core.handle.pid()
        // - PROC_PIDLISTTHREADS returns an array of thread IDs
        // - tids is a valid mutable buffer of MAX_NATIVE_THREADS * 8 bytes
        // - The size parameter matches the buffer size
        let n = unsafe {
            proc_pidinfo(
                unwinder.core.handle.pid().as_raw(),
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

        unwinder.core.python_to_libproc_offset = Some(min_offset);
    }

    let Some(offset) = unwinder.core.python_to_libproc_offset else {
        return CpuState::Unknown;
    };
    let thread_handle = LibprocThreadHandle::new(source_id + offset);
    get_native_thread_status(unwinder, thread_handle)
}

#[cfg(target_os = "macos")]
pub(crate) fn get_native_thread_status<P: ProcessMemory, C: ThreadCapture, S>(
    unwinder: &RemoteUnwinder<P, C, S>,
    thread_handle: chronon_process::LibprocThreadHandle,
) -> CpuState {
    let state = chronon_process::state::thread_cpu_state(unwinder.core.handle.pid(), thread_handle);
    tracing::trace!(name: "Thread CPU state", %thread_handle, ?state, "Thread CPU state");
    state
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn get_thread_status(
    _unwinder: &RemoteUnwinder,
    _tid: NativeThreadId,
    _python_thread_id: PythonThreadId,
) -> CpuState {
    CpuState::Unknown
}

#[derive(Debug)]
pub struct ThreadInfo {
    pub thread_id: NativeThreadId,
    pub status: ThreadStatus,
    /// Stack frames (Python-only or hybrid Python+Native depending on config)
    pub stack: crate::types::FrameList,
    /// Set when frame walk was incomplete (e.g., missing memory in core file)
    pub incomplete_reason: Option<crate::IncompleteFrameWalkReason>,
    /// Python-frame locals in stack order (one entry per non-synthetic Python frame).
    pub python_frame_locals: Option<Vec<crate::python::FrameLocals>>,
    #[cfg(target_os = "linux")]
    pub syscall: Option<chronon_process::syscall::SampledSyscall>,
}

/// Result of unwinding a thread's stack.
pub(crate) struct ThreadUnwindResult {
    /// Thread information (None if thread was skipped).
    pub(crate) thread_info: Option<ThreadInfo>,
    /// Valid native thread ID, including for threads filtered before frame walking.
    pub(crate) traversed_thread_id: Option<NativeThreadId>,
    /// Address of the next thread state in the linked list.
    pub(crate) next_tstate: ThreadStateAddr,
    pub(crate) stop_state: crate::ThreadStopState,
    /// Addresses of `_PyEntryFrame` sentinels, from innermost to outermost.
    pub(crate) entry_frame_addrs: EntryFrameAddrs,
}

/// Detect thread status (GIL, CPU, exceptions) from thread state.
///
/// This encapsulates the logic for determining:
/// - Whether the thread holds the GIL (or is active in free-threaded builds)
/// - Whether the thread is currently on CPU
/// - Whether the thread has an active exception
fn detect_thread_status<P: ProcessMemory, C: ThreadCapture, S>(
    unwinder: &mut RemoteUnwinder<P, C, S>,
    ts: &RemoteThreadState,
    ctx: &ThreadSampleContext,
    tid: NativeThreadId,
    cpu_state_override: Option<CpuState>,
) -> Result<ThreadStatus> {
    let mut status = ThreadStatus::empty();

    let has_gil =
        unwinder
            .core
            .runtime
            .thread_has_gil(ts, ctx.tstate_addr, ctx.gil_holder_tstate)?;

    // Track GIL_REQUESTED only in GIL builds when we have the offset
    if !unwinder.core.runtime.is_free_threaded() && !has_gil && ts.gil_requested()? {
        status |= ThreadStatus::GIL_REQUESTED;
    }

    if has_gil {
        status |= ThreadStatus::HAS_GIL;
    }

    // Check for active exceptions (only if offsets are available)
    // current_exception: exception being raised/propagated
    // exc_state.exc_value: exception being handled in except block
    let has_exception = {
        let has_current = unwinder.core.debug_offsets.supports_exception_detection()
            && !ts.current_exception()?.is_null();
        let has_exc_state = unwinder.core.debug_offsets.supports_exc_state_detection()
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
    let cpu_state = cpu_state_override.unwrap_or_else(|| {
        if unwinder.core.profiling_config.mode == ProfilingMode::Cpu
            || unwinder.core.profiling_config.mode == ProfilingMode::All
        {
            get_thread_status(unwinder, tid, pthread_id)
        } else {
            CpuState::Unknown
        }
    });

    match cpu_state {
        CpuState::Unknown => {
            // Only show ??? badge when mode is Cpu (where CPU state matters for filtering).
            // For All/Wall modes, unknown CPU state is not useful information.
            if unwinder.core.profiling_config.mode == ProfilingMode::Cpu {
                status |= ThreadStatus::UNKNOWN;
            }
        }
        CpuState::Running => status |= ThreadStatus::ON_CPU,
        CpuState::Idle => {}
    }
    Ok(status)
}

/// Per-thread inputs for `collect_frames_for_thread`.
struct CollectFramesContext {
    current_tstate: ThreadStateAddr,
    frame_addr: FrameAddr,
    base_frame_addr: FrameAddr,
    gc_frame: FrameAddr,
    frame_cache_anchor: Option<crate::types::FrameCacheAnchor>,
    frame_snapshot: Option<FrameSnapshot>,
    tid: NativeThreadId,
    interp_matches: bool,
}

struct ThreadStateRead {
    state: RemoteThreadState,
    frame_snapshot: Option<FrameSnapshot>,
}

fn read_thread_state_for_sample<P: ProcessMemory, C: ThreadCapture, S>(
    unwinder: &mut RemoteUnwinder<P, C, S>,
    current_tstate: ThreadStateAddr,
    snapshot: Option<ThreadStateSnapshot>,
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

    let thread_state_read = unwinder.core.thread_state_read_spec;
    let read_len = thread_state_read.byte_len();
    let predicted_frame = if unwinder.is_frame_cache_enabled() {
        unwinder
            .frame_cache()
            .and_then(|cache| cache.predicted_top_frame(current_tstate))
    } else {
        None
    };

    if let Some(frame_addr) = predicted_frame {
        let mut thread_buffer = [0u8; SIZEOF_THREAD_STATE];
        let mut frame_buffer = [0u8; SIZEOF_INTERP_FRAME];
        let read_result = {
            let mut reads = [
                RemoteRead::new(current_tstate.as_remote(), &mut thread_buffer[..read_len]),
                RemoteRead::new(frame_addr.as_remote(), &mut frame_buffer),
            ];
            unwinder.core.handle.read_vectored(&mut reads)
        };

        if read_result.is_ok() {
            unwinder
                .core
                .record_memory_reads(2, (read_len + SIZEOF_INTERP_FRAME) as u64);

            let snapshot = ThreadStateSnapshot::from_buffers(
                current_tstate,
                thread_buffer,
                thread_state_read,
                Some(FrameReadBuffer::new(frame_addr, frame_buffer)),
                &unwinder.core.debug_offsets,
            )?;
            let (state, frame_snapshot) = snapshot.into_parts();

            return Ok(ThreadStateRead {
                state,
                frame_snapshot,
            });
        }
    }

    let state = thread_state_read
        .read(&unwinder.core.handle, current_tstate)
        .inspect_err(|_| {
            unwinder
                .core
                .record_sample_error(SampleErrorKind::ThreadStateReadFailure);
        })?;

    unwinder.core.record_memory_reads(1, read_len as u64);

    Ok(ThreadStateRead {
        state,
        frame_snapshot: None,
    })
}

/// Collect frames for a thread, handling cache/uncached branching and error recovery.
///
fn collect_frames_for_thread<P: ProcessMemory, C: ThreadCapture, S>(
    unwinder: &mut RemoteUnwinder<P, C, S>,
    ctx: CollectFramesContext,
) -> Result<(
    crate::types::FrameList,
    Option<crate::IncompleteFrameWalkReason>,
    EntryFrameAddrs,
)> {
    let CollectFramesContext {
        current_tstate,
        frame_addr,
        base_frame_addr,
        gc_frame,
        frame_cache_anchor,
        frame_snapshot,
        tid,
        interp_matches,
    } = ctx;

    let cache_enabled = unwinder.is_frame_cache_enabled();
    let last_profiled_frame_offset = if cache_enabled {
        Some(
            unwinder
                .core
                .debug_offsets
                .thread_state
                .last_profiled_frame
                .ok_or_else(|| {
                    Error::InvalidData(
                        "frame cache requires a last_profiled_frame offset".to_string(),
                    )
                })?,
        )
    } else {
        None
    };
    let chunks = if cache_enabled {
        Vec::new()
    } else {
        copy_stack_chunks(unwinder, current_tstate).with_context(|| {
            format!(
                "failed to copy stack chunks for thread {} at 0x{:x}",
                tid,
                current_tstate.as_usize()
            )
        })?
    };

    let walk_ctx = FrameWalkContext {
        initial_frame: frame_addr,
        base_frame: base_frame_addr,
        gc_frame,
        frame_cache_anchor,
        thread_id: tid,
        max_addrs: FRAME_CACHE_MAX_FRAMES,
    };

    let (frame_list, incomplete_reason, entry_frame_addrs) = if cache_enabled {
        match FrameWalker::new(unwinder, walk_ctx, chunks, current_tstate, frame_snapshot).collect()
        {
            Ok((fl, entry_frame_addrs)) => (fl, None, entry_frame_addrs),
            Err(e) => {
                let lpf_addr = current_tstate
                    .as_remote()
                    .checked_offset(last_profiled_frame_offset.ok_or_else(|| {
                        Error::InvalidData(
                            "frame cache requires a last_profiled_frame offset".to_string(),
                        )
                    })?)
                    .ok_or_else(|| {
                        Error::InvalidData("last_profiled_frame address overflow".to_string())
                    })?;
                let zero: usize = 0;
                if interp_matches {
                    if let Err(write_err) =
                        unwinder.core.handle.write(lpf_addr, &zero.to_ne_bytes())
                    {
                        tracing::warn!(
                            tid = %tid,
                            error = %write_err,
                            "failed to reset last_profiled_frame after frame walk error; frame cache may be stale"
                        );
                    }
                }
                return Err(e.with_context(format!(
                    "failed to collect frames for thread {} at 0x{:x}",
                    tid,
                    current_tstate.as_usize()
                )));
            }
        }
    } else {
        match FrameWalker::new(unwinder, walk_ctx, chunks, current_tstate, frame_snapshot)
            .collect_uncached_with_status()
        {
            Ok((fl, reason, entry_frame_addrs)) => (fl, reason, entry_frame_addrs),
            Err(e) => {
                return Err(e.with_context(format!(
                    "failed to collect frames for thread {} at 0x{:x}",
                    tid,
                    current_tstate.as_usize()
                )));
            }
        }
    };

    if cache_enabled {
        let lpf_addr = current_tstate
            .as_remote()
            .checked_offset(last_profiled_frame_offset.ok_or_else(|| {
                Error::InvalidData("frame cache requires a last_profiled_frame offset".to_string())
            })?)
            .ok_or_else(|| {
                Error::InvalidData("last_profiled_frame address overflow".to_string())
            })?;
        let previous_frame = frame_cache_anchor
            .ok_or_else(|| Error::InvalidData("frame cache requires an anchor".to_string()))?
            .frame;
        if interp_matches && frame_addr != previous_frame {
            if let Err(write_err) = unwinder
                .core
                .handle
                .write(lpf_addr, &frame_addr.as_usize().to_ne_bytes())
            {
                tracing::warn!(
                    tid = %tid,
                    error = %write_err,
                    "failed to update last_profiled_frame; frame cache may be stale on next sample"
                );
            }
        }
    }

    Ok((frame_list, incomplete_reason, entry_frame_addrs))
}

/// Unwind the stack for a single thread.
///
/// # Errors
/// Returns an error if reading thread or frame state from remote memory fails.
pub(crate) fn unwind_stack_for_thread<P: ProcessMemory, C: ThreadCapture, S>(
    unwinder: &mut RemoteUnwinder<P, C, S>,
    ctx: ThreadSampleContext,
    cpu_state_override: Option<CpuState>,
    thread_snapshot: Option<ThreadStateSnapshot>,
    collect_locals: bool,
    skip_frame_walk: bool,
) -> Result<ThreadUnwindResult> {
    let current_tstate = ctx.tstate_addr;

    debug_log!(
        "Thread unwind start",
        "unwind_stack_for_thread: current_tstate = 0x{:x}",
        current_tstate.as_usize()
    );

    let ThreadStateRead {
        state: ts,
        frame_snapshot,
    } = read_thread_state_for_sample(unwinder, current_tstate, thread_snapshot)?;

    // Per-thread gc_frame (3.12 fork) takes priority over per-interpreter gc_frame
    let per_thread_gc_frame = ts.gc_frame()?;
    let gc_frame = if !per_thread_gc_frame.is_null() {
        per_thread_gc_frame
    } else {
        ctx.gc_frame
    };

    let next_tstate = ts.next()?;
    let Some(tid) = ts.native_thread_id()? else {
        tracing::debug!(
            target: "chronon::sampler::thread",
            tstate = format_args!("0x{:x}", current_tstate.as_usize()),
            "skipping thread without a native tid"
        );
        return Ok(ThreadUnwindResult {
            thread_info: None,
            traversed_thread_id: None,
            next_tstate,
            stop_state: crate::ThreadStopState::None,
            entry_frame_addrs: EntryFrameAddrs::default(),
        });
    };
    let interp_matches = ts.interp()? == ctx.interp_addr;

    debug_log!("Thread ID", "unwind_stack_for_thread: tid = {}", tid);

    let status = detect_thread_status(unwinder, &ts, &ctx, tid, cpu_state_override)?;

    debug_log!(
        "Thread status",
        "unwind_stack_for_thread: status = {:?}",
        status
    );

    let should_skip = if unwinder.core.profiling_config.skip_non_matching_threads {
        let skip = status.should_skip(unwinder.core.profiling_config.mode);
        if skip {
            debug_log!(
                "Thread skipped",
                "unwind_stack_for_thread: skipping thread {} (mode {:?}, status {:?})",
                tid,
                unwinder.core.profiling_config.mode,
                status
            );
        }
        skip
    } else {
        false
    };

    if should_skip {
        return Ok(ThreadUnwindResult {
            thread_info: None,
            traversed_thread_id: Some(tid),
            next_tstate,
            stop_state: crate::ThreadStopState::None,
            entry_frame_addrs: EntryFrameAddrs::default(),
        });
    }

    if skip_frame_walk {
        return Ok(ThreadUnwindResult {
            thread_info: Some(ThreadInfo {
                thread_id: tid,
                status,
                stack: crate::types::FrameList::default(),
                incomplete_reason: None,
                python_frame_locals: None,
                #[cfg(target_os = "linux")]
                syscall: None,
            }),
            traversed_thread_id: Some(tid),
            next_tstate,
            stop_state: crate::ThreadStopState::None,
            entry_frame_addrs: EntryFrameAddrs::default(),
        });
    }

    let frame_addr = ts.current_frame()?;

    debug_log!(
        "Frame address",
        "unwind_stack_for_thread: frame_addr = 0x{:x}",
        frame_addr.as_usize()
    );

    let base_frame_addr = ts.base_frame()?;

    let frame_cache_anchor = if unwinder.is_frame_cache_enabled() {
        Some(crate::types::FrameCacheAnchor {
            frame: ts.last_profiled_frame()?,
            sequence: ts.last_profiled_frame_seq()?.ok_or_else(|| {
                Error::InvalidData("frame cache requires a sequence value".to_string())
            })?,
        })
    } else {
        None
    };

    let (frame_list, incomplete_reason, entry_frame_addrs) = collect_frames_for_thread(
        unwinder,
        CollectFramesContext {
            current_tstate,
            frame_addr,
            base_frame_addr,
            gc_frame,
            frame_cache_anchor,
            frame_snapshot,
            tid,
            interp_matches,
        },
    )?;

    let python_frame_locals = unwinder
        .core
        .python_config
        .locals
        .filter(|_| collect_locals)
        .map(|locals_mode| {
            let expected_python_frames = frame_list.iter().filter(|f| !f.is_synthetic()).count();
            crate::python::collect_thread_frame_locals(
                unwinder,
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
        #[cfg(target_os = "linux")]
        syscall: None,
    };

    Ok(ThreadUnwindResult {
        thread_info: Some(thread_info),
        traversed_thread_id: Some(tid),
        next_tstate,
        stop_state: crate::ThreadStopState::None,
        entry_frame_addrs,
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
