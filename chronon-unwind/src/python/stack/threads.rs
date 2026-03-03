//! Thread Handling - Iterating Python Threads and Checking Status.
//!
//! Threads are linked from `interpreter->threads.head`. For CPU profiling,
//! we check if a thread is on-CPU via `/proc/pid/task/tid/stat` (Linux) or
//! `proc_pidinfo` (macOS).

use bitflags::bitflags;
#[cfg(target_os = "macos")]
use bytemuck::{Pod, Zeroable};

use crate::debug_log;
use crate::python::stack::frames::{copy_stack_chunks, FrameWalker};
use crate::stats::SampleErrorKind;
use crate::unwinder::{ControllerState, NativeState, RemoteUnwinder};
use crate::ProcessMemory;
use chronon_process::capture::ThreadCapture;
use chronon_process::{Error, ErrorContext, NativeThreadId, RemoteAddress, Result};
use chronon_python_engine::constants::FRAME_CACHE_MAX_FRAMES;
use chronon_python_engine::objects::remote::RemoteThreadState;
use chronon_python_engine::{
    FrameAddr, FrameWalkContext, InterpreterStateAddr, ProfilingMode, StackChunkList,
    ThreadStateAddr,
};

#[cfg(target_os = "linux")]
use std::fs::File;
#[cfg(target_os = "linux")]
use std::io::Read;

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
}

/// Context for sampling a thread's stack. All fields public for struct literal construction.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ThreadSampleContext {
    pub tstate_addr: ThreadStateAddr,
    pub gil_holder_tstate: ThreadStateAddr,
    pub gc_frame: FrameAddr,
    pub gc_collecting: bool,
}

/// Returns: (`interpreter_state`, tstate) where tstate is NULL if `all_threads` is true
///
/// # Errors
/// Returns an error if reading the interpreter or thread state from remote memory fails.
#[tracing::instrument(
    name = "Read interpreter+thread state",
    level = "debug",
    skip(unwinder),
    fields(runtime_addr = %format!("0x{:x}", runtime_start_address.as_usize()))
)]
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
        return Err(Error::RuntimeError(
            "No interpreter state found".to_string(),
        ));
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
#[tracing::instrument(name = "Read thread CPU state", level = "trace", skip(unwinder))]
pub fn get_thread_status<P: ProcessMemory, C: ThreadCapture, S: ControllerState, N: NativeState>(
    unwinder: &RemoteUnwinder<P, C, S, N>,
    tid: u64,
    pthread_id: u64,
) -> CpuState {
    use std::io::Write as _;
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

    let pid = unwinder.handle.pid();
    let read_state = |candidate_tid: u64| -> Option<CpuState> {
        // Read /proc/PID/task/TID/stat to get thread state from kernel
        // Use stack-allocated buffer to avoid heap allocation per thread
        let mut path_buf = [0u8; 64];
        let path_len = {
            let mut cursor = std::io::Cursor::new(&mut path_buf[..]);
            let _ = write!(cursor, "/proc/{pid}/task/{candidate_tid}/stat");
            // Path buffer is 64 bytes; cursor position always fits in usize
            cursor.position() as usize
        };
        // SAFETY: The path is constructed from fixed ASCII and integer digits only.
        let stat_path = unsafe { std::str::from_utf8_unchecked(&path_buf[..path_len]) };

        let mut file = match File::open(stat_path) {
            Ok(f) => f,
            Err(e) => {
                tracing::trace!(name: "Stat file open failed", tid = candidate_tid, path = %stat_path, error = %e, "Failed to open stat file");
                return None;
            }
        };

        // 2048 bytes sufficient for /proc/PID/task/TID/stat (typically ~300 bytes)
        let mut buffer = [0u8; 2048];
        let bytes_read = match file.read(&mut buffer[..2047]) {
            Ok(n) => n,
            Err(e) => {
                tracing::trace!(name: "Stat file read failed", tid = candidate_tid, error = %e, "Failed to read stat file");
                return None;
            }
        };
        if bytes_read == 0 {
            tracing::trace!(name: "Stat file empty", tid = candidate_tid, "Empty stat file");
            return None;
        }

        // Parse: "pid (comm) state ..." - state is 3rd field after closing paren.
        let bytes = &buffer[..bytes_read];
        let Some(p) = memchr::memchr(b')', bytes) else {
            tracing::trace!(name: "Stat file parse error", tid = candidate_tid, "No ')' found in stat file");
            return None;
        };

        let mut idx = p + 2;
        if idx < bytes.len() && bytes[idx] == b' ' {
            idx += 1;
        }
        if idx >= bytes.len() {
            tracing::trace!(name: "Stat index out of bounds", tid = candidate_tid, "State char index out of bounds");
            return None;
        }

        // Linux process states (man proc):
        // R = running, S = sleeping, D = disk wait, T = stopped (signal),
        // t = tracing stop (ptrace), Z = zombie, I = idle, X = dead
        let state_char = bytes[idx] as char;
        let state = match bytes[idx] {
            b'R' => CpuState::Running,
            b'S' | b'D' | b'T' | b't' | b'Z' | b'I' | b'X' => CpuState::Idle,
            _ => {
                tracing::trace!(name: "Unknown thread state", tid = candidate_tid, state = %state_char, "Unknown state char");
                CpuState::Unknown
            }
        };
        tracing::trace!(name: "Thread CPU state", tid = candidate_tid, state = %state_char, ?state, "Thread CPU state");
        Some(state)
    };

    read_state(candidate_tid).unwrap_or(CpuState::Unknown)
}

