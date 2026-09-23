#![deny(unsafe_code)]
#![cfg(any(target_os = "linux", target_os = "macos"))]
//! High-level API for profiling live Python processes and Linux core files.
//!
//! Chronon captures Python stack traces (and optionally native C/C++/Rust frames)
//! from a running process or, on Linux, a core file. It supports upstream
//! CPython 3.13+ plus Chronon's patched 3.12 runtime on Linux and macOS
//! (x86-64 and AArch64).
//!
//! # One-shot sampling
//!
//! Attach a sampler and capture one snapshot of every thread:
//!
//! ```rust,no_run
//! use chronon::{Sampler, SamplingOptions};
//!
//! let pid = chronon_process::process_id_from_u32(std::process::id())
//!     .map_err(chronon::Error::from)?;
//! let mut sampler = Sampler::attach(pid, SamplingOptions::default())?;
//! let trace = sampler.sample()?;
//!
//! for thread in trace.iter().flat_map(|interpreter| &interpreter.threads) {
//!     println!("Thread {} {:?}", thread.thread_id, thread.status);
//!     for frame in thread.stack.iter_all() {
//!         println!(
//!             "  {} ({}:{})",
//!             frame.display_name(),
//!             frame.as_python().map_or_else(|| frame.module_or_unknown(), |python| &python.file_name),
//!             frame.as_python().and_then(|python| python.location.line()).unwrap_or(0),
//!         );
//!     }
//! }
//! # Ok::<(), chronon::SamplerError>(())
//! ```
//!
//! # Repeated sampling
//!
//! Attach once with [`Sampler::attach`] and call [`Sampler::sample`]
//! in a loop:
//!
//! ```rust,no_run
//! use chronon::{ProfilingMode, Sampler, SamplingOptions};
//!
//! // `All` rather than `Wall` because the loop below prints the CPU bit.
//! // `Cpu` and `All` pay for the scheduler read that sets it; `Wall` does not.
//! let mut sampler = Sampler::attach(12345, SamplingOptions {
//!     mode: ProfilingMode::All,
//!     blocking: true,
//!     ..Default::default()
//! })?;
//!
//! let (major, minor, micro) = sampler.python_version();
//! println!("Attached to Python {major}.{minor}.{micro}");
//!
//! for _ in 0..100 {
//!     let trace = sampler.sample()?;
//!     for thread in trace.iter().flat_map(|interpreter| &interpreter.threads) {
//!         println!("tid={} status={:?} frames={}",
//!             thread.thread_id, thread.status, thread.stack.len());
//!
//!         for frame in thread.stack.iter_all() {
//!             match frame {
//!                 chronon::FrameRef::Python(python) => {
//!                     println!("  py: {} ({}:{})", python.func_name, python.file_name, python.location.lineno);
//!                 }
//!                 chronon::FrameRef::Native(_) => {
//!                     println!("  native: {} [{}]", frame.display_name(), frame.module_or_unknown());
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
//! [`ProfilingMode`] controls which threads appear in the result -- `Wall` for
//! wall-clock profiling, `Cpu` to skip sleeping threads, `Gil` to focus on the
//! GIL holder, or `Exception` to catch only threads with a live exception
//! (Python 3.15 only). `All` keeps every thread like `Wall` and additionally
//! reads each one's scheduler state, so `ThreadStatus` carries the CPU bit.
//! `Wall` skips that read, so the CPU bit is the one flag it never sets; the
//! GIL, GIL-requested, exception and GC bits come back under every mode.
//!
//! ```rust,no_run
//! use chronon::{ProfilingMode, Sampler, SamplingOptions};
//!
//! let mut sampler = Sampler::attach(12345, SamplingOptions {
//!     mode: ProfilingMode::Gil,
//!     ..Default::default()
//! })?;
//! let trace = sampler.sample()?;
//! if let Some(holder) = trace.iter().flat_map(|interpreter| &interpreter.threads).next() {
//!     println!("GIL holder: tid={}", holder.thread_id);
//! }
//! # Ok::<(), chronon::SamplerError>(())
//! ```
//!
//! # Native (C/C++/Rust) frames
//!
//! `SamplingOptions::native` captures interleaved native stack frames alongside Python
//! frames. It can be combined with `blocking` just like the CLI's
//! `--native --blocking` configuration.
//!
//! ```rust,no_run
//! use chronon::{Sampler, SamplingOptions};
//!
//! let mut sampler = Sampler::attach(12345, SamplingOptions {
//!     native: true,
//!     ..Default::default()
//! })?;
//! let trace = sampler.sample()?;
//!
//! for thread in trace.iter().flat_map(|interpreter| &interpreter.threads) {
//!     for frame in thread.stack.iter_all() {
//!         match frame {
//!             chronon::FrameRef::Python(python) => println!("  [py]     {}", python.func_name),
//!             chronon::FrameRef::Native(_) => println!("  [native] {}", frame.display_name()),
//!         }
//!     }
//! }
//! # Ok::<(), chronon::SamplerError>(())
//! ```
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
//!         frame_cache: Some(chronon::FrameCacheConfig::default()),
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
//!         for frame in thread.stack.iter_all() {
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
//! use chronon::{
//!     FrameRef, HybridUnwinder, NativeUnwindConfig, ThreadSelection, UnwinderConfig,
//! };
//!
//! let config = UnwinderConfig {
//!     native: NativeUnwindConfig {
//!         enabled: true,
//!         ..Default::default()
//!     },
//!     ..Default::default()
//! };
//! let mut unwinder = HybridUnwinder::attach_with_config(12345, config)?
//!     .init(ThreadSelection::AllThreads)?;
//!
//! let sample = unwinder.get_stack_trace()?;
//! for thread in sample.into_iter().flat_map(|i| i.threads) {
//!     println!("tid={} status={:?}", thread.thread_id, thread.status);
//!     for frame in thread.stack.iter_all() {
//!         match frame {
//!             FrameRef::Python(py) =>
//!                 println!("  [py]     {}:{} {}", py.file_name, py.location.lineno, py.func_name),
//!             FrameRef::Native(native) => println!("  [native] 0x{:x}", native.pc),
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
//! use chronon::{
//!     CoreFileUnwinder, FrameRef, LibDiscoveryMethod, NativeUnwindConfig, PythonUnwinder,
//!     ThreadSelection, UnwinderConfig,
//! };
//!
//! let path = std::path::Path::new("python.core");
//!
//! // Python-only stacks from the core file.
//! let mut py_only = PythonUnwinder::from_core_file_with_config(
//!     path,
//!     LibDiscoveryMethod::Auto,
//!     UnwinderConfig::default(),
//! )?
//!     .init(ThreadSelection::AllThreads)?;
//! for thread in py_only.get_stack_trace()?.into_iter().flat_map(|i| i.threads) {
//!     for frame in thread.stack.iter_all() {
//!         if let Some(py) = frame.as_python() {
//!             println!("{}:{} {}", py.file_name, py.location.lineno, py.func_name);
//!         }
//!     }
//! }
//!
//! // Hybrid stacks (Python + native) from the same core file.
//! let config = UnwinderConfig {
//!     native: NativeUnwindConfig { enabled: true, ..Default::default() },
//!     ..Default::default()
//! };
//! let mut hybrid = CoreFileUnwinder::from_core_file_with_config(
//!     path,
//!     LibDiscoveryMethod::Auto,
//!     config,
//! )?
//!     .init(ThreadSelection::AllThreads)?;
//! for thread in hybrid.get_stack_trace()?.into_iter().flat_map(|i| i.threads) {
//!     for frame in thread.stack.iter_all() {
//!         match frame {
//!             FrameRef::Python(py) =>
//!                 println!("[py]     {}:{} {}", py.file_name, py.location.lineno, py.func_name),
//!             FrameRef::Native(native) => println!("[native] 0x{:x}", native.pc),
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
//! match Sampler::attach(12345, Default::default()) {
//!     Ok(mut sampler) => match sampler.sample() {
//!         Ok(trace) => println!("sampled {} threads", trace.iter().flat_map(|interpreter| &interpreter.threads).count()),
//!         Err(error) => eprintln!("Sampling failed: {error}"),
//!     },
//!     Err(SamplerError::NotPython) => eprintln!("PID 12345 is not a Python process"),
//!     Err(error @ SamplerError::PermissionDenied { .. }) => eprintln!("{error}"),
//!     Err(e) => eprintln!("Unexpected error: {e}"),
//! }
//! ```

