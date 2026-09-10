//! Attach and initialization mechanics shared by profiling frontends.

use crate::profiler::unwinder::{AnyUnwinder, InitializedAnyUnwinder};

#[derive(Debug, thiserror::Error)]
/// Failure to create or initialize a native-only unwinder.
pub(crate) enum NativeAttachError {
    #[error("could not create the native unwinder: {0}")]
    Create(#[source] chronon::Error),
    #[error("could not initialize the native unwinder: {0}")]
    Initialize(#[source] chronon::Error),
}

pub(crate) fn attach_native(
    pid: i32,
    config: chronon::UnwinderConfig,
) -> Result<InitializedAnyUnwinder, NativeAttachError> {
    let unwinder =
        AnyUnwinder::create_native_only_deferred(pid, config).map_err(NativeAttachError::Create)?;
    unwinder
        .init(chronon::ThreadSelection::AllThreads)
        .map_err(NativeAttachError::Initialize)
}

#[derive(Debug, thiserror::Error)]
#[error("the target runtime does not support exception detection")]
/// Requested exception profiling is unavailable for the attached runtime.
pub(crate) struct ExceptionDetectionUnsupported;

pub(crate) fn ensure_exception_detection_supported(
    mode: chronon::ProfilingMode,
    unwinder: &InitializedAnyUnwinder,
) -> Result<(), ExceptionDetectionUnsupported> {
    if matches!(mode, chronon::ProfilingMode::Exception) && !unwinder.supports_exception_detection()
    {
        Err(ExceptionDetectionUnsupported)
    } else {
        Ok(())
    }
}
