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

#[derive(Clone, Copy)]
pub(crate) struct CaptureOptions {
    mode: SamplingMode,
    native: bool,
    blocking: bool,
    opcodes: bool,
}

impl CaptureOptions {
    pub(crate) fn new(mode: SamplingMode, native: bool, blocking: bool, opcodes: bool) -> Self {
        Self {
            mode,
            native,
            blocking,
            opcodes,
        }
    }

    pub(crate) fn sampler_builder(self) -> chronon::SamplerBuilder {
        let mut builder = chronon::SamplerBuilder::default().mode(self.mode.into());
        if self.native {
            builder = builder.native();
        }
        if self.blocking {
            builder = builder.blocking();
        }
        if self.opcodes {
            builder = builder.opcodes();
        }
        builder
    }

    pub(crate) fn mode(self) -> SamplingMode {
        self.mode
    }

    pub(crate) fn native(self) -> bool {
        self.native
    }

    pub(crate) fn blocking(self) -> bool {
        self.blocking
    }
}

#[derive(Clone, Copy)]
pub(crate) struct CaptureConfig {
    sample_interval_us: NonZeroU64,
    options: CaptureOptions,
}

impl CaptureConfig {
    pub(crate) fn new(sample_interval_us: u64, options: CaptureOptions) -> PyResult<Self> {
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

    pub(crate) fn record_opcodes(self) -> bool {
        self.options.opcodes
    }

    pub(crate) fn sampler_builder(self) -> chronon::SamplerBuilder {
        self.options.sampler_builder()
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
        }
    }

    #[test]
    fn capture_options_preserve_settings() {
        let modes = [
            SamplingMode::All,
            SamplingMode::CpuOnly,
            SamplingMode::GilOnly,
            SamplingMode::Exception,
        ];

        for mode in modes {
            for flags in 0..8 {
                let native = flags & 1 != 0;
                let blocking = flags & 2 != 0;
                let opcodes = flags & 4 != 0;
                let options = CaptureOptions::new(mode, native, blocking, opcodes);
                let config = CaptureConfig::new(1, options).expect("valid capture config");

                assert_eq!(options.mode(), mode);
                assert_eq!(options.native(), native);
                assert_eq!(options.blocking(), blocking);
                assert_eq!(config.record_opcodes(), opcodes);
            }
        }
    }
}