#[cfg(target_os = "macos")]
#[tracing::instrument(name = "Read thread CPU state", level = "trace", skip(unwinder))]
pub fn get_thread_status<P: ProcessMemory, C: ThreadCapture, S: ControllerState, N: NativeState>(
    unwinder: &mut RemoteUnwinder<P, C, S, N>,
    tid: u64,
    pthread_id: u64,
) -> CpuState {
    let _ = tid; // Used only on Linux; kept for API consistency across platforms
    use libc::proc_pidinfo;

    // These constants are not exported by libc, define them manually
    const PROC_PIDLISTTHREADS: i32 = 6;
    const PROC_PIDTHREADINFO: i32 = 5;

    const MAX_NATIVE_THREADS: usize = 4096;
    const TH_STATE_RUNNING: i32 = 1;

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

    #[repr(C)]
    #[derive(Clone, Copy, Pod, Zeroable)]
    struct ProcThreadInfo {
        user_time: u64,
        system_time: u64,
        cpu_usage: i32,
        policy: i32,
        run_state: i32,
        flags: i32,
        sleep_time: i32,
        curpri: i32,
        priority: i32,
        maxpriority: i32,
        name: [u8; 64],
    }

    let mut ti: ProcThreadInfo = Zeroable::zeroed();
    // SAFETY: proc_pidinfo is a macOS system call that:
    // - Takes a valid PID from unwinder.handle.pid()
    // - PROC_PIDTHREADINFO returns info for a specific thread
    // - tid_with_offset is the kernel thread ID computed from pthread_id
    // - ti is a valid mutable ProcThreadInfo struct (Pod + Zeroable)
    // - The size parameter matches the struct size
    let result = unsafe {
        proc_pidinfo(
            unwinder.handle.pid(),
            PROC_PIDTHREADINFO,
            tid_with_offset,
            (&raw mut ti).cast::<libc::c_void>(),
            // Struct size fits in i32 as required by proc_pidinfo API
            std::mem::size_of::<ProcThreadInfo>() as i32,
        )
    };
    if result as usize != std::mem::size_of::<ProcThreadInfo>() {
        return CpuState::Unknown;
    }

    if ti.run_state == TH_STATE_RUNNING {
        return CpuState::Running;
    }

    CpuState::Idle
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
#[tracing::instrument(
    name = "Detect thread CPU/GIL status",
    level = "trace",
    skip(unwinder, ts, ctx)
)]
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
    current_tstate: ThreadStateAddr,
    frame_addr: FrameAddr,
    base_frame_addr: FrameAddr,
    gc_frame: FrameAddr,
    last_profiled_frame: FrameAddr,
    tid: isize,
) -> Result<(crate::types::FrameList, Option<String>)> {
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
        match FrameWalker::new(unwinder, walk_ctx, &chunks).collect() {
            Ok(fl) => (fl, None),
            Err(e) => {
                // CPython offset values fit in usize on 64-bit platforms
                let lpf_addr = current_tstate.as_remote()
                    + unwinder.debug_offsets.thread_state.last_profiled_frame as usize;
                let zero: usize = 0;
                let _ = unwinder.handle.write_memory(lpf_addr, &zero.to_ne_bytes());
                chunks.clear();
                return Err(e.with_context(format!(
                    "failed to collect frames for thread {} at 0x{:x}",
                    tid,
                    current_tstate.as_usize()
                )));
            }
        }
    } else {
        match FrameWalker::new(unwinder, walk_ctx, &chunks).collect_uncached_with_status() {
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
        let _ = unwinder
            .handle
            .write_memory(lpf_addr, &frame_addr.as_usize().to_ne_bytes());
    }

    chunks.clear();

    Ok((frame_list, incomplete_reason))
}

