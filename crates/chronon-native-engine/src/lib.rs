#![cfg(any(target_os = "linux", target_os = "macos"))]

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
//!     LinuxLiveCapture, NativeConfig, NativeStackSymbolizer, NativeUnwinderCore,
//! };
//! use chronon_process::{
//!     capture::CapturedThreadIdentity, NativeThreadId, ThreadCapture,
//! };
//! use std::num::NonZeroUsize;
//!
//! let pid = 12345;
//!
//! // Step 1: stop the thread.
//! // ProcessController ptrace-seizes every thread in /proc/<pid>/task/.
//! let mut ctl = ProcessController::new(pid);
//! ctl.seize_all_threads()?;
//! let tid = NativeThreadId::try_from(12345_u64)?;
//! let stopped = ctl.stop_thread_scoped(tid)?;
//!
//! // Step 2: capture registers + stack while stopped.
//! // LinuxLiveCapture reads registers via ptrace(GETREGS) and copies
//! // 32 KiB of stack via process_vm_readv.
//! let capture = LinuxLiveCapture::new(
//!     pid,
//!     NonZeroUsize::new(32 * 1024).unwrap_or(NonZeroUsize::MIN),
//! );
//! let mut captured = capture.capture_inner(CapturedThreadIdentity::Native(tid))?;
//!
//! // Step 3: resume the thread.
//! // Linux capture owns the complete stack snapshot, so resume before doing
//! // the slower frame walk.
//! stopped.resume(None)?;
//!
//! // Step 4: unwind.
//! // The is_python_runtime callback marks CPython runtime activations for
//! // callers that want to filter them. Pass |_| false to keep every frame.
//! let config = NativeConfig::default();
//! let mut unwinder = NativeUnwinderCore::new(config);
//! let mut symbolizer = NativeStackSymbolizer::new(pid, config)?;
//! let raw = unwinder.unwind_captured_raw(&mut captured, |_pc| false)?;
//! let native_stack = unwinder.process_stack(&mut symbolizer, raw);
//!
//! // Step 5: inspect the result.
//! // NativeStack is ordered innermost (top of stack) to outermost (main).
//! println!(
//!     "{} frames ({:?})",
//!     native_stack.frames().len(),
//!     native_stack.stop_reason
//! );
//! for frame in native_stack.frames() {
//!     if let Some(sym) = frame.symbol() {
//!         // sym.name:   function name (e.g. "PyEval_EvalFrameDefault")
//!         // sym.module(): shared library (e.g. "libpython3.13.so")
//!         // sym.file(): source path (if debug info is available)
//!         // sym.line(): source line number
//!         println!("  0x{:016x}  {} [{}:{}]",
//!             frame.pc, sym.name, sym.module(), sym.line().unwrap_or(0));
//!     } else {
//!         println!("  0x{:016x}  <unknown>", frame.pc);
//!     }
//! }
//!
//! // Dropping the controller resumes any stopped threads and detaches.
//! drop(ctl);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! # Configuring the unwinder
//!
//! [`NativeConfig`] controls symbolization, inline frame expansion, and the
//! maximum frame depth.
//!
//! ```rust,ignore
//! use chronon_native_engine::NativeConfig;
//! use std::num::NonZeroUsize;
//!
//! let cfg = NativeConfig {
//!     inline_frames: true,
//!     max_frames: NonZeroUsize::new(512)?,
//!     ..NativeConfig::default()
//! };
//! ```
//!
//! # Unwind methods
//!
//! [`NativeUnwinderCore::unwind_captured_raw`] walks an existing
//! [`crate::capture_contract::CapturedState`] and returns the
//! raw (un-symbolized) stack; pair it with
//! [`NativeUnwinderCore::process_stack`] to resolve addresses to function
//! names. The caller owns platform sequencing: Linux resumes before this call;
//! macOS completes the raw walk before resuming because its reader can fall
//! back to task memory.
//!
mod capture;
mod error;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
mod module_base;
mod module_traits;
mod native_unwinder;
mod symbols;
mod unwinder_core;
mod utils;

#[cfg(target_os = "macos")]
pub(crate) type FramehopSectionData = crate::macos::SectionBytes;
#[cfg(target_os = "linux")]
pub(crate) type FramehopSectionData = crate::linux::ElfSectionData;

#[cfg(target_os = "macos")]
pub use capture::MacOSLiveCapture;
#[cfg(target_os = "linux")]
pub use capture::{CoreFileCapture, LinuxLiveCapture};
pub use chronon_process::{
    unresolved_module_display_name, NativeFrame, NativeFrameKind, NativeFrameResolution,
    NativeModule, NativeModuleRef, NativeSymbol, NativeSymbolRef, SourceLocation,
    UnresolvedFrameIdentity,
};
pub use error::{Error, Result};
#[cfg(target_os = "linux")]
pub use linux::{CoreModuleLoader, ModuleManager, RDebugReader};
#[cfg(target_os = "macos")]
pub use macos::{find_thread_act, get_thread_identifier, DyldModuleManager, ThreadIdentifierInfo};
pub(crate) use module_base::ModuleImageBase;
pub use module_traits::{ModuleInfoRecord, ModuleSource};
pub use native_unwinder::{
    ModuleTransition, NativeModuleState, NativeModuleUpdate, NativeProcessing,
    NativeProcessorSetup, NativeUnwinder, ProcessedNativeStack,
};
#[cfg(target_os = "linux")]
#[doc(hidden)]
pub use symbols::JitSymbol;
pub use symbols::SharedSymbolMaps;
#[cfg(target_os = "linux")]
#[doc(hidden)]
pub use symbols::{debug_directories_from_environment, debuginfod_cache_directory};
pub use symbols::{DirectImageSource, ExactSymModule, ExactSymModuleIdentity};
#[cfg(target_os = "linux")]
pub use symbols::{
    GsymBuildOutcome, GsymBuildQueue, GsymBuildRequest, GsymCacheRequest, GsymCacheSession,
};
pub use symbols::{SymModule, SymbolizerWrapper, SymbolsRc};
#[doc(hidden)]
pub use unwinder_core::NativeStackSymbolizer;
pub use unwinder_core::NativeUnwinderCore;
#[doc(hidden)]
pub use unwinder_core::SymbolizedNativeFrameSink;
pub(crate) use utils::path_to_name;
#[doc(hidden)]
pub use wholesym::samply_symbols::demangle_any as demangle_symbol;

mod config;
pub use config::{NativeConfig, NativeSymbolizationMode};
pub mod capture_contract;
pub use capture_contract::{CapturedState, CapturedThreadIdentity, StackAccess, ThreadCapture};

mod types;
mod unwind_diagnostics;
pub use types::{
    NativeFramehopErrorKind, NativeStack, NativeUnwindStopReason, NativeUnwinderStats,
    RawNativeFrame, RawNativeStack,
};
pub use unwind_diagnostics::NativeUnwindFallbackKind;
