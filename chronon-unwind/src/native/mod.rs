//! Native stack unwinding support for hybrid Python + C/C++/Rust profiling.
//!
//! DWARF-based stack unwinding using the `framehop` crate, with symbolization
//! via `wholesym`. Integrates with Python frame walking to produce unified
//! hybrid stack traces. On Linux, uses ptrace for thread state capture and
//! /proc/maps for module discovery. On macOS, uses Mach APIs for thread state
//! capture and dyld for module discovery.

pub(crate) mod hybrid;
mod native_only;
mod unwinder;

pub use chronon_native_engine::{
    unresolved_module_display_name, NativeFrame, NativeFrameKind, NativeFrameResolution,
    NativeFramehopErrorKind, NativeModule, NativeModuleRef, NativeStack, NativeSymbol,
    NativeSymbolFlags, NativeSymbolizationMode, NativeUnwinderStats, SourceLocation,
    UnresolvedFrameIdentity,
};
pub(crate) use chronon_native_engine::{NativeConfig, NativeUnwindStopReason};
pub use hybrid::HybridFrame;
#[cfg(target_os = "linux")]
pub use native_only::CoreNativeOnlyUnwinder;
pub use native_only::NativeOnlyUnwinder;
pub use unwinder::NativeUnwinder;

#[cfg(target_os = "macos")]
pub use chronon_native_engine::MacOSLiveCapture;
#[cfg(target_os = "linux")]
pub use chronon_native_engine::{CoreFileCapture, LinuxLiveCapture};

#[cfg(target_os = "macos")]
pub(crate) use chronon_native_engine::find_thread_act;
#[cfg(target_os = "macos")]
pub use chronon_native_engine::get_thread_identifier;
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
pub use chronon_native_engine::RDebugReader;
