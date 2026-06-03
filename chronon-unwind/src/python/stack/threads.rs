//! Thread Handling - Iterating Python Threads and Checking Status.
//!
//! Threads are linked from `interpreter->threads.head`. For CPU profiling,
//! we query the shared `chronon_process::state` backend for OS thread state.

use bitflags::bitflags;

use crate::python::stack::frames::{copy_stack_chunks, FrameWalker};
use crate::python::stack::prefetch::{FrameReadBuffer, FrameSnapshot, ThreadStateSnapshot};
use crate::stats::SampleErrorKind;
use crate::unwinder::{ControllerState, NativeState, RemoteUnwinder};
use crate::ProcessMemory;
use chronon_process::capture::ThreadCapture;
use chronon_process::debug_log;
use chronon_process::{Error, ErrorContext, NativeThreadId, RemoteAddress, RemoteRead, Result};
use chronon_python_engine::constants::{
    FRAME_CACHE_MAX_FRAMES, SIZEOF_INTERP_FRAME, SIZEOF_THREAD_STATE,
};
use chronon_python_engine::objects::remote::RemoteThreadState;
use chronon_python_engine::{
    FrameAddr, FrameWalkContext, InterpreterStateAddr, ProfilingMode, StackChunkList,
    ThreadStateAddr,
};

/// CPU execution state of a thread, as reported by the OS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuState {
    /// Thread is currently executing on a CPU core.
    Running,
    /// Thread is idle (sleeping, waiting for I/O, etc.).
    Idle,
    /// Could not determine thread state (e.g., core file or OS error).
    Unknown,
}

fn map_process_cpu_state(state: chronon_process::state::CpuState) -> CpuState {
    match state {
        chronon_process::state::CpuState::Running => CpuState::Running,
        chronon_process::state::CpuState::Idle => CpuState::Idle,
        chronon_process::state::CpuState::Unknown => CpuState::Unknown,
    }
}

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

    #[must_use]
    pub fn as_i32(&self) -> i32 {
        // Bitflags value is small and fits in i32
        self.bits() as i32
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

#[inline]
pub(crate) fn has_usable_native_thread_id(tid: isize) -> bool {
    tid > 0
}

/// Context for sampling a thread's stack. All fields public for struct literal construction.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ThreadSampleContext {
    pub tstate_addr: ThreadStateAddr,
    pub gil_holder_tstate: ThreadStateAddr,
    pub gc_frame: FrameAddr,
    pub gc_collecting: bool,
    /// Expected interpreter owning this tstate. Used to validate tstate->interp
    /// before writing last_profiled_frame; a freed tstate's interp back-pointer
    /// will not match.
    pub interp_addr: InterpreterStateAddr,
}

/// Returns: (`interpreter_state`, tstate) where tstate is NULL if `all_threads` is true
///
/// # Errors
/// Returns an error if reading the interpreter or thread state from remote memory fails.
pub fn populate_initial_state_data<
    P: ProcessMemory,
    C: ThreadCapture,
    S: ControllerState,
    N: NativeState,
