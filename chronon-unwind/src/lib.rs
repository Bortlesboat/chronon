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
//! `blocking` mode). Fastest option, but no C/Rust frames.
//!
//! **Live process, Python + native frames** -- Use [`HybridUnwinder`]. It
//! stops threads via ptrace (Linux) or Mach APIs (macOS), captures
//! registers and stack memory, and interleaves Python and C/Rust frames
//! into a single hybrid stack.
//!
//! **Linux core file, Python frames only** -- Use [`RemoteUnwinder`].
//! Reads from a core file, no live process needed.
//!
//! **Linux core file, Python + native frames** -- Use
//! [`CoreFileUnwinder`], then call `.into_native()?` to enable hybrid mode
//! before initializing.
//!
//! All variants follow the same protocol: create the unwinder (which
//! discovers the Python runtime and parses debug offsets), initialize it
//! with a [`ThreadSelection`], then call `get_stack_trace()` in a loop.
//!
//! # Python-only stacks from a live process
//!
//! ```rust,no_run
//! use chronon_unwind::{PythonUnwinder, ThreadSelection};
//!
//! let pid = 12345;
//! let mut unwinder = PythonUnwinder::new(pid)?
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
//! # Ok::<(), chronon_unwind::Error>(())
//! ```
//!
//! # Filtering threads
//!
//! Use [`ThreadSelection::OnlyActive`] to skip idle threads and reduce noise:
//!
//! ```rust,no_run
//! use chronon_unwind::{PythonUnwinder, ThreadSelection};
//!
//! let mut unwinder = PythonUnwinder::new(12345)?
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
//! `Exception` gives you threads with a live exception (Python 3.15+ only).
//!
//! [`ThreadSelection`] controls scope: `AllThreads` samples everything,
//! `OnlyActive` skips idle threads to reduce noise.
//!
//! # How do I tune the profiler?
//!
//! Pass an [`UnwinderConfig`] to `with_config()` instead of using `new()`.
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
//!         cache_frames: true,
//!         // Include bytecode opcode in each frame.
//!         opcodes: true,
//!         ..Default::default()
//!     },
//!     ..Default::default()
//! };
//!
//! let mut unwinder = PythonUnwinder::with_config(12345, cfg)?;
//! // Enable the frame cache (requires cache_frames: true above).
//! unwinder.enable_frame_cache_with_config(FrameCacheConfig::default());
//! println!("pid={} python={:?}", unwinder.pid(), unwinder.python_version());
//!
//! let mut initialized = unwinder.init(ThreadSelection::AllThreads)?;
//! let sample = initialized.get_stack_trace()?;
//! for thread in sample.into_iter().flat_map(|i| i.threads) {
//!     if let Some(top) = thread.stack.iter().next() {
//!         println!("top: {}:{} {}", top.file_name(), top.line_or_zero(), top.func_name());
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
//! use chronon_unwind::{HybridUnwinder, ThreadSelection};
//!
//! let mut unwinder = HybridUnwinder::attach(12345)?
//!     .init(ThreadSelection::AllThreads)?;
//!
//! let sample = unwinder.get_stack_trace()?;
//! for thread in sample.into_iter().flat_map(|i| i.threads) {
//!     for frame in thread.stack.iter() {
//!         if let Some(py) = frame.as_python() {
//!             println!("  [py]     {}:{} {}", py.file_name, py.location.lineno, py.func_name);
//!         } else {
//!             println!("  [native] {}:{}", frame.file_name(), frame.line_or_zero());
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
//! use chronon_unwind::{RemoteUnwinder, ThreadSelection};
//!
//! let path = std::path::Path::new("python.core");
//! let mut unwinder = RemoteUnwinder::from_core_file(path, LibDiscoveryMethod::Auto)?
//!     .init(ThreadSelection::AllThreads)?;
//!
//! for thread in unwinder.get_stack_trace()?.into_iter().flat_map(|i| i.threads) {
//!     println!("tid={}", thread.thread_id);
//!     for frame in thread.stack.iter() {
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
//! Get both Python and native frames from a Linux core file by first
//! creating a core-file unwinder and then enabling native mode:
//!
//! ```rust,no_run
//! # #[cfg(target_os = "linux")]
//! # {
//! use chronon_process::LibDiscoveryMethod;
//! use chronon_unwind::{CoreFileUnwinder, ThreadSelection};
//!
//! let path = std::path::Path::new("python.core");
//! let mut unwinder = CoreFileUnwinder::from_core_file_with_native(path, LibDiscoveryMethod::Auto)?
//!     .into_native()?
//!     .init(ThreadSelection::AllThreads)?;
//!
//! for thread in unwinder.get_stack_trace()?.into_iter().flat_map(|i| i.threads) {
//!     for frame in thread.stack.iter() {
//!         if let Some(py) = frame.as_python() {
//!             println!("  [py]     {}:{} {}", py.file_name, py.location.lineno, py.func_name);
//!         } else {
//!             println!("  [native] {}:{}", frame.file_name(), frame.line_or_zero());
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
//! use chronon_unwind::{PythonUnwinder, ThreadSelection};
//! use chronon_unwind::python::stack::ThreadStatus;
//!
//! let mut unwinder = PythonUnwinder::new(12345)?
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
pub use chronon_process::{attach, MockProcess, Process, ProcessMemory};
pub mod cache;
pub mod python;
pub mod stack;
pub mod stats;
pub mod types;
pub mod unwinder;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod native;

pub use cache::{CodeObjectCache, FrameCache, FrameCacheConfig};

