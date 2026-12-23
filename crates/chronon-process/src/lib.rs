#![cfg(any(target_os = "linux", target_os = "macos"))]

//! Process memory, register types, and thread-capture contracts.
//!
//! This is the foundation crate for chronon. It provides:
//!
//! - **[`ProcessMemory`]** -- Trait for reading/writing another process's
//!   memory, with platform backends (ptrace on Linux, Mach VM on macOS,
//!   and Linux core files).
//!
//! - **Address types** -- [`RemoteAddress`], [`StructOffset`], and
//!   [`NativeThreadId`] prevent accidentally mixing target-process
//!   addresses with local pointers. These and the frame, stack, and
//!   thread-status types are defined in `chronon-model` and re-exported here.
//!
//! - **Register types** -- [`CapturedRegs`] wraps platform-specific CPU
//!   registers ([`X86_64Regs`], [`Aarch64Regs`]). Used by core file
//!   parsing and thread capture backends.
//!
//! - **Thread capture** -- `chronon-native-engine::ThreadCapture` defines how backends
//!   (live ptrace, Mach VM, core files) capture thread state (registers +
//!   stack memory) for DWARF-based native unwinding.
//!
//! # Reading memory from a live process
//!
//! ```rust,no_run
//! use chronon_process::{attach, Error, Pid, ProcessMemory, RemoteAddress, StructOffset};
//!
//! let handle = attach(Pid::from_raw(12345))?;
//!
//! // Read a u64 from the target process.
//! let val = handle.read_u64(RemoteAddress::new(0x7f_0000_1000))?;
//! println!("value = 0x{val:016x}");
//!
//! // Read a field at a struct offset.
//! let base = RemoteAddress::new(0x7f_0000_2000);
//! let thread_id_addr = base.checked_offset(StructOffset::new(0x10))
//!     .ok_or_else(|| Error::InvalidData("thread id address overflow".into()))?;
//! let thread_id = handle.read_u64(thread_id_addr)?;
//!
//! // Bulk read into a local buffer.
//! let buf = handle.read_memory(base, 256)?;
//! println!("first 16 bytes: {:?}", &buf[..16]);
//! # Ok::<(), chronon_process::Error>(())
//! ```
//!
//! # Reading memory from a Linux core file
//!
//! ```rust,no_run
//! #[cfg(target_os = "linux")]
//! {
//!     use chronon_process::{CoreFileProcess, LibDiscoveryMethod, ProcessMemory, RemoteAddress};
//!
//!     let core = CoreFileProcess::open(
//!         std::path::Path::new("python.core"),
//!         LibDiscoveryMethod::Auto,
//!     )?;
//!
//!     for ts in core.parse_thread_states()? {
//!         println!("tid={} regs={:?}", ts.tid, ts.regs);
//!     }
//!
//!     for lib in core.shared_libs() {
//!         println!("{}: {lib:?}", lib.path().display());
//!     }
//!
//!     let val: u64 = core.read_u64(RemoteAddress::new(0x7f00_0000))?;
//! }
//! # Ok::<(), chronon_process::Error>(())
//! ```
//!
//! # Writing a custom thread capture backend
//!
//! Native capture contracts are provided by chronon-native-engine.

#[cfg(target_os = "linux")]
mod auxv;
pub mod children;
/// Executable lookup and validation.
pub mod command;
pub mod elf;
mod error;
#[cfg(target_os = "linux")]
pub mod otel_context;
#[cfg(target_os = "linux")]
pub mod proc_maps;
pub mod process;
mod python;
pub mod state;
#[cfg(target_os = "linux")]
pub mod syscall;
mod types;

pub use chronon_model::{
    basename_start, unresolved_module_display_name, ActivityRank, EntryFrameState, FrameInfo,
    FrameList, FrameListIter, FrameRef, HybridFrame, InvalidNativeThreadId, LocationInfo,
    NativeFrame, NativeFrameKind, NativeFrameResolution, NativeModule, NativeModuleBase,
    NativeModuleRef, NativeOffsetOrigin, NativeSymbol, NativeSymbolPath, NativeSymbolRef,
    NativeThreadId, ProfilingMode, RemoteAddress, SourceLocation, StructOffset, ThreadStatus,
    TraceContext, UnresolvedFrameIdentity, SYNTHETIC_FILENAME,
};
pub use error::{
    error_chain, is_permission_denied, is_process_gone, is_self_ptrace_denied, os_error_code,
    Error, ErrorContext, MemoryOperation, ObjectFormat, PermissionDeniedCause, Result,
};
pub use nix::unistd::Pid;
pub use process::{
    attach, command_line, environment_variables, executable_path, process_name, process_owner,
    Process, ProcessAttachOptions, ProcessMemory, RemoteRead,
};
pub use python::{is_python_executable_name, is_python_module, lib_name_matches_libpython};
#[cfg(target_os = "macos")]
pub use types::libproc::LibprocThreadHandle;
pub use types::registers::{Aarch64Regs, CapturedRegs, X86_64Regs};

/// Convert the unsigned process identifier returned by [`std::process::Child`]
/// into the signed identifier used by Unix process APIs.
///
/// # Errors
///
/// Returns [`Error::ProcessIdOutOfRange`] when the identifier exceeds `i32`.
pub fn process_id_from_u32(pid: u32) -> Result<i32> {
    i32::try_from(pid).map_err(|_| Error::ProcessIdOutOfRange { pid })
}

#[cfg(target_os = "linux")]
pub use process::linux::{
    inherit_memory, open_memory, resolve_reader, LinuxMemoryReader, LinuxProcess,
    UnknownMemoryReader,
};

#[cfg(target_os = "linux")]
pub use process::corefile::{CoreFileProcess, LibDiscoveryMethod};

#[macro_export]
/// Emits a named trace event without changing the caller's target.
macro_rules! debug_log {
    ($name:literal, $fmt:literal) => {
        tracing::event!(name: $name, tracing::Level::TRACE, $fmt)
    };
    ($name:literal, $fmt:literal, $($arg:tt)*) => {
        tracing::event!(name: $name, tracing::Level::TRACE, $fmt, $($arg)*)
    };
}
