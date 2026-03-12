//! Native stack unwinding support for hybrid Python + C/C++/Rust profiling.
//!
//! DWARF-based stack unwinding using the `framehop` crate, with symbolization
//! via `wholesym`. Integrates with Python frame walking to produce unified
//! hybrid stack traces. On Linux, uses ptrace for thread state capture and
//! /proc/maps for module discovery. On macOS, uses Mach APIs for thread state
//! capture and dyld for module discovery.

pub mod hybrid;
pub mod unwinder;

pub use chronon_native_engine::{
    is_python_module, path_to_name, CapturedThreadState, ModuleInfoRecord, ModuleSource,
    NativeConfig, NativeFrame, NativeFramehopErrorKind, NativeStack, NativeSymbol,
    NativeUnwindStopReason, NativeUnwinderStats, SymModule, SymbolizerWrapper, SymbolsRc,
};
pub use chronon_process::capture::{CapturedState, StackAccess, ThreadCapture};
pub use hybrid::{HybridFrame, HybridStack};
pub use unwinder::NativeUnwinder;

#[cfg(target_os = "macos")]
pub use chronon_native_engine::MacOSLiveCapture;
#[cfg(target_os = "linux")]
pub use chronon_native_engine::{CoreFileCapture, LinuxLiveCapture};

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
pub use chronon_native_engine::linux::r_debug;
#[cfg(target_os = "linux")]
pub use chronon_native_engine::linux::CoreModuleLoader;
#[cfg(target_os = "linux")]
pub use chronon_native_engine::linux::PtraceCapture;
#[cfg(target_os = "linux")]
pub use chronon_native_engine::linux::{ModuleInfo as LinuxModuleInfo, ModuleManager};

#[cfg(target_os = "macos")]
pub use chronon_native_engine::macos::mach;
#[cfg(target_os = "macos")]
pub use chronon_native_engine::macos::mach::{get_thread_id, MachCapture, MachThreadInfo};
#[cfg(target_os = "macos")]
pub use chronon_native_engine::macos::{DyldModuleManager, ModuleInfo as MacOSModuleInfo};
