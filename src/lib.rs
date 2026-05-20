#![deny(unsafe_code)]
//! High-level API for profiling live Python processes and Linux core files.
//!
//! Chronon captures Python stack traces (and optionally native C/C++/Rust frames)
//! from a running process or, on Linux, a core file. It supports upstream
//! CPython 3.13+ plus Chronon's patched 3.12 runtime on Linux and macOS
//! (x86-64 and AArch64).
//!
//! # One-shot sampling
//!
//! [`sample`] captures a single snapshot of every thread.  [`sample_with`]
//! takes a closure to configure the capture:
//!
//! ```rust,no_run
//! use chronon::{sample, sample_with, SamplingMode};
//!
//! let pid = std::process::id() as i32;
//! let trace = sample(pid)?;
//! let cpu = sample_with(pid, |b| b.mode(SamplingMode::CpuOnly))?;
//!
//! for thread in trace.threads() {
//!     println!("Thread {} {}", thread.id(), thread.status());
//!     for frame in thread.frames() {
//!         println!(
//!             "  {} ({}:{})",
//!             frame.func_name(),
//!             frame.file_name(),
//!             frame.line().unwrap_or(0),
//!         );
//!     }
//! }
//! # Ok::<(), chronon::SamplerError>(())
//! ```
//!
//! # Repeated sampling
//!
//! Attach once with [`Sampler::builder`] and call [`sample`](Sampler::sample)
//! in a loop:
//!
//! ```rust,no_run
//! use chronon::{Sampler, SamplingMode};
//!
//! let mut sampler = Sampler::builder()
//!     .mode(SamplingMode::All)
//!     .blocking()
//!     .attach(12345)?;
//!
//! let (major, minor, micro) = sampler.python_version();
//! println!("Attached to Python {major}.{minor}.{micro}");
//!
//! for _ in 0..100 {
//!     let trace = sampler.sample()?;
//!     for thread in trace.threads() {
//!         if thread.status().has_gil() { print!("[GIL] "); }
//!         if thread.status().is_on_cpu() { print!("[CPU] "); }
//!         println!("tid={} frames={}", thread.id(), thread.len());
//!
//!         for frame in thread.frames() {
//!             match frame {
//!                 chronon::Frame::Python { function, file, line, .. } => {
//!                     println!("  py: {function} ({file}:{line})");
//!                 }
//!                 chronon::Frame::Native { function, module, line } => {
//!                     println!("  native: {function} [{module}:{}]", line.unwrap_or(0));
//!                 }
//!             }
//!         }
//!     }
//!     std::thread::sleep(std::time::Duration::from_millis(10));
//! }
//! # Ok::<(), chronon::SamplerError>(())
//! ```
//!
//! # Sampling modes
//!
//! [`SamplingMode`] controls which threads appear in the result -- `All` for
//! wall-clock profiling, `CpuOnly` to skip sleeping threads, `GilOnly` to
//! focus on the GIL holder, or `Exception` to catch only threads with a
//! live exception (Python 3.15+ only).
//!
//! ```rust,no_run
//! use chronon::{Sampler, SamplingMode};
//!
//! let mut sampler = Sampler::builder()
//!     .mode(SamplingMode::GilOnly)
//!     .attach(12345)?;
//! let trace = sampler.sample()?;
//! if let Some(holder) = trace.threads().first() {
//!     println!("GIL holder: tid={}", holder.id());
//! }
//! # Ok::<(), chronon::SamplerError>(())
//! ```
//!
//! # Native (C/C++/Rust) frames
//!
//! `.native()` captures interleaved native stack frames alongside Python
//! frames.  Native mode suspends threads, so `.blocking()` is redundant.
//!
//! ```rust,no_run
//! use chronon::Sampler;
//!
//! let mut sampler = Sampler::builder()
//!     .native()
//!     .attach(12345)?;
//! let trace = sampler.sample()?;
//!
//! for thread in trace.threads() {
//!     for frame in thread.frames() {
//!         if frame.is_python() {
//!             println!("  [py]     {}", frame);
//!         } else {
//!             println!("  [native] {}", frame);
//!         }
//!     }
//! }
//! # Ok::<(), chronon::SamplerError>(())
//! ```
//!
//! # Collapsed stacks
//!
//! `to_collapsed()` produces the semicolon-delimited format that flamegraph
//! tools expect:
//!
//! ```rust,no_run
//! use chronon::Sampler;
//!
//! let mut sampler = Sampler::attach(12345)?;
//! let trace = sampler.sample()?;
//! println!("{trace}");
//!
//! for thread in trace.threads() {
//!     println!("{} 1", thread.to_collapsed());
//! }
//! # Ok::<(), chronon::SamplerError>(())
//! ```
//!
//! [`Sampler::sample_into`] fills a caller-owned [`StackTrace`] instead of
//! allocating a new one.
//!
//! # Lower-level unwinder API
//!
//! [`PythonUnwinder`] gives full control over profiling configuration, frame
//! caching, and interpreter-level metadata:
//!
//! ```rust,no_run
//! use chronon::{
//!     ProfilingConfig, ProfilingMode, PythonUnwindConfig, PythonUnwinder,
//!     ThreadSelection, UnwinderConfig,
//! };
//!
//! let cfg = UnwinderConfig {
//!     profiling: ProfilingConfig {
//!         mode: ProfilingMode::Wall,
//!         ..Default::default()
//!     },
//!     python: PythonUnwindConfig {
//!         cache_frames: true,
//!         opcodes: true,
//!         ..Default::default()
//!     },
//!     ..Default::default()
//! };
//! let mut unwinder = PythonUnwinder::with_config(12345, cfg)?
//!     .init(ThreadSelection::AllThreads)?;
//!
//! let interpreters = unwinder.get_stack_trace()?;
//! for interp in &interpreters {
//!     println!("interpreter {}", interp.interpreter_id);
//!     for thread in &interp.threads {
//!         println!("  tid={} status={:?}", thread.thread_id, thread.status);
//!         for frame in thread.stack.iter() {
//!             if let Some(py) = frame.as_python() {
//!                 println!(
//!                     "    {}:{} {} (cols {}..{})",
//!                     py.file_name,
//!                     py.location.lineno,
//!                     py.func_name,
//!                     py.location.column,
//!                     py.location.end_column,
//!                 );
//!             }
//!         }
//!     }
//! }
//! # Ok::<(), chronon::Error>(())
//! ```
//!
//! # Hybrid Python + native stacks
//!
//! [`HybridUnwinder`] interleaves Python and native frames:
//!
//! ```rust,no_run
//! # #[cfg(any(target_os = "linux", target_os = "macos"))]
//! # {
//! use chronon::{HybridUnwinder, ThreadSelection};
//!
//! let mut unwinder = HybridUnwinder::attach(12345)?
//!     .init(ThreadSelection::AllThreads)?;
//!
//! let sample = unwinder.get_stack_trace()?;
//! for thread in sample.into_iter().flat_map(|i| i.threads) {
//!     println!("tid={} status={:?}", thread.thread_id, thread.status);
//!     for frame in thread.stack.iter() {
//!         if let Some(py) = frame.as_python() {
//!             println!("  [py]     {}:{} {}", py.file_name, py.location.lineno, py.func_name);
//!         } else {
//!             println!("  [native] {}:{}", frame.file_name(), frame.line_or_zero());
//!         }
//!     }
//! }
//! # Ok::<(), chronon::Error>(())
//! # }
//! # #[cfg(not(any(target_os = "linux", target_os = "macos")))]
//! # Ok::<(), chronon::Error>(())
//! ```
//!
//! # Post-mortem analysis from a Linux core file
//!
//! Python-only or hybrid stacks from a Linux core file:
//!
//! ```rust,no_run
//! # #[cfg(target_os = "linux")]
//! # {
//! use chronon::{CoreFileUnwinder, LibDiscoveryMethod, RemoteUnwinder, ThreadSelection};
//!
//! let path = std::path::Path::new("python.core");
//!
//! // Python-only stacks from the core file.
//! let mut py_only = RemoteUnwinder::from_core_file(path, LibDiscoveryMethod::Auto)?
//!     .init(ThreadSelection::AllThreads)?;
//! for thread in py_only.get_stack_trace()?.into_iter().flat_map(|i| i.threads) {
//!     for frame in thread.stack.iter() {
//!         if let Some(py) = frame.as_python() {
//!             println!("{}:{} {}", py.file_name, py.location.lineno, py.func_name);
//!         }
//!     }
//! }
//!
//! // Hybrid stacks (Python + native) from the same core file.
//! let mut hybrid = CoreFileUnwinder::from_core_file_with_native(path, LibDiscoveryMethod::Auto)?
//!     .into_native()?
//!     .init(ThreadSelection::AllThreads)?;
//! for thread in hybrid.get_stack_trace()?.into_iter().flat_map(|i| i.threads) {
//!     for frame in thread.stack.iter() {
//!         if let Some(py) = frame.as_python() {
//!             println!("[py]     {}:{} {}", py.file_name, py.location.lineno, py.func_name);
//!         } else {
//!             println!("[native] {}:{}", frame.file_name(), frame.line_or_zero());
//!         }
//!     }
//! }
//! # Ok::<(), chronon::Error>(())
//! # }
//! # #[cfg(not(target_os = "linux"))]
//! # Ok::<(), chronon::Error>(())
//! ```
//!
//! # Error handling
//!
//! ```rust,no_run
//! use chronon::{Sampler, SamplerError};
//!
//! match Sampler::attach(12345) {
//!     Ok(mut s) => { let _ = s.sample(); }
//!     Err(SamplerError::NotPython) => eprintln!("PID 12345 is not a Python process"),
//!     Err(SamplerError::PermissionDenied(msg)) => eprintln!("Permission denied: {msg}"),
//!     Err(e) => eprintln!("Unexpected error: {e}"),
//! }
//! ```
pub mod api;
pub mod error_messages;
pub use chronon_process::children;