>(
    all_threads: bool,
    unwinder: &mut RemoteUnwinder<P, C, S, N>,
    runtime_start_address: RemoteAddress,
) -> Result<(InterpreterStateAddr, ThreadStateAddr)> {
    debug_log!(
        "Runtime base address",
        "populate_initial_state_data: runtime_start_address = 0x{:x}",
        runtime_start_address.as_usize()
    );

    // CPython offset values fit in usize on 64-bit platforms
    let interpreter_state_list_head =
        unwinder.debug_offsets.runtime_state.interpreters_head as usize;

    debug_log!(
        "Interpreter head offset",
        "populate_initial_state_data: interpreter_state_list_head offset = 0x{:x}",
        interpreter_state_list_head
    );

    let interpreter_state_raw = unwinder
        .handle
        .read_ptr(runtime_start_address + interpreter_state_list_head)
        .with_context(|| {
            format!(
                "failed to read interpreter state address at runtime 0x{:x}",
                runtime_start_address.as_usize()
            )
        })?;

    debug_log!(
        "Interpreter state address",
        "populate_initial_state_data: interpreter_state = 0x{:x}",
        interpreter_state_raw.as_usize()
    );

    if interpreter_state_raw.is_null() {
        // Mirrors the attach-time enrichment in unwinder/remote.rs: name the
        // address so the user can tell "interpreter finalized mid-profile"
        // apart from a chronon bug. We don't have the cookie variant at this
        // layer, so the message is shorter than the attach-time one.
        return Err(Error::RuntimeError(format!(
            "No interpreter state found at _PyRuntime=0x{:x}; \
             `interpreters_head` is null. Most likely the interpreter \
             finalized between attach and this read, or was never initialized.",
            runtime_start_address.as_usize()
        )));
    }

    let interpreter_state = InterpreterStateAddr::new(interpreter_state_raw.as_usize());

    if all_threads {
        return Ok((interpreter_state, ThreadStateAddr::NULL));
    }

    debug_log!(
        "Thread main offset",
        "populate_initial_state_data: threads_main offset = 0x{:x}",
        unwinder.debug_offsets.interpreter_state.threads_main
    );

    // CPython offset values fit in usize on 64-bit platforms
    let address_of_thread = interpreter_state.as_remote()
        + unwinder.debug_offsets.interpreter_state.threads_main as usize;

    let tstate = unwinder
        .handle
        .read_ptr(address_of_thread)
        .with_context(|| {
            format!(
                "failed to read main thread state address at 0x{:x}",
                address_of_thread.as_usize()
            )
        })?;

    debug_log!(
        "Main thread address",
        "populate_initial_state_data: tstate = 0x{:x}",
        tstate.as_usize()
    );

    Ok((interpreter_state, ThreadStateAddr::new(tstate.as_usize())))
}

#[cfg(target_os = "linux")]
pub fn get_thread_status<P: ProcessMemory, C: ThreadCapture, S: ControllerState, N: NativeState>(
    unwinder: &RemoteUnwinder<P, C, S, N>,
    tid: u64,
    pthread_id: u64,
) -> CpuState {
    let _ = pthread_id;

    // Core files don't have live process state - return unknown
    if unwinder.handle.pid() < 0 {
        tracing::trace!(name: "Core file no state", tid, "Core file - no live process state");
        return CpuState::Unknown;
    }

    // Chronon supports Python 3.12+, where native_thread_id is the OS TID.
    // /proc/<pid>/task/<tid>/stat must use that kernel thread id.
    let candidate_tid = tid;
    if candidate_tid == 0 {
        return CpuState::Unknown;
    }

    let state = chronon_process::state::thread_cpu_state(
        unwinder.handle.pid(),
        NativeThreadId::new(candidate_tid),
    );
    tracing::trace!(name: "Thread CPU state", tid = candidate_tid, ?state, "Thread CPU state");
    map_process_cpu_state(state)
}

