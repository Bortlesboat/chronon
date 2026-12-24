#![cfg(any(target_os = "linux", target_os = "macos"))]

//! CPython runtime introspection: discovery, version detection, and remote
//! object reading for live processes and Linux core files.
//!
//! This crate knows how to find and interpret CPython's internal data
//! structures inside a target process's memory.
//!
//! # Is this process running Python? What version?
//!
//! The most common starting point: check whether a PID is a Python process,
//! and if so, which version:
//!
//! ```rust,no_run
//! use chronon_python_engine::{is_python_process, runtime, offsets};
//! use chronon_process::{attach, Pid, RemoteAddress};
//!
//! let pid = 12345;
//!
//! // Quick check: does this PID expose CPython's runtime marker?
//! if !is_python_process(pid)? {
//!     println!("not a Python process");
//!     return Ok(());
//! }
//!
//! // Locate the mapped CPython runtime data in the target's address space.
//! let runtime_addr = runtime::get_py_runtime_address(pid)?;
//! println!("_PyRuntime is at 0x{runtime_addr:x}");
//!
//! // Read and parse the debug offsets table to get the Python version.
//! // This table (available in upstream CPython 3.13+ and Chronon's patched
//! // 3.12 runtime) also tells us the byte offset of every internal field we
//! // need for frame walking.
//! let handle = attach(Pid::from_raw(pid))?;
//! let (parsed, _) =
//!     offsets::probe_debug_offsets(&handle, RemoteAddress::new(runtime_addr))?;
//! println!("Python {}.{}.{}",
//!     parsed.major_version(),
//!     parsed.minor_version(),
//!     parsed.micro_version(),
//! );
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//! # How does Python frame walking work?
//!
//! Understanding the full flow helps make sense of why this crate exists
//! and what its pieces do. When `chronon-unwind` walks a Python call stack,
//! it uses this crate to perform these five steps:
//!
//! 1. **Find `_PyRuntime`** -- Scan the target's loaded Python images
//!    (`/proc/<pid>/maps` on Linux, Mach VM regions on macOS) for the mapped
//!    CPython runtime data. This is the entry point into CPython's internal
//!    state.
//!
//! 2. **Parse debug offsets** -- Read the `_Py_DebugOffsets` table at a
//!    known offset from `_PyRuntime`. This table (present in upstream
//!    CPython 3.13+ and in Chronon's patched 3.12 runtime) lists the byte
//!    offset of every internal field: where to find the interpreter state
//!    list, where thread states live, where each frame's code object pointer
//!    is, etc. This is how chronon supports multiple Python versions with a
//!    single binary.
//!
//! 3. **Walk the interpreter chain** -- `_PyRuntime` points to a linked
//!    list of `PyInterpreterState` structs (one per sub-interpreter,
//!    usually just one). Each interpreter has a list of thread states.
//!
//! 4. **Walk thread states** -- Each `PyThreadState` has a pointer to the
//!    current frame (or the top of the frame stack). Walk the frame chain
//!    to build the Python call stack.
//!
//! 5. **Read frame details** -- For each `_PyInterpreterFrame`, read the
//!    code object pointer, then read the code object to get the filename,
//!    function name, and decode the line number table.
//!
//! The types in this crate map directly to these steps:
//! `runtime::search` handles step 1, [`offsets`] handles step 2, and the
//! typed readers in [`objects`] ([`RemoteInterpreterState`],
//! `RemoteInterpreterFrame`, [`RemoteThreadState`], `RemoteCodeObject`)
//! handle steps 3-5. All
//! memory reads go through `chronon-process`'s `ProcessMemory` trait, so
//! the same code works against live processes and Linux core files.
//!
//! # Building custom CPython tooling
//!
//! If you're building something beyond what `chronon-unwind` provides --
//! for example, reading GC state, inspecting Python objects, or walking
//! frames with custom logic -- this crate gives you the building blocks.
//!
//! [`PythonRuntime`] is an enum that encodes build-specific behavior
//! (GIL vs free-threaded). It's constructed from the debug
//! offsets and provides methods like `is_free_threaded()`,
//! `get_tlbc_index()`, and `thread_has_gil()` that abstract over
//! version differences. The typed readers ([`RemoteInterpreterState`],
//! `RemoteInterpreterFrame`, `RemoteCodeObject`, [`RemoteThreadState`])
//! know how to read their respective CPython structs from process memory
//! given the debug offsets.
//!
//! [`get_member_usize`] extracts a native pointer-sized field from a byte
//! slice:
//!
//! ```rust
//! use chronon_python_engine::get_member_usize;
//! # fn main() -> chronon_python_engine::Result<()> {
//!
//! // Simulate a struct read from process memory into a local buffer.
//! let mut buf = vec![0u8; 0x18];
//! buf[0x10..0x10 + size_of::<usize>()].copy_from_slice(&42usize.to_ne_bytes());
//!
//! let val = get_member_usize(&buf, 0x10)?;
//! assert_eq!(val, 42);
//! # Ok(())
//! # }
//! ```
//!

mod buffer;
pub mod constants;
mod error;
pub mod intern;
pub mod objects;
pub mod offsets;
pub mod runtime;
pub mod startup;
mod types;

