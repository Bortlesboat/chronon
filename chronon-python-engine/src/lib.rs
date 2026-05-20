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
//! use chronon_process::{attach, ProcessMemory, RemoteAddress};
//!
//! let pid = 12345;
//!
//! // Quick check: does this PID expose CPython's runtime marker?
//! if !is_python_process(pid) {
//!     println!("not a Python process");
//!     return Ok(());
//! }
//!
//! // Locate the mapped CPython runtime data in the target's address space.
//! let runtime_addr = runtime::search::get_py_runtime_address(pid)?;
//! println!("_PyRuntime is at 0x{runtime_addr:x}");
//!
//! // Read and parse the debug offsets table to get the Python version.
//! // This table (available in upstream CPython 3.13+ and Chronon's patched
//! // 3.12 runtime) also tells us the byte offset of every internal field we
//! // need for frame walking.
//! let handle = attach(pid)?;
//! let size = offsets::debug_offsets_size_for_version(3, 13).unwrap();
//! let raw = handle.read_memory(RemoteAddress::new(runtime_addr), size)?;
//! if let Some(parsed) = offsets::parse_debug_offsets(&raw) {
//!     println!("Python {}.{}.{}",
//!         parsed.major_version(),
//!         parsed.minor_version(),
//!         parsed.micro_version(),
//!     );
//! }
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
//! [`runtime::search`] handles step 1, [`offsets`] handles step 2, and the
//! typed readers in [`objects`] ([`RemoteInterpreterFrame`],
//! [`RemoteThreadState`], [`RemoteCodeObject`]) handle steps 3-5. All
//! memory reads go through `chronon-process`'s `ProcessMemory` trait, so
//! the same code works against live processes and Linux core files.
//!
//! # Building custom CPython tooling
//!
//! If you're building something beyond what `chronon-unwind` provides --
//! for example, reading GC state, inspecting Python objects, or walking
//! frames with custom logic -- this crate gives you the building blocks.
//!
//! [`PythonRuntime`] is an enum that encodes version-specific behavior
//! (GIL vs free-threaded, 3.13 vs 3.14+). It's constructed from the debug
//! offsets and provides methods like `is_free_threaded()`,
//! `normalize_code_addr()`, and `is_thread_active()` that abstract over
//! version differences. The typed readers ([`RemoteInterpreterFrame`],
//! [`RemoteCodeObject`], [`RemoteThreadState`], [`RemoteUnicodeObject`])
//! know how to read their respective CPython structs from process memory
//! given the debug offsets.
//!
//! The [`buffer`] module provides low-level helpers for extracting typed
//! fields from byte slices:
//!
//! ```rust
//! use chronon_python_engine::buffer::{get_member_u64, get_member_i32};
//!
//! // Simulate a struct read from process memory into a local buffer.
//! let mut buf = vec![0u8; 0x28];
//! buf[0x10..0x18].copy_from_slice(&42u64.to_ne_bytes());
//! buf[0x20..0x24].copy_from_slice(&(-1i32).to_ne_bytes());
//!
//! let val = get_member_u64(&buf, 0x10);
//! assert_eq!(val, 42);
//!
//! let neg = get_member_i32(&buf, 0x20);
//! assert_eq!(neg, -1);
//! ```
//!
//! # Version handling
//!
//! ```rust
//! use chronon_python_engine::is_prerelease_version;
//!
//! // Python encodes its version as 0xMMmmrrSS.
//! assert!(is_prerelease_version(0x030D_00A0));  // 3.13.0a0
//! assert!(!is_prerelease_version(0x030D_00F0)); // 3.13.0 final
//! ```
pub mod buffer;
pub mod constants;
pub mod objects;
pub mod offsets;
pub mod runtime;
pub mod types;

// Re-export key types at crate root for convenience
pub use buffer::{
    get_member_address, get_member_i32, get_member_i64, get_member_i8, get_member_isize,
    get_member_u32, get_member_u64, get_member_usize, BufferReadable, RemoteStructReadSize,
};
pub use objects::{
    make_frame_info, make_location_info, parse_linetable, read_frame_locals, read_ptr,
    read_py_bytes, read_py_long, read_py_str, LocalBinding, NodeKind,
};
pub use objects::{
    RemoteBytesObject, RemoteCodeObject, RemoteGcRuntimeState, RemoteInterpreterFrame,
    RemoteThreadState, RemoteUnicodeObject,
};
pub use runtime::PythonRuntime;
pub use types::address::{
    CodeObjectAddr, CodeObjectMarker, FrameAddr, FrameMarker, InterpreterStateAddr,
    InterpreterStateMarker, ObjectAddr, ObjectType, PythonThreadId, ThreadStateAddr,
    ThreadStateMarker,
};
pub use types::frame::{
    FrameInfo, FrameWalkContext, LocationInfo, StackChunkInfo, StackChunkList, SYNTHETIC_FILENAME,
};
pub use types::profiling::{ProfilingMode, ThreadSelection, ThreadState};
pub use types::tlbc::TLBCIndex;

use chronon_process::Error;

/// Check if a Python version is a pre-release (alpha, beta, rc).
#[must_use]
pub fn is_prerelease_version(version: u64) -> bool {
    // Python version hex: 0xMMmmrrSS where SS has high nibble 0xF for final releases
    (version & 0xF0) != 0xF0
}

/// Validate that debug offsets have a valid cookie.
///
/// # Errors
/// Returns an error if the debug offsets cookie is invalid.
pub fn validate_debug_offsets(
    debug_offsets: &offsets::PyDebugOffsets,
) -> chronon_process::Result<()> {
    if !debug_offsets.validate_cookie() {
        return Err(Error::RuntimeError(
            "Can't determine the Python version of the remote process".to_string(),
        ));
    }

    Ok(())
}

/// Check if a process is a Python process by looking for `PyRuntime`.
///
/// Returns `false` for any error including EACCES; use
/// [`try_is_python_process`] to distinguish "not Python" from "couldn't tell".
#[must_use]
pub fn is_python_process(pid: libc::pid_t) -> bool {
    try_is_python_process(pid).is_ok()
}

/// Fallible variant of [`is_python_process`]: `Ok(())` is Python,
/// `Err(_)` with `is_not_python()` is genuinely not Python, any other
/// `Err(_)` is a probe failure (typically EACCES on `/proc/<pid>/maps`).
pub fn try_is_python_process(pid: libc::pid_t) -> chronon_process::Result<()> {
    runtime::search::get_py_runtime_address(pid).map(|_| ())
}

pub use chronon_process::startup::is_python_module;

#[macro_export]
macro_rules! debug_log {
    ($name:literal, $fmt:literal) => {
        tracing::event!(name: $name, tracing::Level::TRACE, $fmt)
    };
    ($name:literal, $fmt:literal, $($arg:tt)*) => {
        tracing::event!(name: $name, tracing::Level::TRACE, $fmt, $($arg)*)
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_prerelease_version() {
        // GIVEN
        let alpha_version = 0x030D_00A0; // 3.13.0a0
        let final_version = 0x030D_00F0; // 3.13.0 final

        // WHEN / THEN
        assert!(is_prerelease_version(alpha_version));
        assert!(!is_prerelease_version(final_version));
    }
}