pub use api::{
    Error as SamplerError, Frame, Result as SamplerResult, Sampler, SamplerBuilder,
    SamplerFeatures, SamplingMode, StackTrace, Thread, ThreadStatus as ApiThreadStatus,
};

pub use api::{sample, sample_with};

pub use chronon_unwind::{
    attach, get_member_address, get_member_i32, get_member_i64, get_member_u32, get_member_u64,
    is_prerelease_version, is_python_process, try_is_python_process, validate_debug_offsets,
    ActivityRank, CodeObjectAddr, CodeObjectCache, DebugConfig, Error, ErrorContext,
    ErrorStatsFormatter, FrameAddr, FrameCache, FrameCacheConfig, FrameInfo, FrameList,
    FrameListAllIter, FrameListAllStackIter, FrameListFlamegraphIter, FrameListIter, FrameRef,
    FrameWalkContext, Initialized, InitializedPythonUnwinder, InterpreterResult,
    InterpreterStateAddr, LocationInfo, MockProcess, NativeFrameInfo, NativeThreadId,
    NativeUnwindConfig, NoNativeCapture, NodeKind, ObjectAddr, ObjectType, PhaseTimingStats,
    Process, ProcessMemory, ProfilingConfig, ProfilingMode, PyDebugOffsets, PythonRuntime,
    PythonThreadId, PythonUnwindConfig, PythonUnwinder, RemoteAddress, RemoteRead, RemoteUnwinder,
    Result, SampleErrorKind, SampleErrorSnapshot, SampleErrorStats, Stack, StackChunkInfo,
    StackChunkList, StackFrame, StackFrameRef, StructOffset, TLBCIndex, ThreadInfo,
    ThreadSelection, ThreadState, ThreadStateAddr, ThreadStatus, UnwinderConfig, UnwinderStats,
    DEFAULT_NATIVE_STACK_SIZE, FRAME_CACHE_MAX_FRAMES, INTERP_STATE_BUFFER_SIZE, MAX_PYLONG_DIGITS,
    SYNTHETIC_FILENAME,
};

