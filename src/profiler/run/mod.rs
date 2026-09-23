//! Profiling-session mechanics.

pub mod attach;
pub mod control;
#[cfg(target_os = "linux")]
mod deferred_samples;
pub mod lifecycle;
pub mod native_pipeline;
pub mod sampling;
pub mod session;
pub mod snapshot;
pub mod spawn;
pub mod startup;

#[cfg(target_os = "linux")]
pub use deferred_samples::DeferredSamples;

pub mod batch;
pub mod sample_loop;
