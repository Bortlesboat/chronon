//! Validation and mapping of Python capture options.

#![allow(
    clippy::clone_on_copy,
    reason = "PyO3 generates Clone-based extraction for Copy enums in this module."
)]

use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use std::num::NonZeroU64;
use std::time::Duration;

/// Sampling mode enumeration.
#[pyclass(module = "chronon.types", eq, eq_int, from_py_object)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SamplingMode {
    /// Sample all threads (wall-clock profiling).
    All = 0,
    /// Only sample threads currently on CPU.
    CpuOnly = 1,
    /// Only sample the thread holding the GIL.
    GilOnly = 2,
    /// Only sample threads with active exceptions.
    Exception = 3,
}

impl From<SamplingMode> for chronon::ProfilingMode {
    fn from(mode: SamplingMode) -> Self {
        match mode {
            SamplingMode::All => Self::Wall,
            SamplingMode::CpuOnly => Self::Cpu,
            SamplingMode::GilOnly => Self::Gil,
            SamplingMode::Exception => Self::Exception,
        }
    }
}

impl From<chronon::ProfilingMode> for SamplingMode {
    fn from(mode: chronon::ProfilingMode) -> Self {
        match mode {
            chronon::ProfilingMode::Wall | chronon::ProfilingMode::All => Self::All,
            chronon::ProfilingMode::Cpu => Self::CpuOnly,
            chronon::ProfilingMode::Gil => Self::GilOnly,
            chronon::ProfilingMode::Exception => Self::Exception,
        }
    }
}

#[derive(Clone, Copy)]
/// Validated options shared by file and streaming capture.
pub(crate) struct CaptureConfig {
    sample_interval_us: NonZeroU64,
    pub(crate) options: chronon::SamplingOptions,
}

impl CaptureConfig {
    pub(crate) fn new(
        sample_interval_us: u64,
        options: chronon::SamplingOptions,
    ) -> PyResult<Self> {
        let sample_interval_us = NonZeroU64::new(sample_interval_us)
            .ok_or_else(|| PyValueError::new_err("sample_interval_us must be greater than zero"))?;
        Ok(Self {
            sample_interval_us,
            options,
        })
    }

    pub(crate) fn sample_interval_us(self) -> NonZeroU64 {
        self.sample_interval_us
    }
}

fn parse_duration(value: f64, allow_zero: bool, error_message: &'static str) -> PyResult<Duration> {
    let is_invalid = !value.is_finite()
        || (if allow_zero {
            value < 0.0
        } else {
            value <= 0.0
        });
    if is_invalid {
        return Err(PyValueError::new_err(error_message));
    }
    Duration::try_from_secs_f64(value).map_err(|_| PyValueError::new_err(error_message))
}

pub(crate) fn parse_wait_timeout(value: Option<f64>) -> PyResult<Option<Duration>> {
    value
        .map(|value| parse_duration(value, true, "timeout must be a finite non-negative number"))
        .transpose()
}

pub(crate) fn parse_capture_duration(value: Option<f64>) -> PyResult<Option<Duration>> {
    value
        .map(|value| {
            parse_duration(
                value,
                false,
                "duration_secs must be a finite positive number",
            )
        })
        .transpose()
}

pub(crate) fn validate_pid(pid: i32) -> PyResult<()> {
    if pid <= 0 {
        return Err(PyValueError::new_err("pid must be a positive integer"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sampling_modes_map_to_unwinder_modes() {
        let cases = [
            (SamplingMode::All, chronon::ProfilingMode::Wall),
            (SamplingMode::CpuOnly, chronon::ProfilingMode::Cpu),
            (SamplingMode::GilOnly, chronon::ProfilingMode::Gil),
            (SamplingMode::Exception, chronon::ProfilingMode::Exception),
        ];
        for (mode, expected) in cases {
            assert_eq!(chronon::ProfilingMode::from(mode), expected);
            assert_eq!(SamplingMode::from(expected), mode);
        }
    }
}