mod api;

pub use api::timing;
pub use api::{Error as SamplerError, Sampler, SamplingOptions};
pub use chronon_python_engine::{is_python_process, is_python_process_with_options};

pub use chronon_unwind::{
    CodeTableStats, Error, FrameCacheConfig, FrameCacheStats, FrameInfo, FrameList, FrameRef,
    IncompleteFrameWalkReason, InitializedPythonUnwinder, InternerStats, InterpreterResult,
    LocalRenderMode, LocationInfo, MergeAlignmentCause, MissCause, NativeConfig,
    NativeFramehopErrorKind, NativeStackSize, NativeStackSizeError, NativeSymbolizationMode,
    NativeThreadId, NativeUnwindConfig, PhaseTimingStats, ProfilingConfig, ProfilingMode,
    PythonUnwindConfig, PythonUnwinder, RemoteUnwinder, Result, SampleErrorKind, TLBCCacheStats,
    ThreadInfo, ThreadSample, ThreadSelection, ThreadStatus, UnwinderConfig, UnwinderStats,
};

#[cfg(target_os = "linux")]
pub use chronon_unwind::{
    CoreFileUnwinder, HybridUnwinder, InitializedHybridUnwinder, LibDiscoveryMethod,
};

#[cfg(target_os = "linux")]
pub use chronon_unwind::{resolve_reader, LinuxMemoryReader, UnknownMemoryReader};

#[cfg(target_os = "macos")]
pub use chronon_unwind::{HybridUnwinder, InitializedHybridUnwinder};

pub use chronon_process::ProcessAttachOptions;
pub use chronon_unwind::{
    HybridFrame, NativeFrame, NativeFrameKind, NativeFrameResolution, NativeStack,
    NativeUnwindFallbackKind, NativeUnwinder, NativeUnwinderStats,
};

extern crate self as chronon;
#[cfg(feature = "capture")]
#[path = "profiler/mod.rs"]
pub mod capture;
#[cfg(feature = "capture")]
use capture as profiler;
#[cfg(feature = "pyroscope")]
use chronon_formats::collectors::pyroscope;
