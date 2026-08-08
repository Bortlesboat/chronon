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
//! Attach a sampler and capture one snapshot of every thread:
//!
//! ```rust,no_run
//! use chronon::SamplerBuilder;
//!
//! let pid = chronon_process::process_id_from_u32(std::process::id())?;
//! let mut sampler = SamplerBuilder::default().attach(pid)?;
//! let trace = sampler.sample()?;
//!
//! for thread in trace.threads() {
//!     println!("Thread {} {:?}", thread.id(), thread.status());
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
//! Attach once with [`SamplerBuilder`] and call [`Sampler::sample`]
//! in a loop:
//!
//! ```rust,no_run
//! use chronon::{ProfilingMode, SamplerBuilder};
//!
//! // `All` rather than `Wall` because the loop below prints the CPU bit.
//! // `Cpu` and `All` pay for the scheduler read that sets it; `Wall` does not.
//! let mut sampler = SamplerBuilder::default()
//!     .mode(ProfilingMode::All)
//!     .blocking()
//!     .attach(12345)?;
//!
//! let (major, minor, micro) = sampler.python_version();
//! println!("Attached to Python {major}.{minor}.{micro}");
//!
//! for _ in 0..100 {
//!     let trace = sampler.sample()?;
//!     for thread in trace.threads() {
//!         println!("tid={} status={:?} frames={}",
//!             thread.id(), thread.status(), thread.frames().len());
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
//! [`ProfilingMode`] controls which threads appear in the result -- `Wall` for
//! wall-clock profiling, `Cpu` to skip sleeping threads, `Gil` to focus on the
//! GIL holder, or `Exception` to catch only threads with a live exception
//! (Python 3.15 only). `All` keeps every thread like `Wall` and additionally
//! reads each one's scheduler state, so `ThreadStatus` carries the CPU bit.
//! `Wall` skips that read, so the CPU bit is the one flag it never sets; the
//! GIL, GIL-requested, exception and GC bits come back under every mode.
//!
//! ```rust,no_run
//! use chronon::{ProfilingMode, SamplerBuilder};
//!
//! let mut sampler = SamplerBuilder::default()
//!     .mode(ProfilingMode::Gil)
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
//! frames. It can be combined with `.blocking()` just like the CLI's
//! `--native --blocking` configuration.
//!
//! ```rust,no_run
//! use chronon::SamplerBuilder;
//!
//! let mut sampler = SamplerBuilder::default()
//!     .native()
//!     .attach(12345)?;
//! let trace = sampler.sample()?;
//!
//! for thread in trace.threads() {
//!     for frame in thread.frames() {
//!         match frame {
//!             chronon::Frame::Python { function, .. } => println!("  [py]     {function}"),
//!             chronon::Frame::Native { function, .. } => println!("  [native] {function}"),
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
//! use chronon::{SamplerBuilder, SamplerError};
//!
//! match SamplerBuilder::default().attach(12345) {
//!     Ok(mut sampler) => match sampler.sample() {
//!         Ok(trace) => println!("sampled {} threads", trace.threads().len()),
//!         Err(error) => eprintln!("Sampling failed: {error}"),
//!     },
//!     Err(SamplerError::NotPython) => eprintln!("PID 12345 is not a Python process"),
//!     Err(error @ SamplerError::PermissionDenied { .. }) => eprintln!("{error}"),
//!     Err(e) => eprintln!("Unexpected error: {e}"),
//! }
//! ```
mod api;
pub mod error_messages;
pub mod value_render;

pub use api::{Error as SamplerError, Frame, Sampler, SamplerBuilder, StackTrace, Thread};
pub use chronon_python_engine::{is_python_process, is_python_process_with_options};

pub use chronon_unwind::{
    CodeObjectCacheStats, Error, FrameCacheConfig, FrameCacheStats, FrameInfo, FrameList, FrameRef,
    IncompleteFrameWalkReason, InitializedPythonUnwinder, InterpreterResult, LocalRenderMode,
    LocationInfo, NativeStackSize, NativeStackSizeError, NativeThreadId, NativeUnwindConfig,
    PhaseTimingStats, ProfilingConfig, ProfilingMode, PythonUnwindConfig, PythonUnwinder,
    RemoteUnwinder, Result, SampleErrorKind, TLBCCacheStats, ThreadSample, ThreadSelection,
    ThreadStatus, UnwinderConfig, UnwinderStats,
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
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use chronon_unwind::{
    HybridFrame, NativeFrame, NativeFrameKind, NativeStack, NativeUnwinder, NativeUnwinderStats,
};

#[doc(hidden)]
#[must_use]
pub fn process_name(pid: i32) -> Option<String> {
    let executable = chronon_process::executable_path(pid).ok().flatten()?;
    let name = error_messages::program_display_name(&executable.to_string_lossy());
    Some(name.strip_suffix(" (deleted)").unwrap_or(&name).to_owned())
}

#[doc(hidden)]
#[must_use]
pub fn capture_metadata_for_process(
    pid: i32,
    labels: std::collections::BTreeMap<String, String>,
) -> Option<chronon_formats::collectors::CaptureMetadata> {
    use chronon_formats::collectors::{current_host, ProcessCaptureInfo};

    let pid_value = u32::try_from(pid).ok()?;
    Some(chronon_formats::collectors::CaptureMetadata {
        profiler_version: Some(env!("CARGO_PKG_VERSION").to_string()),
        processes: vec![ProcessCaptureInfo {
            pid: pid_value,
            host: Some(current_host()),
            user: chronon_process::process_owner(pid),
            command_line: chronon_process::command_line(pid),
            name: process_name(pid),
            labels,
        }],
    })
}
