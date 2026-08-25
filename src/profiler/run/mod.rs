//! Profiling-session mechanics.

pub(crate) mod attach;
pub(crate) mod control;
#[cfg(target_os = "linux")]
mod deferred_samples;
pub(crate) mod lifecycle;
pub(crate) mod native_pipeline;
pub(crate) mod sampling;
pub(crate) mod session;
pub(crate) mod snapshot;
pub(crate) mod spawn;
pub(crate) mod startup;

#[cfg(target_os = "linux")]
pub(crate) use deferred_samples::DeferredSamples;
pub(crate) use spawn::SpawnStartup;
