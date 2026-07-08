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
    basename_start, is_python_module, path_to_name, CapturedWhileStopped, LiveNativeCapture,
    ModuleInfoRecord, ModuleSource, NativeConfig, NativeFrame, NativeFramehopErrorKind,
    NativeStack, NativeSymbol, NativeSymbolFlags, NativeSymbolRef, NativeUnwindStopReason,
    NativeUnwinderStats, ReadyToUnwind, SourceLocation, SymModule, SymbolizerWrapper, SymbolsRc,
};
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
pub use chronon_native_engine::linux::{ModuleInfo as LinuxModuleInfo, ModuleManager};

#[cfg(target_os = "macos")]
pub use chronon_native_engine::macos::mach;
#[cfg(target_os = "macos")]
pub use chronon_native_engine::macos::mach::{get_thread_id, MachThreadInfo};
#[cfg(target_os = "macos")]
pub use chronon_native_engine::macos::{DyldModuleManager, ModuleInfo as MacOSModuleInfo};
