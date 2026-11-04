#![cfg(any(target_os = "linux", target_os = "macos"))]

//! Unified Python + native + hybrid stack unwinding.
//!
//! This crate combines process-memory access, thread suspension, Python frame
//! walking, and DWARF-based native unwinding behind a single unwinder API.
//! Reach for the lower-level crates (`chronon-native-engine`,
//! `chronon-python-engine`, and friends) only when you need custom capture,
//! memory-access, or symbolization flows.
//!
//! # Which unwinder do I need?
//!
//! Pick the one that matches your situation:
//!
//! **Live process, Python frames only** -- Use [`PythonUnwinder`]. It reads
//! process memory directly without stopping threads (unless you enable
//! `blocking` mode). It does not include C/Rust frames.
//!
//! **Live process, Python + native frames** -- Use [`HybridUnwinder`]. It
//! stops threads via ptrace (Linux) or Mach APIs (macOS), captures
//! registers and stack memory, and interleaves Python and C/Rust frames
//! into a single hybrid stack.
//!
//! **Linux core file, Python frames only** -- Use [`RemoteUnwinder`].
//! Reads from a core file, no live process needed.
//!
//! **Linux core file, Python + native frames** -- Use `CoreFileUnwinder`.
//!
//! All variants follow the same protocol: create the unwinder (which
//! discovers the Python runtime and parses debug offsets), initialize it
//! with a [`ThreadSelection`], then call `get_stack_trace()` in a loop.
//!
//! # Python-only stacks from a live process
//!
//! ```rust,no_run
//! use chronon_unwind::{PythonUnwinder, ThreadSelection, UnwinderConfig};
//!
//! let pid = 12345;
//! let mut unwinder = PythonUnwinder::with_config(pid, UnwinderConfig::default())?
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
//! # Ok::<(), chronon_unwind::Error>(())
//! ```
//!
//! # Filtering threads
//!
//! Use [`ThreadSelection::OnlyActive`] to select each locked interpreter's
//! current GIL holder:
//!
//! ```rust,no_run
//! use chronon_unwind::{PythonUnwinder, ThreadSelection, UnwinderConfig};
//!
//! let mut unwinder = PythonUnwinder::with_config(12345, UnwinderConfig::default())?
//!     .init(ThreadSelection::OnlyActive)?;
//!
//! for thread in unwinder.get_stack_trace()?.into_iter().flat_map(|i| i.threads) {
//!     println!("active: tid={} frames={}", thread.thread_id, thread.stack.len());
//! }
//! # Ok::<(), chronon_unwind::Error>(())
//! ```
//!
//! # What threads do I want to sample?
//!
//! [`ProfilingMode`] controls which threads appear in each sample.
//! `Wall` (default) gives you all threads -- use this for latency
//! analysis. `Cpu` filters to threads actually running on a core -- use
//! this for CPU-bound workloads. `Gil` gives you only the GIL holder --
//! use this to find the bottleneck in GIL-contended applications.
//! `Exception` gives you threads with a live exception when the runtime layout
//! supports exception detection.
//!
//! [`ThreadSelection`] controls scope: `AllThreads` samples everything,
//! while `OnlyActive` starts from each locked interpreter's current GIL holder.
//!
//! # How do I tune the profiler?
//!
//! Pass an [`UnwinderConfig`] to `with_config()` when constructing the unwinder.
//! The most useful knobs:
//!
//! ```rust,no_run
//! use chronon_unwind::{
//!     FrameCacheConfig, ProfilingConfig, ProfilingMode, PythonUnwindConfig,
//!     PythonUnwinder, ThreadSelection, UnwinderConfig,
//! };
//!
//! let cfg = UnwinderConfig {
//!     profiling: ProfilingConfig {
//!         // Only sample threads on-CPU (instead of all threads).
//!         mode: ProfilingMode::Cpu,
//!         // Suspend threads before reading (slower but consistent stacks).
//!         blocking: true,
//!         // Don't report threads that don't match the profiling mode.
//!         skip_non_matching_threads: true,
//!         ..Default::default()
//!     },
//!     python: PythonUnwindConfig {
//!         // Cache resolved frames across samples (faster, uses more memory).
//!         frame_cache: Some(FrameCacheConfig::default()),
//!         // Include bytecode opcode in each frame.
//!         opcodes: true,
//!         ..Default::default()
//!     },
//!     ..Default::default()
//! };
//!
//! let mut unwinder = PythonUnwinder::with_config(12345, cfg)?;
//! println!("pid={} python={:?}", unwinder.pid(), unwinder.python_version());
//!
//! let mut initialized = unwinder.init(ThreadSelection::AllThreads)?;
//! let sample = initialized.get_stack_trace()?;
//! for thread in sample.into_iter().flat_map(|i| i.threads) {
//!     if let Some(top) = thread.stack.iter_all().next() {
//!         if let Some(top) = top.as_python() {
//!             println!("top: {}:{} {}", top.file_name, top.location.lineno, top.func_name);
//!         }
//!     }
//! }
//! # Ok::<(), chronon_unwind::Error>(())
//! ```
//!
//! # Hybrid stacks (live process)
//!
//! [`HybridUnwinder`] interleaves Python and native frames:
//!
//! ```rust,no_run
//! # #[cfg(any(target_os = "linux", target_os = "macos"))]
//! # {
//! use chronon_unwind::{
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
//!     for frame in thread.stack.iter_all() {
//!         match frame {
//!             FrameRef::Python(py) =>
//!                 println!("  [py]     {}:{} {}", py.file_name, py.location.lineno, py.func_name),
//!             FrameRef::Native(native) => println!("  [native] 0x{:x}", native.pc),
//!         }
//!     }
//! }
//! # Ok::<(), chronon_unwind::Error>(())
//! # }
//! # #[cfg(not(any(target_os = "linux", target_os = "macos")))]
//! # Ok::<(), chronon_unwind::Error>(())
//! ```
//!
//! # Post-mortem: Python stacks from a Linux core file
//!
//! Recover Python-level call stacks from a Linux core file after the
//! process has already exited:
//!
//! ```rust,no_run
//! # #[cfg(target_os = "linux")]
//! # {
//! use chronon_process::LibDiscoveryMethod;
//! use chronon_unwind::{PythonUnwinder, ThreadSelection, UnwinderConfig};
//!
//! let path = std::path::Path::new("python.core");
//! let mut unwinder = PythonUnwinder::from_core_file_with_config(
//!     path,
//!     LibDiscoveryMethod::Auto,
//!     UnwinderConfig::default(),
//! )?
//!     .init(ThreadSelection::AllThreads)?;
//!
//! for thread in unwinder.get_stack_trace()?.into_iter().flat_map(|i| i.threads) {
//!     println!("tid={}", thread.thread_id);
//!     for frame in thread.stack.iter_all() {
//!         if let Some(py) = frame.as_python() {
//!             println!("  {}:{} {}", py.file_name, py.location.lineno, py.func_name);
//!         }
//!     }
//! }
//! # Ok::<(), chronon_unwind::Error>(())
//! # }
//! # #[cfg(not(target_os = "linux"))]
//! # Ok::<(), chronon_unwind::Error>(())
//! ```
//!
//! # Post-mortem: hybrid stacks from a Linux core file
//!
//! Get both Python and native frames from a Linux core file:
//!
//! ```rust,no_run
//! # #[cfg(target_os = "linux")]
//! # {
//! use chronon_process::LibDiscoveryMethod;
//! use chronon_unwind::{
//!     CoreFileUnwinder, FrameRef, NativeUnwindConfig, ThreadSelection, UnwinderConfig,
//! };
//!
//! let path = std::path::Path::new("python.core");
//! let config = UnwinderConfig {
//!     native: NativeUnwindConfig { enabled: true, ..Default::default() },
//!     ..Default::default()
//! };
//! let mut unwinder = CoreFileUnwinder::from_core_file_with_config(
//!     path,
//!     LibDiscoveryMethod::Auto,
//!     config,
//! )?
//!     .init(ThreadSelection::AllThreads)?;
//!
//! for thread in unwinder.get_stack_trace()?.into_iter().flat_map(|i| i.threads) {
//!     for frame in thread.stack.iter_all() {
//!         match frame {
//!             FrameRef::Python(py) =>
//!                 println!("  [py]     {}:{} {}", py.file_name, py.location.lineno, py.func_name),
//!             FrameRef::Native(native) => println!("  [native] 0x{:x}", native.pc),
//!         }
//!     }
//! }
//! # Ok::<(), chronon_unwind::Error>(())
//! # }
//! # #[cfg(not(target_os = "linux"))]
//! # Ok::<(), chronon_unwind::Error>(())
//! ```
//!
//! # Thread status inspection
//!
//! Each [`ThreadInfo`] carries a [`ThreadStatus`] bitfield that tells you
//! whether the thread holds the GIL, is on-CPU, is in GC, has a pending
//! exception, etc.:
//!
//! ```rust,no_run
//! use chronon_unwind::{PythonUnwinder, ThreadSelection, ThreadStatus, UnwinderConfig};
//!
//! let mut unwinder = PythonUnwinder::with_config(12345, UnwinderConfig::default())?
//!     .init(ThreadSelection::AllThreads)?;
//!
//! for thread in unwinder.get_stack_trace()?.into_iter().flat_map(|i| i.threads) {
//!     let s = thread.status;
//!     println!(
//!         "tid={} gil={} cpu={} gc={} exception={}",
//!         thread.thread_id,
//!         s.contains(ThreadStatus::HAS_GIL),
//!         s.contains(ThreadStatus::ON_CPU),
//!         s.contains(ThreadStatus::IN_GC),
//!         s.contains(ThreadStatus::HAS_EXCEPTION),
//!     );
//! }
//! # Ok::<(), chronon_unwind::Error>(())
//! ```
pub(crate) use chronon_process::ProcessMemory;
mod cache;
mod python;
mod stats;
mod unwinder;

