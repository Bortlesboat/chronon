//! Process memory, register types, and thread-capture contracts.
//!
//! This is the foundation crate for chronon. It provides:
//!
//! - **[`ProcessMemory`]** -- Trait for reading/writing another process's
//!   memory, with platform backends (ptrace on Linux, Mach VM on macOS,
//!   Linux core files, and mocks for testing).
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
//! # Testing with a mock process
//!
//! ```rust
//! use chronon_process::{Error, MockProcess, ProcessMemory, RemoteAddress, StructOffset};
//!
//! let mock = MockProcess::new(42);
//!
//! let base: usize = 0x1000;
//! mock.set_value(base, 0xDEAD_BEEF_u64);
//! mock.set_value(base + 8, 0xCAFE_u32);
//!
//! let addr = RemoteAddress::new(base);
//! let ptr = mock.read_u64(addr)?;
//! assert_eq!(ptr, 0xDEAD_BEEF);
//!
//! let tag_addr = addr.checked_offset(StructOffset::new(8))
//!     .ok_or_else(|| Error::InvalidData("tag address overflow".into()))?;
//! let tag = mock.read_u32(tag_addr)?;
//! assert_eq!(tag, 0xCAFE);
//! # Ok::<(), Error>(())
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
//! use chronon_process::capture::{CapturedState, StackAccess, ThreadCapture};
//! use chronon_process::{CapturedRegs, NativeThreadId, X86_64Regs};
//!
//! struct ReplayCapture {
//!     stack_snapshot: Vec<u8>,
//!     stack_base: u64,
//!     instruction_pointer: u64,
//! }
//!
//! impl ThreadCapture for ReplayCapture {
//!     fn capture_inner(&self, tid: NativeThreadId) -> chronon_process::Result<CapturedState> {
//!         let regs = X86_64Regs::new(
//!             self.instruction_pointer,
//!             self.stack_base,
//!             self.stack_base + self.stack_snapshot.len() as u64,
//!         );
//!         Ok(CapturedState {
//!             thread_identity: tid.into(),
//!             regs: CapturedRegs::X86_64(regs),
//!             stack: StackAccess::Buffer {
//!                 data: self.stack_snapshot.clone(),
//!                 base: self.stack_base,
//!             },
//!         })
//!     }
//! }
//! ```
#[cfg(target_os = "linux")]
mod auxv;
pub mod capture;
pub mod children;
pub mod elf;
#[cfg(target_os = "linux")]
pub mod proc_maps;
pub mod process;
pub mod startup;
pub mod state;
#[cfg(target_os = "linux")]
pub mod syscall;
pub mod types;

pub use capture::{CapturedState, StackAccess, ThreadCapture};
pub use nix::unistd::Pid;
pub use process::{
    attach, command_line, environment_variable, environment_variables, executable_path,
    process_owner, MockProcess, Process, ProcessMemory, RemoteRead,
};
pub use state::{
    confirm_exit_immediate, CpuState, ProcessExitState, ProcessExitWatcher, ProcessImageIdentity,
};
#[cfg(target_os = "macos")]
pub use types::address::LibprocThreadHandle;
pub use types::address::{AddressDiff, NativeThreadId, RemoteAddress, StructOffset};
pub use types::error::{
    BinaryFormat, Error, ErrorContext, MergeAlignmentCause, NativeFramehopErrorKind,
    PermissionDeniedCause, PyLongOverflowCause, RemoteObjectErrorCause, RemoteObjectKind, Result,
};
pub use types::registers::{Aarch64Regs, CapturedRegs, X86_64Regs};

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
pub use process::linux::LinuxProcess;

#[cfg(target_os = "linux")]
pub use process::corefile::{CoreFileProcess, CoreThreadState, LibDiscoveryMethod, SharedLibrary};

#[cfg(target_os = "macos")]
pub use process::macos::MacOSProcess;

#[macro_export]
macro_rules! debug_log {
    ($name:literal, $fmt:literal) => {
        tracing::event!(name: $name, tracing::Level::TRACE, $fmt)
    };
    ($name:literal, $fmt:literal, $($arg:tt)*) => {
        tracing::event!(name: $name, tracing::Level::TRACE, $fmt, $($arg)*)
    };
}
