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
//! use chronon_native_engine::{
//!     LinuxLiveCapture, LiveNativeCapture, NativeConfig, NativeUnwinderCore,
//! };
//!
//! let pid = 12345;
//!
//! // Step 1 — stop the thread.
//! // ProcessController ptrace-seizes every thread in /proc/<pid>/task/.
//! let mut ctl = ProcessController::new(pid);
//! ctl.seize_all_threads()?;
//! let tid_i32 = 12345;
//! let stop_token = ctl.stop_thread(tid_i32)?;
//!
//! // Step 2 — capture registers + stack while stopped.
//! // LinuxLiveCapture reads registers via ptrace(GETREGS) and copies
//! // 32 KiB of stack via process_vm_readv.  Wrap the result in a
//! // LiveNativeCapture to track the stopped/resumed state.
//! let capture = LinuxLiveCapture::new(pid, 32 * 1024);
//! let captured = LiveNativeCapture::capture(&capture, stop_token)
//!     .expect("capture failed -- is the thread stopped?");
//!
//! // Step 3 — resume the thread.
//! // The ThreadResumed token proves the thread is running again,
//! // which is required before unwinding the captured stack.
//! let resumed = ctl.continue_thread(stop_token, None)?;
//! let mut ready = captured
//!     .after_resume(resumed)
//!     .expect("resume token must match stopped capture");
//!
//! // Step 4 — unwind.
//! // The is_python_runtime callback marks CPython eval-loop frames so
//! // chronon-unwind can splice in Python frames later.  Pass |_| false
//! // if you don't care about Python.
//! let mut unwinder = NativeUnwinderCore::new(pid, NativeConfig::default());
//! let raw = unwinder.unwind_live_raw(&mut ready, |_pc| false)?;
//! let native_stack = unwinder.symbolize_stack(raw);
//!
//! // Step 5 — inspect the result.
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
//! // Don't forget to detach when you're done sampling.
//! ctl.detach_all();
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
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
//! [`NativeUnwinderCore::unwind_live_raw`] is the public live-process entry
//! point. It takes a `&mut LiveNativeCapture<ReadyToUnwind>` and returns the
//! raw (un-symbolized) stack; pair it with
//! [`NativeUnwinderCore::symbolize_stack`] to resolve addresses to function
//! names. Use this for live-process profiling -- the typestate ensures you
//! captured while the thread was stopped and only unwind after resuming it.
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
pub mod module_base;
pub mod module_traits;
pub mod symbols;
pub mod types;
pub mod unwinder_core;
pub mod utils;

#[cfg(target_os = "macos")]
pub(crate) type FramehopSectionData = crate::macos::SectionBytes;
#[cfg(target_os = "linux")]
pub(crate) type FramehopSectionData = crate::linux::ElfSectionData;
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) type FramehopSectionData = std::sync::Arc<[u8]>;

#[cfg(target_os = "macos")]
pub use capture::MacOSLiveCapture;
pub use capture::{CapturedWhileStopped, LiveNativeCapture, ReadyToUnwind};
#[cfg(target_os = "linux")]
pub use capture::{CoreFileCapture, LinuxLiveCapture};
pub use error::{Error, Result};
pub use module_base::ModuleImageBase;
pub use module_traits::{ModuleInfoRecord, ModuleSource};
pub use symbols::{SymModule, SymbolizerWrapper, SymbolsRc};
pub use types::{
    basename_start, NativeConfig, NativeFrame, NativeFramehopErrorKind, NativeStack, NativeSymbol,
    NativeSymbolRef, NativeUnwindStopReason, NativeUnwinderStats, SourceLocation,
};
pub use unwinder_core::NativeUnwinderCore;
pub use utils::{is_python_module, path_to_name};