mod native;

pub use cache::{
    CodeTableStats, FrameCacheConfig, FrameCacheStats, InternerStats, MissCause, TLBCCacheStats,
};

pub use chronon_python_engine::LocalRenderMode;
pub use chronon_python_engine::{FrameInfo, LocationInfo};

// Re-export process types
pub use chronon_process::NativeThreadId;
mod error;
pub use error::{is_not_python, Error, ErrorContext, MergeAlignmentCause, Result};

// Re-export types that remain in chronon-unwind
pub use chronon_process::{FrameList, FrameListIter, FrameRef};
pub use chronon_python_engine::SYNTHETIC_FILENAME;
pub use python::stack::{ActivityRank, ThreadInfo, ThreadStatus};
pub use python::FrameLocals;
pub use stats::{SampleErrorKind, SampleErrorStats};
pub use unwinder::{
    Initialized, InitializedPythonUnwinder, NativeStackSize, NativeStackSizeError,
    NativeUnwindConfig, PhaseTimingStats, ProfilingConfig, ProfilingMode, PythonUnwindConfig,
    PythonUnwinder, RemoteUnwinder, ThreadSelection, Uninitialized, UnwinderConfig, UnwinderStats,
};

#[cfg(target_os = "linux")]
pub use unwinder::{CoreFileUnwinder, HybridUnwinder, InitializedHybridUnwinder};

