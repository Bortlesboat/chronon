//! Unwinder type aliases, configuration, and typestate wrappers for live and
//! core-file sampling.

mod config;
mod process_impl;
mod remote;

pub use config::{
    DebugConfig, NativeStackSize, NativeStackSizeError, NativeUnwindConfig, PhaseTimingStats,
    ProfilingConfig, PythonUnwindConfig, UnwinderConfig, UnwinderStats, MAX_NATIVE_STACK_SIZE,
};
pub use remote::{
    ControllerState, Initialized, NativeCaptureConfigExt, NativeDisabled, NativeEnabled,
    NativeState, RemoteUnwinder, Uninitialized,
};

#[cfg(target_os = "linux")]
pub use remote::{
    CoreFileUnwinder, HybridCoreFileUnwinder, HybridUnwinder, InitializedCoreFileUnwinder,
    InitializedHybridCoreFileUnwinder, InitializedHybridUnwinder,
};

#[cfg(target_os = "macos")]
pub use remote::{HybridUnwinder, InitializedHybridUnwinder, MACOS_EAGER_MODULE_REFRESH_SAMPLES};

pub use remote::InitializedPythonUnwinder;

use crate::Process;
use chronon_process::capture::ThreadCapture;

/// Type alias for Python-only stack unwinding (no native/C frames).
///
/// Use this for most Python profiling needs. For native stack unwinding
/// (to see C/Rust frames), use [`HybridUnwinder`] instead.
pub type PythonUnwinder = RemoteUnwinder<Process, NoNativeCapture>;

/// Capture type that does not support native thread state capture.
///
/// Use this when you only need Python stack unwinding (no native/C frames).
/// For native stack unwinding, use [`HybridUnwinder`] instead.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoNativeCapture;

impl ThreadCapture for NoNativeCapture {
    fn capture_inner(
        &self,
        _tid: chronon_process::NativeThreadId,
    ) -> chronon_process::Result<chronon_process::capture::CapturedState> {
        Err(chronon_process::Error::NativeCaptureDisabled)
    }
}
