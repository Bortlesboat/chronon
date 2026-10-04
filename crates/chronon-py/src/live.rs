//! Synchronous live sampling exposed to Python.

use crate::capture::{validate_pid, SamplingMode};
use crate::convert::{snapshot_threads_from, StreamInterners, ThreadSnapshot};
use crate::error::SamplingError;
use crate::thread_flags::py_bool;
use pyo3::exceptions::PyPermissionError;
use pyo3::prelude::*;
use std::thread;
use std::time::Duration;

const LIVE_SAMPLE_RETRIES: u32 = 3;
const LIVE_SAMPLE_RETRY_DELAY: Duration = Duration::from_millis(2);

#[pyclass(module = "chronon.types", unsendable)]
/// Live profiler that wraps `chronon::Sampler`.
///
/// Attach to a running Python process and sample its stack traces.
///
/// Note: This class is not thread-safe and cannot be shared between threads.
pub(crate) struct Profiler {
    sampler: chronon::Sampler,
    sample_interners: StreamInterners,
    pid: i32,
    options: chronon::SamplingOptions,
}

#[pymethods]
impl Profiler {
    /// Attach to a running Python process.
    ///
    /// Args:
    ///     pid: Process ID to attach to.
    ///     subinterpreters: Include interpreters other than the main interpreter.
    ///     native: Enable native (C/C++/Rust) stack unwinding.
    ///     mode: Sampling mode (`All`, `CpuOnly`, `GilOnly`, or `Exception`).
    ///     blocking: Enable blocking mode for atomic sampling.
    ///
    /// Returns:
    ///     Profiler instance attached to the process.
    ///
    /// Raises:
    ///     `PermissionError`: If permission is denied.
    ///     `ValueError`: If target is not a Python process.
    ///     `RuntimeError`: If attachment fails.
    #[new]
    #[pyo3(signature = (pid, native=false, mode=SamplingMode::All, blocking=false, subinterpreters=false))]
    fn new(
        pid: i32,
        native: bool,
        mode: SamplingMode,
        blocking: bool,
        subinterpreters: bool,
    ) -> PyResult<Self> {
        validate_pid(pid)?;
        let options = chronon::SamplingOptions {
            subinterpreters,
            mode: mode.into(),
            native,
            blocking,
            opcodes: false,
        };
        let sampler = chronon::Sampler::attach(pid, options).map_err(SamplingError::from)?;
        Ok(Self {
            sampler,
            sample_interners: StreamInterners::with_capacity(256),
            pid,
            options,
        })
    }

    /// Take a single sample, returning typed thread snapshots.
    fn sample(&mut self) -> Result<Vec<ThreadSnapshot>, SamplingError> {
        // Sampler is !Send due to Rc-backed interning, so this ptrace cycle holds the GIL.
        let mut retries_left = LIVE_SAMPLE_RETRIES;
        loop {
            match self.sampler.sample() {
                Ok(interpreters) => {
                    return Ok(snapshot_threads_from(
                        &interpreters,
                        &mut self.sample_interners,
                    ));
                }
                Err(error) => {
                    if retries_left == 0 || !error.is_retryable_live_sample_failure() {
                        return Err(error.into());
                    }
                    retries_left -= 1;

                    thread::sleep(LIVE_SAMPLE_RETRY_DELAY);
                    self.sampler = chronon::Sampler::attach(self.pid, self.options)?;
                }
            }
        }
    }

    /// Get the Python version of the attached process.
    ///
    /// Returns:
    ///     Tuple of (major, minor, micro) version numbers.
    fn python_version(&self) -> (u32, u32, u32) {
        self.sampler.python_version()
    }

    fn __repr__(&self) -> String {
        format!(
            "Profiler(pid={}, mode={:?}, native={}, blocking={})",
            self.pid,
            SamplingMode::from(self.options.mode),
            py_bool(self.options.native),
            py_bool(self.options.blocking)
        )
    }
}

/// Check if a process is a Python process.
///
/// Args:
///     pid: Process ID to check.
///
/// Returns:
///     True if the process is a Python process, False otherwise.
///
/// Raises:
///     `PermissionError`: If the process memory map cannot be read due to
///         insufficient privileges (e.g. ptrace_scope restrictions).
///     `ValueError`: If the pid is not a positive integer.
#[pyfunction]
pub(crate) fn is_python_process(pid: i32) -> PyResult<bool> {
    validate_pid(pid)?;
    match chronon::is_python_process(pid) {
        Ok(is_python) => Ok(is_python),
        Err(error) if error.is_permission_denied() => {
            #[cfg(target_os = "linux")]
            let message = "Permission denied - cannot read process memory map. Try running with elevated privileges or check /proc/sys/kernel/yama/ptrace_scope";
            #[cfg(target_os = "macos")]
            let message = "Permission denied: cannot inspect the process. Check debugger signing and privileges; SIP-protected processes cannot be attached";
            Err(PyPermissionError::new_err(message))
        }
        Err(_) => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn native_merge_alignment_failures_are_retryable() {
        let error = chronon::SamplerError::Sample {
            source: chronon::Error::native_python_merge_alignment_failed(
                chronon::MergeAlignmentCause::NativeFramehop(
                    chronon::NativeFramehopErrorKind::CouldNotReadStack,
                ),
            ),
        };
        assert!(error.is_retryable_live_sample_failure());
    }

    #[test]
    fn unrelated_sample_failures_are_not_retryable() {
        let error = chronon::SamplerError::Sample {
            source: chronon::Error::InvalidData("thread list corrupted".to_string()),
        };
        assert!(!error.is_retryable_live_sample_failure());
    }

    #[test]
    fn attach_failures_are_not_retryable() {
        let error = chronon::SamplerError::Attach {
            source: chronon::Error::InvalidData("process vanished".to_string()),
        };
        assert!(!error.is_retryable_live_sample_failure());
    }
}