#[cfg(target_os = "macos")]
pub use unwinder::{HybridUnwinder, InitializedHybridUnwinder, MACOS_EAGER_MODULE_REFRESH_SAMPLES};

pub use native::{
    unresolved_module_display_name, CapturedSampleBatch, DeferredCaptureState, DeferredNativeSetup,
    HybridFrame, NativeBatchResult, NativeFrame, NativeFrameKind, NativeFrameResolution,
    NativeFramehopErrorKind, NativeModule, NativeModuleRef, NativeOnlyUnwinder,
    NativeProcessorSetup, NativeProcessorStats, NativeSampleProcessor, NativeStack, NativeSymbol,
    NativeSymbolizationMode, NativeUnwindFallbackKind, NativeUnwinder, NativeUnwinderStats,
    RawNativeStack, SourceLocation, UnresolvedFrameIdentity,
};

#[cfg(target_os = "macos")]
pub use native::get_thread_identifier;
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
pub use native::RDebugReader;

#[cfg(target_os = "linux")]
pub use native::{CoreFileCapture, CoreNativeOnlyUnwinder, LinuxLiveCapture};

#[cfg(target_os = "macos")]
pub use native::MacOSLiveCapture;

#[cfg(target_os = "linux")]
pub use chronon_process::{
    resolve_reader, LibDiscoveryMethod, LinuxMemoryReader, LinuxProcess, UnknownMemoryReader,
};

