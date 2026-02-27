//! Shared profiler bindings internals.

use crate::profiler_internal::StreamInterners;
use crate::profiler_types::SamplingMode;
use pyo3::prelude::*;

pub(crate) const MAX_CONSECUTIVE_SAMPLE_FAILURES: u32 = 100;
pub(crate) const STREAM_CHANNEL_CAPACITY: usize = 128;

/// Live profiler that wraps `chronon::Sampler`.
///
/// Attach to a running Python process and sample its stack traces.
///
/// Note: This class is not thread-safe and cannot be shared between threads.
#[pyclass(unsendable)]
pub struct Profiler {
    pub(crate) sampler: chronon::Sampler,
    pub(crate) sample_interners: StreamInterners,
    pub(crate) pid: i32,
    pub(crate) mode: SamplingMode,
    pub(crate) native: bool,
    pub(crate) blocking: bool,
}
