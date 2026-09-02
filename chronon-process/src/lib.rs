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
//!   addresses with local pointers.
//!
//! - **Register types** -- [`CapturedRegs`] wraps platform-specific CPU
//!   registers ([`X86_64Regs`], [`Aarch64Regs`]). Used by core file
//!   parsing and thread capture backends.
//!
//! - **Thread capture** -- [`capture::ThreadCapture`] defines how backends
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
//!         println!(
//!             "{}: base=0x{:x} size=0x{:x}",
//!             lib.path.display(),
//!             lib.avma_start,
//!             lib.avma_end - lib.avma_start,
//!         );
//!     }
//!
//!     let val: u64 = core.read_u64(RemoteAddress::new(0x7f00_0000))?;
//! }
//! # Ok::<(), chronon_process::Error>(())
//! ```
//!
//! # Writing a custom thread capture backend
//!
//! Implement [`capture::ThreadCapture`] to provide thread state (registers
//! + stack memory) for DWARF-based native unwinding:
//!
//! ```rust,no_run
//! use chronon_process::capture::{
//!     CapturedState, CapturedThreadIdentity, StackAccess, ThreadCapture,
//! };
//! use chronon_process::{CapturedRegs, X86_64Regs};
//!
//! struct ReplayCapture {
//!     stack_snapshot: Vec<u8>,
//!     stack_base: u64,
//!     instruction_pointer: u64,
//! }
//!
//! impl ThreadCapture for ReplayCapture {
//!     fn capture_inner(
//!         &self,
//!         identity: CapturedThreadIdentity,
//!     ) -> chronon_process::Result<CapturedState> {
//!         let stack = self.stack_snapshot.clone();
//!         let stack_base = self.stack_base;
//!         let regs = X86_64Regs {
//!             rip: self.instruction_pointer,
//!             rsp: self.stack_base,
//!             rbp: self.stack_base + self.stack_snapshot.len() as u64,
//!         };
//!         Ok(CapturedState {
//!             regs: CapturedRegs::X86_64(regs),
//!             syscall: chronon_process::syscall::SyscallCapture::Unavailable,
//!             stack: StackAccess::Reader(Box::new(move |address| {
//!                 let offset = usize::try_from(address.checked_sub(stack_base)?).ok()?;
//!                 let bytes: [u8; 8] = stack.get(offset..offset.checked_add(8)?)?.try_into().ok()?;
//!                 Some(u64::from_ne_bytes(bytes))
//!             })),
//!         })
//!     }
//! }
//! ```
#[cfg(target_os = "linux")]
mod auxv;
pub mod capture;
pub mod children;
pub mod command;
pub mod elf;
mod error;
#[cfg(target_os = "linux")]
pub mod proc_maps;
pub mod process;
mod python;
pub mod state;
#[cfg(target_os = "linux")]
pub mod syscall;
mod types;

pub use capture::ThreadCapture;
pub use error::{
    error_chain, is_permission_denied, is_process_gone, is_self_ptrace_denied, os_error_code,
    Error, ErrorContext, MemoryOperation, ObjectFormat, PermissionDeniedCause, Result,
};
pub use nix::unistd::Pid;
pub use process::{
    attach, command_line, environment_variables, executable_path, process_owner, Process,
    ProcessAttachOptions, ProcessMemory, RemoteRead,
};
pub use python::{is_python_executable_name, is_python_module, lib_name_matches_libpython};
#[cfg(target_os = "macos")]
pub use types::address::LibprocThreadHandle;
pub use types::address::{NativeThreadId, RemoteAddress, StructOffset};
pub use types::frame::{EntryFrameState, FrameInfo, LocationInfo, SYNTHETIC_FILENAME};
pub use types::native::{
    unresolved_module_display_name, NativeConfig, NativeFrame, NativeFrameKind,
    NativeFrameResolution, NativeFramehopErrorKind, NativeModule, NativeModuleBase,
    NativeModuleRef, NativeStack, NativeSymbol, NativeSymbolPath, NativeSymbolRef,
    NativeSymbolizationMode, NativeUnwindStopReason, NativeUnwinderStats, RawNativeFrame,
    RawNativeStack, SourceLocation, UnresolvedFrameIdentity,
};
pub use types::registers::{Aarch64Regs, CapturedRegs, X86_64Regs};
pub use types::sample::{ActivityRank, ProfilingMode, ThreadStatus};
pub use types::stack::{FrameList, FrameListIter, FrameRef, HybridFrame};

/// Index of the basename within a path string, or 0 if no `/` is present.
#[inline]
#[must_use]
pub fn basename_start(path: &str) -> usize {
    memchr::memrchr(b'/', path.as_bytes()).map_or(0, |index| index + 1)
}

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
pub use process::linux::{resolve_reader, LinuxMemoryReader, LinuxProcess, UnknownMemoryReader};

#[cfg(target_os = "linux")]
pub use process::corefile::{CoreFileProcess, LibDiscoveryMethod};

#[macro_export]
macro_rules! debug_log {
    ($name:literal, $fmt:literal) => {
        tracing::event!(name: $name, tracing::Level::TRACE, $fmt)
    };
    ($name:literal, $fmt:literal, $($arg:tt)*) => {
        tracing::event!(name: $name, tracing::Level::TRACE, $fmt, $($arg)*)
    };
}