#[cfg(target_os = "linux")]
pub use chronon_unwind::{
    CoreFileCapture, CoreFileProcess, CoreFileUnwinder, CoreModuleLoader, CoreThreadState,
    HybridCoreFileUnwinder, HybridUnwinder, InitializedCoreFileUnwinder,
    InitializedHybridCoreFileUnwinder, InitializedHybridUnwinder, LibDiscoveryMethod,
    LinuxLiveCapture, LinuxProcess, SharedLibrary,
};

#[cfg(target_os = "macos")]
pub use chronon_suspend::ProcessController;
#[cfg(target_os = "macos")]
pub use chronon_unwind::{
    HybridUnwinder, InitializedHybridUnwinder, MacOSLiveCapture, MacOSProcess,
    MACOS_EAGER_MODULE_REFRESH_SAMPLES,
};

pub use chronon_process::CapturedRegs;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use chronon_unwind::{
    CapturedWhileStopped, HybridFrame, HybridStack, LiveNativeCapture, NativeConfig, NativeFrame,
    NativeStack, NativeSymbol, NativeUnwinder, NativeUnwinderStats, ReadyToUnwind, SourceLocation,
    SymbolizerWrapper,
};

pub use chronon_suspend as suspension;
pub use chronon_unwind::cache;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use chronon_unwind::native;
pub use chronon_unwind::python;
pub use chronon_unwind::stack;
pub use chronon_unwind::stats;
pub use chronon_unwind::types;

pub use chronon_unwind::debug_log;

pub mod prelude {
    pub use crate::{
        sample, sample_with, DebugConfig, Error, FrameInfo, FrameList, HybridUnwinder,
        InterpreterResult, LocationInfo, NativeUnwindConfig, ProfilingConfig, ProfilingMode,
        PythonUnwindConfig, PythonUnwinder, RemoteUnwinder, Result, Sampler, SamplerBuilder,
        SamplingMode, ThreadInfo, ThreadSelection, UnwinderConfig, UnwinderStats,
    };
}
