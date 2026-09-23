//! Unwinder type aliases, configuration, and typestate wrappers for live and
//! core-file sampling.

mod config;
mod process_impl;
mod remote;

pub use config::{
    NativeStackSize, NativeStackSizeError, NativeUnwindConfig, PhaseTimingStats, ProfilingConfig,
    ProfilingMode, PythonUnwindConfig, ThreadSelection, UnwinderConfig, UnwinderStats,
};
pub(crate) use remote::RemoteUnwinderState;
pub use remote::{Initialized, RemoteUnwinder, Uninitialized};

#[cfg(target_os = "linux")]
pub use remote::{CoreFileUnwinder, HybridUnwinder, InitializedHybridUnwinder};

#[cfg(target_os = "macos")]
pub use remote::{HybridUnwinder, InitializedHybridUnwinder, MACOS_EAGER_MODULE_REFRESH_SAMPLES};

pub use remote::InitializedPythonUnwinder;

use chronon_native_engine::capture_contract::ThreadCapture;
use chronon_process::Process;

/// Type alias for Python-only stack unwinding (no native/C frames).
///
/// Use this for most Python profiling needs. For native stack unwinding
/// (to see C/Rust frames), use [`HybridUnwinder`] instead.
pub type PythonUnwinder = RemoteUnwinder<Process, NoNativeCapture>;

/// Capture type that does not support native thread state capture.
///
/// Use this when you only need Python stack unwinding (no native/C frames).
/// For native stack unwinding, use [`HybridUnwinder`] instead.
pub struct NoNativeCapture;

impl ThreadCapture for NoNativeCapture {
    fn capture_inner(
        &self,
        _identity: chronon_native_engine::capture_contract::CapturedThreadIdentity,
    ) -> chronon_process::Result<chronon_native_engine::capture_contract::CapturedState> {
        Err(chronon_process::Error::NativeCaptureDisabled)
    }
}