/// Result of unwinding all threads in an interpreter.
#[derive(Debug)]
pub struct InterpreterResult {
    /// CPython interpreter ID.
    pub interpreter_id: i64,
    /// Sampled threads that belong to this interpreter.
    pub threads: Vec<ThreadInfo>,
}

/// Thread stacks and stop issues for one interpreter.
#[doc(hidden)]
#[derive(Debug)]
pub struct DumpInterpreterResult {
    /// CPython interpreter ID, or `-1` for threads with no Python interpreter.
    pub interpreter_id: i64,
    /// Threads read by this dump attempt, including threads with no native stack.
    pub threads: Vec<DumpThreadResult>,
}

/// Reason a thread could not be stopped for native stack capture.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DumpThreadStopIssue {
    /// An interrupt was requested, but the stop event has not arrived.
    Pending,
    /// The stop is pending and Linux reported `D` state before the request.
    UninterruptibleSleep,
}

/// Thread data and the reason its native stack is missing.
/// Python frames can be present even if the thread did not stop.
#[doc(hidden)]
#[derive(Debug)]
pub struct DumpThreadResult {
    /// Thread ID, status, and frames read by this attempt.
    pub thread_info: ThreadInfo,
    /// Stop issue that prevented native capture, or `None` if none was recorded.
    pub stop_issue: Option<DumpThreadStopIssue>,
}

/// Why a Python frame walk ended before reaching its expected base frame.
#[derive(Clone, Copy, Debug, PartialEq, thiserror::Error)]
#[error(
    "did not reach base frame (expected 0x{expected_base:x}, got 0x{actual:x}); stack memory may be missing"
)]
pub struct IncompleteFrameWalkReason {
    expected_base: usize,
    actual: usize,
}

/// Borrowed output from the streaming thread-sampling API.
///
/// Python-owned threads carry `Some(interpreter_id)`. Pure native threads that
/// are not registered with a Python interpreter carry `None`; they also have no
/// frame-walk incompleteness reason.
pub struct ThreadSample<'a> {
    /// Interpreter owning the innermost Python segment, or `None` for a native-only thread.
    /// With subinterpreters enabled, boundary frames identify outer interpreter segments.
    pub interpreter_id: Option<i64>,
    /// Native OS thread ID.
    pub thread_id: NativeThreadId,
    /// Status flags computed for the configured profiling mode.
    pub status: ThreadStatus,
    /// Borrowed frames valid only for the callback invocation.
    pub frames: &'a FrameList,
    /// Reason a Python walk stopped before its expected base.
    pub incomplete_reason: Option<&'a IncompleteFrameWalkReason>,
    /// OpenTelemetry span the thread published as active, when requested.
    pub trace_context: Option<chronon_process::TraceContext>,
    /// Linux sampling-stop state used by the CLI's delayed-sample path.
    #[doc(hidden)]
    pub stop_state: ThreadStopState,
    #[cfg(target_os = "linux")]
    /// Syscall observed while the Linux thread was stopped, when requested.
    pub syscall_description: Option<&'a str>,
}

pub(crate) struct CapturedThreadSample<'a> {
    pub(crate) sample: ThreadSample<'a>,
    pub(crate) raw_native: Option<chronon_native_engine::RawNativeStack>,
    pub(crate) fatal_native_truncation: FatalNativeTruncation,
}

/// What to do when native truncation makes a hybrid merge unsafe.
#[derive(Clone, Copy)]
pub(crate) enum FatalNativeTruncation {
    /// Reject the complete captured sample.
    FailSample,
    /// Keep the sample with an empty stack.
    DiscardStack,
    /// Keep the native frames that were captured before truncation.
    KeepPartial,
}

#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
/// Progress of an asynchronous sampling stop.
pub enum ThreadStopState {
    /// No asynchronous stop is associated with the sample.
    #[default]
    None,
    /// The stop request is still outstanding. The value is its generation ID.
    Pending(u64),
    /// The stop completed before this sample was emitted. The value is its generation ID.
    Completed(u64),
}

pub use chronon_native_engine::NativeConfig;
