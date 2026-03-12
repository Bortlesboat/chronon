//! DWARF-based native stack unwinding and symbol resolution.
//!
//! This crate takes a captured thread snapshot (CPU registers + a chunk of
//! stack memory) and walks the call stack using DWARF unwind info or frame
//! pointers, producing a [`NativeStack`] of [`NativeFrame`]s with program
//! counters, symbol names, source files, and line numbers.
//!
//! Use this crate directly when you need to build a custom capture backend,
//! unwind native stacks outside of chronon's profiling pipeline, or control
//! module loading and symbolization yourself.
//!
//! # How to get from a PID to stack frames in a live process
//!
//! ```rust,ignore
//! use chronon_suspend::ProcessController;
//! use chronon_native_engine::{LinuxLiveCapture, NativeConfig, NativeUnwinderCore};
//! use chronon_process::capture::ThreadCapture;
//! use chronon_process::NativeThreadId;
//!
//! let pid = 12345;
//!
//! // Step 1 — stop the thread.
//! // ProcessController ptrace-seizes every thread in /proc/<pid>/task/.
//! let mut ctl = ProcessController::new(pid);
//! ctl.seize_all_threads()?;
//!
//! // Step 2 — capture registers + stack.
//! // LinuxLiveCapture reads registers via ptrace(GETREGS) and copies
//! // 32 KiB of stack via process_vm_readv.  The returned CapturedState
//! // contains a CapturedRegs (RIP, RSP, RBP) and a stack buffer.
//! let capture = LinuxLiveCapture::new(pid, 32 * 1024);
//! let tid = NativeThreadId::new(12345);
//! let mut state = capture.capture_inner(tid)
//!     .expect("capture failed -- is the thread stopped?");
//!
//! // Step 3 — unwind.
//! // The is_python_runtime callback marks CPython eval-loop frames so
//! // chronon-unwind can splice in Python frames later.  Pass |_| false
//! // if you don't care about Python.
//! let mut unwinder = NativeUnwinderCore::new(pid, NativeConfig::default());
//! let native_stack = unwinder.unwind(&mut state, |_pc| false)?;
//!
//! // Step 4 — inspect the result.
//! // NativeStack is ordered innermost (top of stack) to outermost (main).
//! println!("{} frames (truncated={})", native_stack.len(), native_stack.is_truncated());
//! for frame in native_stack.frames() {
//!     if let Some(sym) = &frame.symbol {
//!         // sym.name:   function name (e.g. "PyEval_EvalFrameDefault")
//!         // sym.module: shared library (e.g. "libpython3.13.so")
//!         // sym.file:   source path (if debug info is available)
//!         // sym.line:   source line number
//!         println!("  0x{:016x}  {} [{}:{}]",
//!             frame.pc, sym.name, sym.module, sym.line.unwrap_or(0));
//!     } else {
//!         println!("  0x{:016x}  <unknown>", frame.pc);
//!     }
//! }
//!
//! // Don't forget to let the process continue.
//! ctl.detach_all();
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! # How to get from a core file to frames
//!
//! ```rust,ignore
//! use chronon_process::{CoreFileProcess, LibDiscoveryMethod};
//! use chronon_native_engine::{CoreFileCapture, NativeConfig, NativeUnwinderCore};
//! use chronon_process::capture::ThreadCapture;
//! use chronon_process::NativeThreadId;
//!
//! // Open the core file: this parses ELF headers, PT_LOAD segments,
//! // and NT_PRSTATUS notes.
//! let core = CoreFileProcess::open(
//!     std::path::Path::new("python.core"),
//!     LibDiscoveryMethod::Auto,
//! )?;
//!
//! // Extract per-thread register state from the core.
//! let thread_states = core.parse_thread_states()?;
//!
//! // Wrap in a CoreFileCapture.  Unlike LinuxLiveCapture (which copies a
//! // stack buffer), this reads stack memory on demand from the core's
//! // PT_LOAD segments via a closure.
//! let capture = CoreFileCapture::new(thread_states.clone(), core.clone());
//!
//! let mut unwinder = NativeUnwinderCore::new(0, NativeConfig::default());
//!
//! for ts in &thread_states {
//!     let tid = NativeThreadId::new(ts.tid as u64);
//!     if let Some(mut state) = capture.capture_inner(tid) {
//!         let stack = unwinder.unwind(&mut state, |_| false)?;
//!         println!("tid={}: {} frames", ts.tid, stack.len());
//!         for frame in stack.frames() {
//!             println!("  {}", frame.func_name());
//!         }
//!     }
//! }
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//! # Configuring the unwinder
//!
//! [`NativeConfig`] controls stack capture size, symbolization, inline frame
//! expansion, and the maximum frame depth.
//!
//! ```rust,ignore
//! use chronon_native_engine::NativeConfig;
//!
//! let cfg = NativeConfig::new()
//!     .with_stack_size(64 * 1024)   // capture more stack (default 32 KiB)
//!     .with_symbolize(true)         // resolve addresses to function names
//!     .with_inline_frames(true)     // expand inlined call sites
//!     .with_max_frames(512);        // limit frame depth
//! ```
//!
//! # Unwind methods
//!
//! [`NativeUnwinderCore`] has three entry points depending on what kind
//! of captured state you have:
//!
//! [`NativeUnwinderCore::unwind`] takes a `&mut CapturedState` (what
//! `capture_inner()` returns). This is the one you'll use in the examples
//! above and the most common entry point.
//!
//! [`NativeUnwinderCore::unwind_from_captured`] takes a
//! `&CapturedThreadState`, which is the crate's own struct containing a
//! `Vec<u8>` stack buffer and a `stack_base` address. Use this if you're
//! constructing thread state from your own data source.
//!
//! [`NativeUnwinderCore::unwind_with_memory_reader`] takes raw
//! `CapturedRegs` and a `FnMut(u64) -> Result<u64, ()>` for reading stack
//! memory. This is the most flexible -- you provide registers and a read
//! callback, and the unwinder doesn't care where they came from.
//!
//! # Utilities
//!
//! ```rust
//! use chronon_native_engine::utils::{is_python_module, path_to_name};
//!
//! assert!(is_python_module("libpython3.13.so.1.0"));
//! assert!(!is_python_module("libstdc++.so.6"));
//!
//! let name = path_to_name(std::path::Path::new("/usr/lib/libpython3.13.so"));
//! assert_eq!(name, "libpython3.13.so");
//! ```
pub mod capture;
pub mod error;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod module_traits;
pub mod symbols;
pub mod types;
pub mod unwinder_core;
pub mod utils;

#[cfg(target_os = "macos")]
pub(crate) type FramehopSectionData = crate::macos::SectionBytes;
#[cfg(not(target_os = "macos"))]
pub(crate) type FramehopSectionData = std::sync::Arc<[u8]>;

pub use capture::CapturedThreadState;
#[cfg(target_os = "macos")]
pub use capture::MacOSLiveCapture;
#[cfg(target_os = "linux")]
pub use capture::{CoreFileCapture, LinuxLiveCapture};
pub use error::{Error, Result};
pub use module_traits::{ModuleInfoRecord, ModuleSource};
pub use symbols::{SymModule, SymbolizerWrapper, SymbolsRc};
pub use types::{
    NativeConfig, NativeFrame, NativeFramehopErrorKind, NativeStack, NativeSymbol,
    NativeUnwindStopReason, NativeUnwinderStats,
};
pub use unwinder_core::NativeUnwinderCore;
pub use utils::{is_python_module, path_to_name};