pub use chronon_python_engine::offsets::PyDebugOffsets;
pub use chronon_python_engine::NodeKind;
pub use chronon_python_engine::PythonRuntime;
pub use chronon_python_engine::{
    get_member_address, get_member_i32, get_member_i64, get_member_i8, get_member_isize,
    get_member_u32, get_member_u64, get_member_usize,
};
pub use chronon_python_engine::{
    make_frame_info, make_location_info, parse_linetable, read_ptr, read_py_bytes, read_py_long,
    read_py_str,
};
pub use chronon_python_engine::{BufferReadable, TLBCIndex};
pub use chronon_python_engine::{
    CodeObjectAddr, CodeObjectMarker, FrameAddr, FrameMarker, InterpreterStateAddr,
    InterpreterStateMarker, ObjectAddr, ObjectType, PythonThreadId, ThreadStateAddr,
    ThreadStateMarker,
};
pub use chronon_python_engine::{
    FrameInfo, FrameWalkContext, LocationInfo, StackChunkInfo, StackChunkList, SYNTHETIC_FILENAME,
};
pub use chronon_python_engine::{ProfilingMode, ThreadSelection, ThreadState};
pub use chronon_python_engine::{
    RemoteBytesObject, RemoteCodeObject, RemoteGcRuntimeState, RemoteInterpreterFrame,
    RemoteThreadState, RemoteUnicodeObject,
};

// Re-export process types
pub use chronon_process::{Error, ErrorContext, Result};
pub use chronon_process::{NativeThreadId, RemoteAddress, StructOffset};

// Re-export types that remain in chronon-unwind
pub use chronon_python_engine::constants::*;
pub use python::stack::{ActivityRank, ThreadInfo, ThreadStatus};
pub use stack::{NativeFrameInfo, Stack, StackFrame, StackFrameRef};
pub use stats::{ErrorStatsFormatter, SampleErrorKind, SampleErrorSnapshot, SampleErrorStats};
pub use types::frame::{
    FrameList, FrameListAllIter, FrameListAllStackIter, FrameListFlamegraphIter, FrameListIter,
    FrameRef,
};
pub use unwinder::{
    DebugConfig, Initialized, InitializedPythonUnwinder, NativeUnwindConfig, NoNativeCapture,
    PhaseTimingStats, ProfilingConfig, PythonUnwindConfig, PythonUnwinder, RemoteUnwinder,
    UnwinderConfig, UnwinderStats,
};

#[cfg(target_os = "linux")]
pub use unwinder::{
    CoreFileUnwinder, HybridCoreFileUnwinder, HybridUnwinder, InitializedCoreFileUnwinder,
    InitializedHybridCoreFileUnwinder, InitializedHybridUnwinder,
};

#[cfg(target_os = "macos")]
pub use unwinder::{HybridUnwinder, InitializedHybridUnwinder, MACOS_EAGER_MODULE_REFRESH_SAMPLES};

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use native::{
    CapturedWhileStopped, HybridFrame, HybridStack, LiveNativeCapture, NativeConfig, NativeFrame,
    NativeStack, NativeSymbol, NativeUnwinder, NativeUnwinderStats, ReadyToUnwind, SourceLocation,
    SymbolizerWrapper,
};

#[cfg(target_os = "linux")]
pub use native::{CoreFileCapture, CoreModuleLoader, LinuxLiveCapture};

#[cfg(target_os = "macos")]
pub use native::MacOSLiveCapture;

#[cfg(target_os = "macos")]
pub use chronon_suspend::ProcessController;

#[cfg(target_os = "linux")]
pub use chronon_process::LinuxProcess;

#[cfg(target_os = "linux")]
pub use chronon_process::{CoreFileProcess, CoreThreadState, LibDiscoveryMethod, SharedLibrary};

#[cfg(target_os = "macos")]
pub use chronon_process::MacOSProcess;

/// Internal APIs for advanced use cases (debugging, custom profilers).
/// Not covered by semver guarantees.
#[cfg(feature = "internal")]
pub mod internal {
    pub use crate::cache::TLBCCache;
    pub use crate::python::objects::code as code_objects;
    pub use crate::python::objects::reading as reading_objects;
    pub use crate::python::stack::frames;
    pub use crate::python::stack::frames::FrameWalker;
    pub use crate::python::stack::ThreadSampleContext;
    pub use chronon_python_engine::offsets as debug_offsets;
}

pub mod prelude {
    pub use crate::{
        DebugConfig, Error, FrameInfo, FrameList, HybridUnwinder, InterpreterResult, LocationInfo,
        NativeUnwindConfig, ProfilingConfig, ProfilingMode, PythonUnwindConfig, PythonUnwinder,
        RemoteUnwinder, Result, ThreadInfo, ThreadSelection, UnwinderConfig, UnwinderStats,
    };
}

#[macro_export]
macro_rules! debug_log {
    ($name:literal, $fmt:literal) => {
        tracing::event!(name: $name, tracing::Level::TRACE, $fmt)
    };
    ($name:literal, $fmt:literal, $($arg:tt)*) => {
        tracing::event!(name: $name, tracing::Level::TRACE, $fmt, $($arg)*)
    };
}

pub use chronon_python_engine::{
    is_prerelease_version, is_python_module, is_python_process, try_is_python_process,
    validate_debug_offsets,
};

/// Result of unwinding all threads in an interpreter.
#[derive(Debug)]
pub struct InterpreterResult {
    pub interpreter_id: i64,
    pub threads: Vec<ThreadInfo>,
}
