//! Native stack unwinding support for hybrid Python + C/C++/Rust profiling.
//!
//! DWARF-based stack unwinding using the `framehop` crate, with symbolization
//! via `wholesym`. Integrates with Python frame walking to produce unified
//! hybrid stack traces. On Linux, uses ptrace for thread state capture and
//! /proc/maps for module discovery. On macOS, uses Mach APIs for thread state
//! capture and dyld for module discovery.

pub(crate) mod hybrid;
mod native_only;
mod processor;

pub(crate) use chronon_native_engine::{NativeProcessing, ProcessedNativeStack};

pub(crate) fn map_native_error(error: chronon_native_engine::Error) -> crate::Error {
    match error {
        chronon_native_engine::Error::NativeUnwinderUnavailable => {
            crate::Error::NativeUnwinderUnavailable
        }
        error => crate::Error::NativeUnwind {
            source: Box::new(error),
        },
    }
}

pub(crate) fn is_fatal_native_truncation(kind: Option<NativeFramehopErrorKind>) -> bool {
    matches!(kind, Some(NativeFramehopErrorKind::CouldNotReadStack))
}

const TRUNCATED_STACK: &str = "<stack truncated>";

pub(crate) fn frame_list_from_native_stack(stack: NativeStack) -> crate::FrameList {
    if !stack.stop_reason.is_truncated() {
        return crate::FrameList::from_native(stack.into_frames());
    }
    let frames = stack
        .into_frames()
        .into_iter()
        .map(HybridFrame::Native)
        .chain(std::iter::once(HybridFrame::Python(
            crate::FrameInfo::synthetic(TRUNCATED_STACK),
        )))
        .collect();
    crate::FrameList::from_hybrid(frames)
}

pub use chronon_native_engine::{
    unresolved_module_display_name, NativeFrame, NativeFrameKind, NativeFrameResolution,
    NativeFramehopErrorKind, NativeModule, NativeModuleRef, NativeStack, NativeSymbol,
    NativeSymbolizationMode, NativeUnwindFallbackKind, NativeUnwinderStats, RawNativeStack,
    SourceLocation, UnresolvedFrameIdentity,
};
pub use chronon_native_engine::{NativeProcessorSetup, NativeUnwinder};
pub use hybrid::HybridFrame;
#[cfg(target_os = "linux")]
pub use native_only::CoreNativeOnlyUnwinder;
pub use native_only::NativeOnlyUnwinder;
pub(crate) use processor::{deferred_native_setup, update_deferred_batch};
pub use processor::{
    CapturedSampleBatch, DeferredCaptureState, DeferredNativeSetup, NativeBatchResult,
    NativeProcessorStats, NativeSampleProcessor,
};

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

pub(crate) use chronon_native_engine::NativeUnwindStopReason;

#[cfg(test)]
mod tests {
    use super::map_native_error;
    use chronon_native_engine::Error as NativeError;

    #[test]
    fn native_error_wrappers_preserve_os_error_codes() {
        for (error, expected_code) in [
            (
                NativeError::Io(std::io::Error::from_raw_os_error(libc::EACCES)),
                libc::EACCES,
            ),
            (
                NativeError::Process(chronon_process::Error::Io(
                    std::io::Error::from_raw_os_error(libc::EPERM),
                )),
                libc::EPERM,
            ),
        ] {
            let error = map_native_error(error);
            assert!(error.is_permission_denied());
            assert_eq!(error.os_error_code(), Some(expected_code));
        }

        let error = map_native_error(NativeError::Io(std::io::Error::from_raw_os_error(
            libc::ENOENT,
        )));
        assert!(!error.is_permission_denied());
        assert_eq!(error.os_error_code(), Some(libc::ENOENT));
    }
}
