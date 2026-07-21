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
//! use chronon_process::{attach, ProcessMemory, RemoteAddress, StructOffset};
//!
//! let handle = attach(12345)?;
//!
//! // Read a u64 from the target process.
//! let val = handle.read_u64(RemoteAddress::new(0x7f_0000_1000))?;
//! println!("value = 0x{val:016x}");
//!
//! // Read a field at a struct offset.
//! let base = RemoteAddress::new(0x7f_0000_2000);
//! let thread_id = handle.read_u64(base + StructOffset::new(0x10))?;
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
//! use chronon_process::{MockProcess, ProcessMemory, RemoteAddress, StructOffset};
//!
//! let mock = MockProcess::new(42);
//!
//! let base: usize = 0x1000;
//! mock.set_value(base, 0xDEAD_BEEF_u64);
//! mock.set_value(base + 8, 0xCAFE_u32);
//!
//! let addr = RemoteAddress::new(base);
//! let ptr = mock.read_u64(addr).unwrap();
//! assert_eq!(ptr, 0xDEAD_BEEF);
//!
//! let tag = mock.read_u32(addr + StructOffset::new(8)).unwrap();
//! assert_eq!(tag, 0xCAFE);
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
//!     fn capture_inner(&self, tid: NativeThreadId) -> Option<CapturedState> {
//!         let regs = X86_64Regs::new(
//!             self.instruction_pointer,
//!             self.stack_base,
//!             self.stack_base + self.stack_snapshot.len() as u64,
//!         );
//!         Some(CapturedState {
//!             tid: tid.as_u64() as i32,
//!             regs: CapturedRegs::X86_64(regs),
//!             stack: StackAccess::Buffer {
//!                 data: self.stack_snapshot.clone(),
//!                 base: self.stack_base,
//!             },
//!         })
//!     }
//! }
//! ```
pub mod capture;
pub mod children;
pub mod elf;
pub mod process;
pub mod startup;
pub mod state;
pub mod types;

pub use capture::{CapturedState, StackAccess, ThreadCapture};
pub use process::{attach, environment_variable, MockProcess, Process, ProcessMemory, RemoteRead};
pub use state::{
    confirm_exit_immediate, poll_exit_watcher, try_new_exit_watcher, CpuState, ProcessExitState,
    ProcessExitWatcher, ProcessImageIdentity,
};
pub use types::address::{AddressDiff, NativeThreadId, RemoteAddress, StructOffset};
pub use types::error::{Error, ErrorContext, MergeAlignmentCause, Result};
pub use types::registers::{Aarch64Regs, CapturedRegs, X86_64Regs};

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
