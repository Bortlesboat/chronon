use crate::capture::{validate_pid, CaptureOptions, SamplingMode};
use crate::convert::{snapshot_threads_from, StreamInterners, ThreadSnapshot};
use crate::error::sampler_err_to_py;
use crate::thread_flags::py_bool;
use pyo3::exceptions::{PyPermissionError, PyRuntimeError};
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
pub struct Profiler {
    sampler: chronon::Sampler,
    sample_interners: StreamInterners,
    pid: i32,
    options: CaptureOptions,
}

#[pymethods]
impl Profiler {
    /// Attach to a running Python process.
    ///
    /// Args:
    ///     pid: Process ID to attach to.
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
    #[pyo3(signature = (pid, native=false, mode=SamplingMode::All, blocking=false))]
    fn new(pid: i32, native: bool, mode: SamplingMode, blocking: bool) -> PyResult<Self> {
        validate_pid(pid)?;
        let options = CaptureOptions::new(mode, native, blocking, false);
        let sampler = options
            .sampler_builder()
            .attach(pid)
            .map_err(sampler_err_to_py)?;
        Ok(Self {
            sampler,
            sample_interners: StreamInterners::with_capacity(256),
            pid,
            options,
        })
    }

    /// Take a single sample, returning typed thread snapshots.
    fn sample(&mut self) -> PyResult<Vec<ThreadSnapshot>> {
        // Sampler is !Send due to Rc-backed interning, so this ptrace cycle holds the GIL.
        for attempt in 0..=LIVE_SAMPLE_RETRIES {
            match self.sampler.sample() {
                Ok(trace) => {
                    return Ok(snapshot_threads_from(
                        trace.threads(),
                        &mut self.sample_interners,
                    ));
                }
                Err(error) => {
                    if attempt == LIVE_SAMPLE_RETRIES || !error.is_retryable_live_sample_failure() {
                        return Err(sampler_err_to_py(error));
                    }

                    thread::sleep(LIVE_SAMPLE_RETRY_DELAY);
                    self.sampler = self
                        .options
                        .sampler_builder()
                        .attach(self.pid)
                        .map_err(sampler_err_to_py)?;
                }
            }
        }

        Err(PyRuntimeError::new_err(
            "live sample retry loop exhausted unexpectedly",
        ))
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
            self.options.mode(),
            py_bool(self.options.native()),
            py_bool(self.options.blocking())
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
pub fn is_python_process(pid: i32) -> PyResult<bool> {
    validate_pid(pid)?;
    match chronon::is_python_process(pid) {
        Ok(is_python) => Ok(is_python),
        Err(error) if error.is_permission_denied() => Err(PyPermissionError::new_err(
            "Permission denied - cannot read process memory map. \
             Try running with elevated privileges or check /proc/sys/kernel/yama/ptrace_scope",
        )),
        Err(_) => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn native_merge_alignment_failures_are_retryable() {
        let error = chronon::api::Error::Sample {
            source: chronon::Error::InvalidData(
                "Native/Python stack merge alignment failed".to_string(),
            ),
            kind: Some(chronon::api::SampleFailureKind::NativePythonMergeAlignment),
        };
        assert!(error.is_retryable_live_sample_failure());
    }

    #[test]
    fn unrelated_sample_failures_are_not_retryable() {
        let error = chronon::api::Error::Sample {
            source: chronon::Error::InvalidData("thread list corrupted".to_string()),
            kind: None,
        };
        assert!(!error.is_retryable_live_sample_failure());
    }

    #[test]
    fn attach_failures_are_not_retryable() {
        let error = chronon::api::Error::Attach {
            source: chronon::Error::InvalidData("process vanished".to_string()),
        };
        assert!(!error.is_retryable_live_sample_failure());
    }
}