#[cfg(target_os = "macos")]
pub fn get_thread_status<P: ProcessMemory, C: ThreadCapture, S: ControllerState, N: NativeState>(
    unwinder: &mut RemoteUnwinder<P, C, S, N>,
    tid: u64,
    pthread_id: u64,
) -> CpuState {
    let _ = tid; // Used only on Linux; kept for API consistency across platforms
    use libc::proc_pidinfo;

    // These constants are not exported by libc, define them manually
    const PROC_PIDLISTTHREADS: i32 = 6;
    const MAX_NATIVE_THREADS: usize = 4096;

    // On macOS, pthread_t (from PyThreadState) != kernel thread ID (from proc_pidinfo).
    // We compute the offset once by finding the minimum delta between all kernel TIDs
    // and the pthread_id, then use it to translate pthread_t to kernel TID for queries.
    if unwinder.thread_id_offset == 0 {
        let mut tids: Vec<u64> = vec![0; MAX_NATIVE_THREADS];

        // SAFETY: proc_pidinfo is a macOS system call that:
        // - Takes a valid PID from unwinder.handle.pid()
        // - PROC_PIDLISTTHREADS returns an array of thread IDs
        // - tids is a valid mutable buffer of MAX_NATIVE_THREADS * 8 bytes
        // - The size parameter matches the buffer size
        let n = unsafe {
            proc_pidinfo(
                unwinder.handle.pid(),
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
            let offset = tid.wrapping_sub(pthread_id);
            if offset < min_offset {
                min_offset = offset;
            }
        }

        unwinder.thread_id_offset = min_offset;
    }

    let tid_with_offset = pthread_id + unwinder.thread_id_offset;
    let state = chronon_process::state::thread_cpu_state(
        unwinder.handle.pid(),
        NativeThreadId::new(tid_with_offset),
    );
    tracing::trace!(name: "Thread CPU state", tid = tid_with_offset, ?state, "Thread CPU state");
    map_process_cpu_state(state)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn get_thread_status(_unwinder: &RemoteUnwinder, _tid: u64, _pthread_id: u64) -> CpuState {
    CpuState::Unknown
}

#[derive(Debug)]
pub struct ThreadInfo {
    pub thread_id: NativeThreadId,
    pub status: ThreadStatus,
    /// Stack frames (Python-only or hybrid Python+Native depending on config)
    pub stack: crate::stack::Stack,
    /// Set when frame walk was incomplete (e.g., missing memory in core file)
    pub incomplete_reason: Option<String>,
    /// Python-frame locals in stack order (one entry per non-synthetic Python frame).
    pub python_frame_locals: Option<Vec<crate::python::FrameLocals>>,
}

/// Result of unwinding a thread's stack.
#[derive(Debug)]
pub struct ThreadUnwindResult {
    /// Thread information (None if thread was skipped).
    pub thread_info: Option<ThreadInfo>,
    /// Address of the next thread state in the linked list.
    pub next_tstate: ThreadStateAddr,
}

/// Detect thread status (GIL, CPU, exceptions) from thread state.
///
/// This encapsulates the logic for determining:
/// - Whether the thread holds the GIL (or is active in free-threaded builds)
/// - Whether the thread is currently on CPU
/// - Whether the thread has an active exception
fn detect_thread_status<P: ProcessMemory, C: ThreadCapture, S: ControllerState, N: NativeState>(
    unwinder: &mut RemoteUnwinder<P, C, S, N>,
    ts: &RemoteThreadState,
    ctx: &ThreadSampleContext,
    tid: isize,
    cpu_state_override: Option<CpuState>,
) -> ThreadStatus {
    let mut status = ThreadStatus::empty();

    // GIL status detection:
    // - Free-threaded: status.active bit indicates thread is actively executing
    // - GIL builds (3.15+): read holds_gil directly from thread state
    // - GIL builds (3.13/3.14): compare tstate_addr with gil_holder_tstate from interpreter
    let has_gil = if unwinder.runtime.is_free_threaded() {
        ts.status_active()
    } else if unwinder.debug_offsets.thread_state.holds_gil != 0 {
        // 3.15+: Read holds_gil directly from thread state
        ts.holds_gil()
    } else {
        // 3.13/3.14: Compare thread address with GIL holder from interpreter state
        !ctx.gil_holder_tstate.is_null() && ctx.tstate_addr == ctx.gil_holder_tstate
    };

    // Track GIL_REQUESTED only in GIL builds when we have the offset
    if !unwinder.runtime.is_free_threaded()
        && !has_gil
        && unwinder.debug_offsets.thread_state.gil_requested != 0
        && ts.gil_requested()
    {
        status |= ThreadStatus::GIL_REQUESTED;
    }

    if has_gil {
        status |= ThreadStatus::HAS_GIL;
    }

    // Check for active exceptions (only if offsets are available)
    // current_exception: exception being raised/propagated
    // exc_state.exc_value: exception being handled in except block
    let has_exception = {
        let has_current = unwinder.debug_offsets.supports_exception_detection()
            && !ts.current_exception().is_null();
        let has_exc_state = unwinder.debug_offsets.supports_exc_state_detection()
            && !ts.exc_state_exc_value().is_null();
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
    let pthread_id = ts.thread_id();
    // thread IDs from kernel APIs use signed types for unsigned values
    let cpu_state = cpu_state_override.unwrap_or_else(|| {
        if unwinder.profiling_config.mode == ProfilingMode::Cpu
            || unwinder.profiling_config.mode == ProfilingMode::All
        {
            get_thread_status(unwinder, tid as u64, pthread_id as u64)
        } else {
            CpuState::Unknown
        }
    });

    match cpu_state {
        CpuState::Unknown => {
            // Only show ??? badge when mode is Cpu (where CPU state matters for filtering).
            // For All/Wall modes, unknown CPU state is not useful information.
            if unwinder.profiling_config.mode == ProfilingMode::Cpu {
                status |= ThreadStatus::UNKNOWN;
            }
        }
        CpuState::Running => status |= ThreadStatus::ON_CPU,
        CpuState::Idle => {}
    }

    status
}

/// Per-thread inputs for `collect_frames_for_thread`.
struct CollectFramesContext {
    current_tstate: ThreadStateAddr,
    frame_addr: FrameAddr,
    base_frame_addr: FrameAddr,
    gc_frame: FrameAddr,
    last_profiled_frame: FrameAddr,
    frame_snapshot: Option<FrameSnapshot>,
    tid: isize,
    interp_matches: bool,
}

struct ThreadStateRead {
    state: RemoteThreadState,
    frame_snapshot: Option<FrameSnapshot>,
}

fn read_thread_state_for_sample<
    P: ProcessMemory,
    C: ThreadCapture,
    S: ControllerState,
    N: NativeState,
>(
    unwinder: &mut RemoteUnwinder<P, C, S, N>,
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

    let thread_state_read = unwinder.thread_state_read_spec;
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
            unwinder.handle.read_vectored(&mut reads)
        };

        if read_result.is_ok() {
            unwinder.stats.memory_reads += 2;
            unwinder.stats.memory_bytes_read += (read_len + SIZEOF_INTERP_FRAME) as u64;

            let snapshot = ThreadStateSnapshot::from_buffers(
                current_tstate,
                &thread_buffer[..read_len],
                thread_state_read,
                Some(FrameReadBuffer::new(frame_addr, &frame_buffer)),
                &unwinder.debug_offsets,
            )?;
            let (state, frame_snapshot) = snapshot.into_parts();

            return Ok(ThreadStateRead {
                state,
                frame_snapshot,
            });
        }
    }

    let state = thread_state_read
        .read(&unwinder.handle, current_tstate)
        .inspect_err(|_| {
            unwinder
                .stats
                .error_stats
                .record(SampleErrorKind::ThreadStateReadFailure);
        })?;

    unwinder.stats.memory_reads += 1;
    unwinder.stats.memory_bytes_read += read_len as u64;

    Ok(ThreadStateRead {
        state,
        frame_snapshot: None,
    })
}

/// Collect frames for a thread, handling cache/uncached branching and error recovery.
///
/// Shared by `unwind_stack_for_thread` and `unwind_frames_only` to avoid
/// duplicating the stack chunk copying, frame walking, and cache pointer management.
fn collect_frames_for_thread<
    P: ProcessMemory,
    C: ThreadCapture,
    S: ControllerState,
    N: NativeState,
>(
    unwinder: &mut RemoteUnwinder<P, C, S, N>,
    ctx: CollectFramesContext,
) -> Result<(crate::types::FrameList, Option<String>)> {
    let CollectFramesContext {
        current_tstate,
        frame_addr,
        base_frame_addr,
        gc_frame,
        last_profiled_frame,
        frame_snapshot,
        tid,
        interp_matches,
    } = ctx;

    let mut chunks: StackChunkList = Vec::new();

    if !unwinder.is_frame_cache_enabled() {
        chunks = copy_stack_chunks(unwinder, current_tstate).with_context(|| {
            format!(
                "failed to copy stack chunks for thread {} at 0x{:x}",
                tid,
                current_tstate.as_usize()
            )
        })?;
    }

    let walk_ctx = FrameWalkContext {
        initial_frame: frame_addr,
        base_frame: base_frame_addr,
        gc_frame,
        last_profiled_frame,
        thread_id: NativeThreadId::new(tid as u64),
        max_addrs: FRAME_CACHE_MAX_FRAMES,
    };

    let (frame_list, incomplete_reason) = if unwinder.is_frame_cache_enabled() {
        match FrameWalker::new(unwinder, walk_ctx, &chunks, current_tstate, frame_snapshot)
            .collect()
        {
            Ok(fl) => (fl, None),
            Err(e) => {
                // CPython offset values fit in usize on 64-bit platforms
                let lpf_addr = current_tstate.as_remote()
                    + unwinder.debug_offsets.thread_state.last_profiled_frame as usize;
                let zero: usize = 0;
                if interp_matches {
                    if let Err(write_err) =
                        unwinder.handle.write_memory(lpf_addr, &zero.to_ne_bytes())
                    {
                        tracing::warn!(
                            tid,
                            error = %write_err,
                            "failed to reset last_profiled_frame after frame walk error; frame cache may be stale"
                        );
                    }
                }
                chunks.clear();
                return Err(e.with_context(format!(
                    "failed to collect frames for thread {} at 0x{:x}",
                    tid,
                    current_tstate.as_usize()
                )));
            }
        }
    } else {
        match FrameWalker::new(unwinder, walk_ctx, &chunks, current_tstate, frame_snapshot)
            .collect_uncached_with_status()
        {
            Ok((fl, reason)) => (fl, reason),
            Err(e) => {
                chunks.clear();
                return Err(e.with_context(format!(
                    "failed to collect frames for thread {} at 0x{:x}",
                    tid,
                    current_tstate.as_usize()
                )));
            }
        }
    };

    if unwinder.is_frame_cache_enabled() {
        // CPython offset values fit in usize on 64-bit platforms
        let lpf_addr = current_tstate.as_remote()
            + unwinder.debug_offsets.thread_state.last_profiled_frame as usize;
        if interp_matches && frame_addr != last_profiled_frame {
            if let Err(write_err) = unwinder
                .handle
                .write_memory(lpf_addr, &frame_addr.as_usize().to_ne_bytes())
            {
                tracing::warn!(
                    tid,
                    error = %write_err,
                    "failed to update last_profiled_frame; frame cache may be stale on next sample"
                );
            }
        }
    }

    chunks.clear();

    Ok((frame_list, incomplete_reason))
}

/// Unwind the stack for a single thread.
///
/// # Errors
/// Returns an error if reading thread or frame state from remote memory fails.
pub(crate) fn unwind_stack_for_thread<
    P: ProcessMemory,
    C: ThreadCapture,
    S: ControllerState,
    N: NativeState,
>(
    unwinder: &mut RemoteUnwinder<P, C, S, N>,
    ctx: ThreadSampleContext,
    cpu_state_override: Option<CpuState>,
    thread_snapshot: Option<ThreadStateSnapshot>,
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
    let per_thread_gc_frame = ts.gc_frame();
    let gc_frame = if !per_thread_gc_frame.is_null() {
        per_thread_gc_frame
    } else {
        ctx.gc_frame
    };

    let tid = ts.native_thread_id();
    let next_tstate = ts.next();
    let interp_matches = ts.interp() == ctx.interp_addr;

    debug_log!("Thread ID", "unwind_stack_for_thread: tid = {}", tid);

    let status = detect_thread_status(unwinder, &ts, &ctx, tid, cpu_state_override);

    debug_log!(
        "Thread status",
        "unwind_stack_for_thread: status = {:?}",
        status
    );

    if !has_usable_native_thread_id(tid) {
        tracing::debug!(
            target: "chronon::sampler::thread",
            tstate = format_args!("0x{:x}", current_tstate.as_usize()),
            tid,
            "skipping thread with unusable native tid"
        );
        return Ok(ThreadUnwindResult {
            thread_info: None,
            next_tstate,
        });
    }

    let should_skip = if unwinder.profiling_config.skip_non_matching_threads {
        let skip = status.should_skip(unwinder.profiling_config.mode);
        if skip {
            debug_log!(
                "Thread skipped",
                "unwind_stack_for_thread: skipping thread {} (mode {:?}, status {:?})",
                tid,
                unwinder.profiling_config.mode,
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
            next_tstate,
        });
    }

    let frame_addr = ts.current_frame();

    debug_log!(
        "Frame address",
        "unwind_stack_for_thread: frame_addr = 0x{:x}",
        frame_addr.as_usize()
    );

    let base_frame_addr = ts.base_frame();

    let last_profiled_frame = if unwinder.is_frame_cache_enabled() {
        ts.last_profiled_frame()
    } else {
        FrameAddr::NULL
    };

    let (frame_list, incomplete_reason) = collect_frames_for_thread(
        unwinder,
        CollectFramesContext {
            current_tstate,
            frame_addr,
            base_frame_addr,
            gc_frame,
            last_profiled_frame,
            frame_snapshot,
            tid,
            interp_matches,
        },
    )?;

    let expected_python_frames = frame_list.iter().filter(|f| !f.is_synthetic()).count();
    let python_frame_locals = if unwinder.python_config.locals {
        Some(crate::python::collect_thread_frame_locals(
            unwinder,
            frame_addr,
            expected_python_frames,
            unwinder.python_config.locals_mode,
        ))
    } else {
        None
    };

    debug_log!(
        "Thread frames collected",
        "unwind_stack_for_thread: collected {} frames for thread {}",
        frame_list.len(),
        tid
    );

    let thread_info = ThreadInfo {
        thread_id: NativeThreadId::from(tid),
        status,
        stack: crate::stack::Stack::from_frame_list(frame_list),
        incomplete_reason,
        python_frame_locals,
    };

    Ok(ThreadUnwindResult {
        thread_info: Some(thread_info),
        next_tstate,
    })
}

/// Unwind a thread and return just the `FrameList` (zero-allocation path).
///
/// This skips building `ThreadInfo` and Stack, returning the raw `FrameList`
/// that can be iterated or written to a buffer without any allocations.
/// Also returns `ThreadStatus` for collectors that need status information.
///
/// # Errors
/// Returns an error if reading thread or frame state from remote memory fails.
pub(crate) fn unwind_frames_only<
    P: ProcessMemory,
    C: ThreadCapture,
    S: ControllerState,
    N: NativeState,
>(
    unwinder: &mut RemoteUnwinder<P, C, S, N>,
    ctx: ThreadSampleContext,
    cpu_state_override: Option<CpuState>,
    thread_snapshot: Option<ThreadStateSnapshot>,
) -> Result<(crate::types::FrameList, ThreadStateAddr, u64, ThreadStatus)> {
    let current_tstate = ctx.tstate_addr;

    let ThreadStateRead {
        state: ts,
        frame_snapshot,
    } = read_thread_state_for_sample(unwinder, current_tstate, thread_snapshot)?;
    let tid = ts.native_thread_id();
    let next_tstate = ts.next();
    let interp_matches = ts.interp() == ctx.interp_addr;

    // Per-thread gc_frame (3.12 fork) takes priority over per-interpreter gc_frame
    let per_thread_gc_frame = ts.gc_frame();
    let gc_frame = if !per_thread_gc_frame.is_null() {
        per_thread_gc_frame
    } else {
        ctx.gc_frame
    };

    let status = detect_thread_status(unwinder, &ts, &ctx, tid, cpu_state_override);

    if !has_usable_native_thread_id(tid) {
        return Ok((crate::types::FrameList::new(), next_tstate, 0, status));
    }

    if unwinder.profiling_config.skip_non_matching_threads
        && status.should_skip(unwinder.profiling_config.mode)
    {
        return Ok((
            crate::types::FrameList::new(),
            next_tstate,
            tid as u64,
            status,
        ));
    }

    let frame_addr = ts.current_frame();
    let base_frame_addr = ts.base_frame();

    let last_profiled_frame = if unwinder.is_frame_cache_enabled() {
        ts.last_profiled_frame()
    } else {
        FrameAddr::NULL
    };

    let (frame_list, _) = collect_frames_for_thread(
        unwinder,
        CollectFramesContext {
            current_tstate,
            frame_addr,
            base_frame_addr,
            gc_frame,
            last_profiled_frame,
            frame_snapshot,
            tid,
            interp_matches,
        },
    )?;

    // thread ID from kernel API uses signed type for unsigned value
    Ok((frame_list, next_tstate, tid as u64, status))
}

#[cfg(test)]
mod tests {
    use super::{has_usable_native_thread_id, ActivityRank, ThreadStatus};

    #[test]
    fn test_has_usable_native_thread_id() {
        assert!(!has_usable_native_thread_id(-1));
        assert!(!has_usable_native_thread_id(0));
        assert!(has_usable_native_thread_id(1));
        assert!(has_usable_native_thread_id(42));
    }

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
}