pub use buffer::get_member_usize;
pub use chronon_process::{EntryFrameState, FrameInfo, LocationInfo, SYNTHETIC_FILENAME};
pub use error::{
    Error, ErrorContext, PyLongOverflowCause, RemoteObjectErrorCause, RemoteObjectKind, Result,
};
pub use objects::preview;
pub use objects::remote::RemoteThreadState;
pub use objects::{
    clear_last_profiled_frames, find_main_interpreter, read_interpreters_head,
    InterpreterStateWalk, LinkedListWalkError, RemoteInterpreterState,
    RemoteInterpreterStateReadSpec, ThreadStateWalk,
};
pub use objects::{
    CaptureBudget, CaptureLimits, CaptureMemory, LocalRenderMode, ValueKind, Variable,
};
pub use runtime::PythonRuntime;
pub use types::address::{
    CodeObjectAddr, FrameAddr, InterpreterStateAddr, PythonThreadId, ThreadStateAddr,
};
pub use types::frame::{StackChunkInfo, StackChunkList};
pub use types::tlbc::TLBCIndex;

/// Check if a process is a Python process by looking for `PyRuntime`.
///
/// # Errors
/// Returns an error when the process cannot be inspected.
pub fn is_python_process(pid: libc::pid_t) -> Result<bool> {
    classify_python_runtime(runtime::get_py_runtime_address(pid))
}

/// Check for `PyRuntime` using the selected process-attach options.
///
/// # Errors
/// Returns an error when the process cannot be inspected.
pub fn is_python_process_with_options(
    pid: libc::pid_t,
    options: chronon_process::ProcessAttachOptions,
) -> Result<bool> {
    #[cfg(target_os = "linux")]
    {
        let process =
            chronon_process::LinuxProcess::without_liveness_check_with_options(pid, options);
        classify_python_runtime(runtime::get_py_runtime_address_with_process(&process))
    }

    #[cfg(target_os = "macos")]
    {
        let _ = options;
        is_python_process(pid)
    }
}

fn classify_python_runtime(result: Result<usize>) -> Result<bool> {
    match result {
        Ok(_) => Ok(true),
        Err(error) if error.is_not_python() => Ok(false),
        Err(error) => Err(error),
    }
}

/// Check a fork child when Linux cannot compare its address space with the
/// parent's. CPython updates the surviving thread's native ID after fork.
/// A vfork child still sees the parent's thread IDs until exec.
///
/// Return false if no Python thread matches the child's PID, or if the child
/// and parent use different PID namespaces. The caller checks for exec first.
/// Return an error if the process or the runtime data cannot be read.
#[cfg(target_os = "linux")]
pub fn forked_python_child_ready(
    pid: i32,
    options: chronon_process::ProcessAttachOptions,
) -> Result<bool> {
    use chronon_process::{LinuxProcess, RemoteAddress};

    let process = LinuxProcess::without_liveness_check_with_options(pid, options);
    let runtime = match runtime::get_py_runtime_address_with_process(&process) {
        Ok(addr) => RemoteAddress::new(addr),
        Err(err) if err.is_not_python() => return Ok(false),
        Err(err) => return Err(err),
    };
    let (offsets, _) = offsets::probe_debug_offsets(&process, runtime)
        .map_err(|err| Error::InvalidData(err.to_string()))?;
    let head = read_interpreters_head(&process, runtime, &offsets)?;
    if head.is_null() {
        return Ok(false);
    }

    // CPython reports the ID in the target's innermost PID namespace.
    let status =
        std::fs::read(format!("/proc/{pid}/status")).map_err(chronon_process::Error::from)?;
    let status = String::from_utf8_lossy(&status);
    let Some(leader) = status
        .lines()
        .find_map(|line| line.strip_prefix("NSpid:"))
        .and_then(|ids| ids.split_whitespace().last())
        .and_then(|id| id.parse::<u64>().ok())
    else {
        return Ok(false);
    };
    let main = find_main_interpreter(&process, head, &offsets)?;
    let spec = RemoteInterpreterStateReadSpec::new(
        &offsets,
        PythonRuntime::from_debug_offsets(&offsets),
        false,
    )?;
    let mut next = spec.read(&process, main)?.threads_head;
    let mut threads = ThreadStateWalk::default();
    while let Some(addr) = threads
        .visit(next)
        .map_err(|err| Error::InvalidData(err.to_string()))?
    {
        let state = RemoteThreadState::read(&process, addr, &offsets)?;
        if state.interp()? == main
            && state
                .native_thread_id()?
                .is_some_and(|id| id.as_u64() == leader)
        {
            let Some(parent) = status
                .lines()
                .find_map(|line| line.strip_prefix("PPid:"))
                .and_then(|id| id.trim().parse::<i32>().ok())
            else {
                return Ok(false);
            };
            // IDs can repeat across PID namespaces. Check only after a match,
            // since a waiting vfork child has no match on each poll.
            return Ok(std::fs::read_link(format!("/proc/{pid}/ns/pid"))?
                == std::fs::read_link(format!("/proc/{parent}/ns/pid"))?);
        }
        next = state.next()?;
    }
    Ok(false)
}