/// Unwind the stack for a single thread.
///
/// # Errors
/// Returns an error if reading thread or frame state from remote memory fails.
#[tracing::instrument(
    name = "Unwind full stack for thread",
    level = "debug",
    skip(unwinder, ctx),
    fields(
        tstate_addr = %format!("0x{:x}", ctx.tstate_addr.as_usize())
    )
)]
pub fn unwind_stack_for_thread<
    P: ProcessMemory,
    C: ThreadCapture,
    S: ControllerState,
    N: NativeState,
>(
    unwinder: &mut RemoteUnwinder<P, C, S, N>,
    ctx: ThreadSampleContext,
    cpu_state_override: Option<CpuState>,
) -> Result<ThreadUnwindResult> {
    let current_tstate = ctx.tstate_addr;

    debug_log!(
        "Thread unwind start",
        "unwind_stack_for_thread: current_tstate = 0x{:x}",
        current_tstate.as_usize()
    );

    let ts = RemoteThreadState::read(&unwinder.handle, current_tstate, &unwinder.debug_offsets)
        .inspect_err(|_| {
            unwinder
                .stats
                .error_stats
                .record(SampleErrorKind::ThreadStateReadFailure);
        })?;

    unwinder.stats.memory_reads += 1;
    unwinder.stats.memory_bytes_read += RemoteThreadState::buffer_size() as u64;

    // Per-thread gc_frame (3.12 fork) takes priority over per-interpreter gc_frame
    let per_thread_gc_frame = ts.gc_frame();
    let gc_frame = if !per_thread_gc_frame.is_null() {
        per_thread_gc_frame
    } else {
        ctx.gc_frame
    };

    let tid = ts.native_thread_id();

    debug_log!("Thread ID", "unwind_stack_for_thread: tid = {}", tid);

    let status = detect_thread_status(unwinder, &ts, &ctx, tid, cpu_state_override);

    debug_log!(
        "Thread status",
        "unwind_stack_for_thread: status = {:?}",
        status
    );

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
            next_tstate: ts.next(),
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
        current_tstate,
        frame_addr,
        base_frame_addr,
        gc_frame,
        last_profiled_frame,
        tid,
    )?;

    let expected_python_frames = frame_list.iter().filter(|f| !f.is_synthetic()).count();
    let python_frame_locals = if unwinder.python_config.locals {
        Some(crate::python::collect_thread_frame_locals(
            unwinder,
            frame_addr,
            expected_python_frames,
        ))
    } else {
        None
    };

    let next_tstate = ts.next();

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
#[tracing::instrument(
    name = "Unwind Python frames",
    level = "debug",
    skip(unwinder, ctx),
    fields(tstate = %format!("0x{:x}", ctx.tstate_addr.as_usize()))
)]
pub fn unwind_frames_only<
    P: ProcessMemory,
    C: ThreadCapture,
    S: ControllerState,
    N: NativeState,
>(
    unwinder: &mut RemoteUnwinder<P, C, S, N>,
    ctx: ThreadSampleContext,
    cpu_state_override: Option<CpuState>,
) -> Result<(crate::types::FrameList, ThreadStateAddr, u64, ThreadStatus)> {
    let current_tstate = ctx.tstate_addr;

    let ts = RemoteThreadState::read(&unwinder.handle, current_tstate, &unwinder.debug_offsets)
        .inspect_err(|_| {
            unwinder
                .stats
                .error_stats
                .record(SampleErrorKind::ThreadStateReadFailure);
        })?;
    let tid = ts.native_thread_id();

    // Per-thread gc_frame (3.12 fork) takes priority over per-interpreter gc_frame
    let per_thread_gc_frame = ts.gc_frame();
    let gc_frame = if !per_thread_gc_frame.is_null() {
        per_thread_gc_frame
    } else {
        ctx.gc_frame
    };

    let status = detect_thread_status(unwinder, &ts, &ctx, tid, cpu_state_override);
    if unwinder.profiling_config.skip_non_matching_threads
        && status.should_skip(unwinder.profiling_config.mode)
    {
        return Ok((
            crate::types::FrameList::new(),
            ts.next(),
            // thread ID from kernel API uses signed type for unsigned value
            { tid as u64 },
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
        current_tstate,
        frame_addr,
        base_frame_addr,
        gc_frame,
        last_profiled_frame,
        tid,
    )?;

    let next_tstate = ts.next();
    // thread ID from kernel API uses signed type for unsigned value
    Ok((frame_list, next_tstate, tid as u64, status))
}
