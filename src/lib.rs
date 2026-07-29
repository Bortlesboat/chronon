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
//! use chronon::{sample, sample_with, ProfilingMode};
//!
//! let pid = chronon_process::process_id_from_u32(std::process::id())?;
//! let trace = sample(pid)?;
//! let cpu = sample_with(pid, |b| b.mode(ProfilingMode::Cpu))?;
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
//! use chronon::{ProfilingMode, Sampler};
//!
//! // `All` rather than `Wall` because the loop below prints the CPU bit.
//! // `Cpu` and `All` pay for the scheduler read that sets it; `Wall` does not.
//! let mut sampler = Sampler::builder()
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
//! [`ProfilingMode`] controls which threads appear in the result -- `Wall` for
//! wall-clock profiling, `Cpu` to skip sleeping threads, `Gil` to focus on the
//! GIL holder, or `Exception` to catch only threads with a live exception
//! (Python 3.15 only). `All` keeps every thread like `Wall` and additionally
//! reads each one's scheduler state, so `ThreadStatus` carries the CPU bit.
//! `Wall` skips that read, so the CPU bit is the one flag it never sets; the
//! GIL, GIL-requested, exception and GC bits come back under every mode.
//!
//! ```rust,no_run
//! use chronon::{ProfilingMode, Sampler};
//!
//! let mut sampler = Sampler::builder()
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
//! use chronon::{HybridUnwinder, ThreadSelection};
//!
//! let mut unwinder = HybridUnwinder::attach(12345)?
//!     .init(ThreadSelection::AllThreads)?;
//!
//! let sample = unwinder.get_stack_trace()?;
//! for thread in sample.into_iter().flat_map(|i| i.threads) {
//!     println!("tid={} status={:?}", thread.thread_id, thread.status);
//!     for frame in thread.stack.iter_all() {
//!         if let Some(py) = frame.as_python() {
//!             println!("  [py]     {}:{} {}", py.file_name, py.location.lineno, py.func_name);
//!         } else {
//!             println!("  [native] {}:{:?}", frame.file_name(), frame.line());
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
//!     for frame in thread.stack.iter_all() {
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
//!     for frame in thread.stack.iter_all() {
//!         if let Some(py) = frame.as_python() {
//!             println!("[py]     {}:{} {}", py.file_name, py.location.lineno, py.func_name);
//!         } else {
//!             println!("[native] {}:{:?}", frame.file_name(), frame.line());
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
//!     Ok(mut sampler) => match sampler.sample() {
//!         Ok(trace) => println!("sampled {} threads", trace.threads().len()),
//!         Err(error) => eprintln!("Sampling failed: {error}"),
//!     },
//!     Err(SamplerError::NotPython) => eprintln!("PID 12345 is not a Python process"),
//!     Err(error @ SamplerError::PermissionDenied { .. }) => eprintln!("{error}"),
//!     Err(e) => eprintln!("Unexpected error: {e}"),
//! }
//! ```
pub mod api;
pub mod error_messages;
pub mod value_render;
pub use chronon_process::children;
pub use chronon_process::state::ProcessLiveness;

/// Check whether a process is still alive.
pub fn process_liveness(
    pid: i32,
) -> chronon_process::Result<chronon_process::state::ProcessLiveness> {
    chronon_process::state::process_liveness(chronon_process::Pid::from_raw(pid))
}

/// Attach to a live process.
pub fn attach(pid: i32) -> chronon_unwind::Result<chronon_unwind::Process> {
    chronon_unwind::attach(chronon_unwind::Pid::from_raw(pid))
}

pub use api::{
    Error as SamplerError, Frame, Recorder, Sampler, SamplerBuilder, StackTrace, Thread,
    ThreadStatus as ApiThreadStatus,
};

pub use api::{sample, sample_with};

pub use chronon_python_engine::buffer::{
    get_member_address, get_member_i32, get_member_i64, get_member_u32, get_member_u64,
};
pub use chronon_python_engine::offsets::PyDebugOffsets;
pub use chronon_python_engine::{
    is_prerelease_version, is_python_process, validate_debug_offsets, CodeObjectAddr, FrameAddr,
    InterpreterStateAddr, LocalRenderMode, NodeKind, ObjectAddr, ObjectType, TLBCIndex,
    ThreadStateAddr,
};

pub use chronon_unwind::{
    ActivityRank, CodeObjectCache, CodeObjectCacheStats, DebugConfig, Error, ErrorContext,
    FrameCache, FrameCacheConfig, FrameCacheStats, FrameInfo, FrameList, FrameRef,
    IncompleteFrameWalkReason, Initialized, InitializedPythonUnwinder, InterpreterResult,
    LocationInfo, MockProcess, NativeStackSize, NativeStackSizeError, NativeThreadId,
    NativeUnwindConfig, NoNativeCapture, PhaseTimingStats, Pid, Process, ProcessMemory,
    ProfilingConfig, ProfilingMode, PythonRuntime, PythonUnwindConfig, PythonUnwinder,
    RemoteAddress, RemoteRead, RemoteUnwinder, Result, SampleErrorKind, SampleErrorStats,
    StructOffset, TLBCCacheStats, ThreadInfo, ThreadSample, ThreadSelection, ThreadStatus,
    UnwinderConfig, UnwinderStats, DEFAULT_NATIVE_STACK_SIZE, FRAME_CACHE_MAX_FRAMES,
    INTERP_STATE_BUFFER_SIZE, MAX_NATIVE_STACK_SIZE, MAX_PYLONG_DIGITS, SYNTHETIC_FILENAME,
};

#[cfg(target_os = "linux")]
pub use chronon_unwind::{
    CoreFileCapture, CoreFileProcess, CoreFileUnwinder, CoreModuleLoader, CoreThreadState,
    HybridUnwinder, InitializedHybridCoreFileUnwinder, InitializedHybridUnwinder,
    LibDiscoveryMethod, LinuxLiveCapture, LinuxProcess, SharedLibrary,
};

#[cfg(target_os = "macos")]
pub use chronon_suspend::ProcessController;
#[cfg(target_os = "macos")]
pub use chronon_unwind::{
    HybridUnwinder, InitializedHybridUnwinder, MacOSLiveCapture, MacOSProcess,
    MACOS_EAGER_MODULE_REFRESH_SAMPLES,
};

pub use chronon_process::{
    CapturedRegs, MergeAlignmentCause, NativeFramehopErrorKind, PermissionDeniedCause,
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use chronon_unwind::{
    CapturedWhileStopped, HybridFrame, HybridStack, LiveNativeCapture, NativeConfig, NativeFrame,
    NativeStack, NativeSymbol, NativeSymbolFlags, NativeUnwinder, NativeUnwinderStats,
    ReadyToUnwind, SourceLocation, SymbolizerWrapper,
};

pub use chronon_python_engine::preview;
pub use chronon_unwind::cache;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use chronon_unwind::native;
pub use chronon_unwind::python;
pub use chronon_unwind::stats;
pub use chronon_unwind::types;

pub use chronon_process::debug_log;
pub use chronon_process::{command_line, process_owner};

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
    use chronon_formats::collectors::{capture_env::current_host, ProcessCaptureInfo};

    let pid_value = u32::try_from(pid).ok()?;
    Some(chronon_formats::collectors::CaptureMetadata {
        profiler_version: Some(env!("CARGO_PKG_VERSION").to_string()),
        processes: vec![ProcessCaptureInfo {
            pid: pid_value,
            host: Some(current_host()),
            user: process_owner(pid),
            command_line: command_line(pid),
            name: process_name(pid),
            labels,
        }],
    })
}
