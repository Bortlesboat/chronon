use crate::error::sampler_err_to_py;
use crate::profiler_common::{Profiler, STREAM_CHANNEL_CAPACITY};
use crate::profiler_internal::{
    sample_until_file, sample_until_stream, snapshot_threads_from, wait_for_job_terminal,
    StreamInterners,
};
use crate::profiler_types::{
    reap_join_handle, CaptureConfig, CaptureOptions, JobData, JobState, ProcessRecordStream,
    ProfileProcessJob, ProfileRunResult, SampleRecord, SamplingError, SamplingMode,
    SnapshotRequest, ThreadSnapshot,
};
use crate::thread_flags::py_bool;
use pyo3::exceptions::{PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const LIVE_SAMPLE_RETRIES: u32 = 3;
const LIVE_SAMPLE_RETRY_DELAY: Duration = Duration::from_millis(2);

#[inline]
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

#[inline]
fn parse_timeout_duration(value: f64) -> PyResult<Duration> {
    parse_duration(value, true, "timeout must be a finite non-negative number")
}

#[inline]
fn parse_capture_duration(value: f64) -> PyResult<Duration> {
    parse_duration(
        value,
        false,
        "duration_secs must be a finite positive number",
    )
}

#[inline]
fn parse_optional_duration(
    value: Option<f64>,
    parse_one: fn(f64) -> PyResult<Duration>,
) -> PyResult<Option<Duration>> {
    value.map(parse_one).transpose()
}

#[inline]
fn validate_sample_interval(sample_interval_us: u64) -> PyResult<()> {
    if sample_interval_us == 0 {
        return Err(PyValueError::new_err(
            "sample_interval_us must be greater than zero",
        ));
    }
    Ok(())
}

#[inline]
fn validate_pid(pid: i32) -> PyResult<()> {
    if pid <= 0 {
        return Err(PyValueError::new_err("pid must be a positive integer"));
    }
    Ok(())
}

#[inline]
fn is_retryable_live_sample_error(err: &chronon::api::Error) -> bool {
    err.is_retryable_live_sample_failure()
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
        for attempt in 0..=LIVE_SAMPLE_RETRIES {
            match self.sampler.sample() {
                Ok(trace) => {
                    return Ok(snapshot_threads_from(
                        trace.threads(),
                        &mut self.sample_interners,
                    ));
                }
                Err(err) => {
                    if attempt == LIVE_SAMPLE_RETRIES || !is_retryable_live_sample_error(&err) {
                        return Err(sampler_err_to_py(err));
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
    fn python_version(&self) -> (u8, u8, u8) {
        self.sampler.python_version()
    }

    fn __repr__(&self) -> String {
        format!(
            "Profiler(pid={}, mode={:?}, native={}, blocking={})",
            self.pid,
            self.options.mode,
            py_bool(self.options.native),
            py_bool(self.options.blocking)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::is_retryable_live_sample_error;

    #[test]
    fn native_merge_alignment_failures_are_retryable() {
        let err = chronon::api::Error::Sample {
            message: "Native/Python stack merge alignment failed".to_string(),
            kind: Some(chronon::api::SampleFailureKind::NativePythonMergeAlignment),
        };
        assert!(is_retryable_live_sample_error(&err));
    }

    #[test]
    fn unrelated_sample_failures_are_not_retryable() {
        let err = chronon::api::Error::Sample {
            message: "thread list corrupted".to_string(),
            kind: None,
        };
        assert!(!is_retryable_live_sample_error(&err));
    }

    #[test]
    fn attach_failures_are_not_retryable() {
        let err = chronon::api::Error::Attach("process vanished".to_string());
        assert!(!is_retryable_live_sample_error(&err));
    }
}

impl ProfileProcessJob {
    #[inline]
    fn state(&self) -> PyResult<JobState> {
        let (lock, _) = &*self.shared;
        let data = lock
            .lock()
            .map_err(|_| PyRuntimeError::new_err("job lock poisoned"))?;
        Ok(data.state)
    }
}

#[pymethods]
impl ProfileProcessJob {
    #[getter]
    fn pid(&self) -> i32 {
        self.pid
    }

    #[getter]
    fn output(&self) -> PathBuf {
        self.output_path.clone()
    }

    #[getter]
    fn output_path(&self) -> PathBuf {
        self.output_path.clone()
    }

    #[getter]
    fn done(&self) -> PyResult<bool> {
        Ok(self.state()?.is_terminal())
    }

    /// Return the current job state without blocking.
    fn poll(&self) -> PyResult<JobState> {
        self.state()
    }

    /// Request cooperative cancellation of the background profiling job.
    fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// Write a point-in-time snapshot of the profile data collected so far.
    ///
    /// The profiling session continues after the snapshot is written.
    /// Blocks (with GIL released) until the file is written.
    ///
    /// Args:
    ///     output: Path to write the snapshot to. If ``None``, an
    ///         auto-generated sequential filename is used (e.g.
    ///         ``output.001.bin`` or ``output.001.chronon``, matching the
    ///         profiling job's configured output path).
    ///
    /// Returns:
    ///     The path the snapshot was written to.
    ///
    /// Raises:
    ///     ``RuntimeError``: If the profiling job is no longer running.
    #[pyo3(signature = (output=None))]
    fn snapshot(&self, py: Python<'_>, output: Option<PathBuf>) -> PyResult<PathBuf> {
        if self.state()?.is_terminal() {
            return Err(PyRuntimeError::new_err(
                "cannot snapshot: profiling job is no longer running",
            ));
        }

        let path = output.unwrap_or_else(|| {
            let seq = self.snapshot_seq.fetch_add(1, Ordering::Relaxed);
            let name = chronon_formats::output::snapshot_filename(
                &self.output_path.to_string_lossy(),
                seq,
            );
            PathBuf::from(name)
        });

        let (resp_tx, resp_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
        let req = SnapshotRequest {
            path: path.clone(),
            response: resp_tx,
        };

        self.snapshot_tx
            .send(req)
            .map_err(|_| PyRuntimeError::new_err("cannot snapshot: profiling thread has exited"))?;

        // Block waiting for the response with GIL released.
        py.detach(move || {
            resp_rx
                .recv()
                .unwrap_or(Err("profiling thread exited before responding".into()))
        })
        .map(|()| path)
        .map_err(PyRuntimeError::new_err)
    }

    /// Wait for the background profiling job to finish.
    ///
    /// Args:
    ///     timeout: Optional timeout in seconds. If omitted, wait indefinitely.
    ///
    /// Returns:
    ///     A `ProfileRunResult` when the job completes successfully.
    ///
    /// Raises:
    ///     `TimeoutError`: If the timeout elapses before completion.
    ///     `RuntimeError`, `PermissionError`, or `ValueError`: If the profiling
    ///         job fails.
    fn wait(&mut self, py: Python<'_>, timeout: Option<f64>) -> PyResult<ProfileRunResult> {
        let timeout = parse_optional_duration(timeout, parse_timeout_duration)?;
        let shared = Arc::clone(&self.shared);
        let data = py.detach(move || wait_for_job_terminal(&shared, timeout))?;

        if let Some(handle) = self.handle.take() {
            py.detach(move || {
                let _ = handle.join();
            });
        }

        match data.state {
            JobState::Done => data
                .result
                .clone()
                .ok_or_else(|| PyRuntimeError::new_err("profile job completed without result")),
            JobState::Cancelled => data
                .result
                .clone()
                .ok_or_else(|| PyRuntimeError::new_err("profile job cancelled")),
            JobState::Failed => Err(data
                .error
                .clone()
                .map(|e| e.into_pyerr())
                .unwrap_or_else(|| PyRuntimeError::new_err("profile job failed"))),
            _ => Err(PyRuntimeError::new_err("unexpected profile job state")),
        }
    }

    fn __repr__(&self) -> String {
        format!(
            "ProfileProcessJob(pid={}, output='{}')",
            self.pid,
            self.output_path.display()
        )
    }
}

#[pymethods]
impl ProcessRecordStream {
    fn __enter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __exit__(
        &mut self,
        py: Python<'_>,
        _exc_type: Option<&Bound<'_, PyAny>>,
        _exc: Option<&Bound<'_, PyAny>>,
        _tb: Option<&Bound<'_, PyAny>>,
    ) {
        self.close(py);
    }

    fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __next__(&mut self, py: Python<'_>) -> PyResult<Option<SampleRecord>> {
        let Some(receiver) = self.receiver.take() else {
            // Preserve iterator contract: exhausted iterators keep returning
            // StopIteration instead of switching to RuntimeError.
            return Ok(None);
        };

        // Release the GIL while blocking on recv() so other Python threads can run.
        let (receiver, result) = py.detach(move || {
            let result = receiver.recv();
            (receiver, result)
        });
        self.receiver = Some(receiver);

        match result {
            Ok(Ok(record)) => Ok(Some(record)),
            Ok(Err(err)) => Err(err.into_pyerr()),
            Err(_) => {
                self.receiver.take();
                Ok(None)
            }
        }
    }

    /// Stop the stream and wait for the background sampling thread to exit.
    fn close(&mut self, py: Python<'_>) {
        if let Some(handle) = self.close_without_join() {
            py.detach(move || {
                let _ = handle.join();
            });
        }
    }

    fn __repr__(&self) -> String {
        let state = if self.handle.is_some() {
            "open"
        } else {
            "closed"
        };
        format!("ProcessRecordStream(state='{state}')")
    }
}

impl ProcessRecordStream {
    fn close_without_join(&mut self) -> Option<std::thread::JoinHandle<()>> {
        self.cancel.store(true, Ordering::Relaxed);
        // Drop the receiver first to unblock the sender.
        self.receiver.take();
        self.handle.take()
    }
}

impl Drop for ProcessRecordStream {
    fn drop(&mut self) {
        if let Some(handle) = self.close_without_join() {
            reap_join_handle(handle);
        }
    }
}

#[pyfunction]
#[pyo3(signature = (pid, output_path, duration_secs=5.0, sample_interval_us=1000, mode=SamplingMode::All, native=false, blocking=false, opcodes=false))]
#[allow(clippy::too_many_arguments)]
/// Start background profiling and write the captured profile to `output_path`.
///
/// Args:
///     pid: Process ID to attach to.
///     output_path: Destination path for the final profile.
///     duration_secs: How long to profile before finishing.
///     sample_interval_us: Sampling interval in microseconds.
///     mode: Sampling mode (`All`, `CpuOnly`, `GilOnly`, or `Exception`).
///     native: Enable native (C/C++/Rust) stack unwinding.
///     blocking: Enable blocking mode for atomic sampling.
///     opcodes: Record Python bytecode opcodes when available.
///
/// Returns:
///     A `ProfileProcessJob` handle that can be polled, cancelled, snapshotted,
///     or waited to completion.
pub fn profile_process(
    pid: i32,
    output_path: PathBuf,
    duration_secs: f64,
    sample_interval_us: u64,
    mode: SamplingMode,
    native: bool,
    blocking: bool,
    opcodes: bool,
) -> PyResult<ProfileProcessJob> {
    validate_pid(pid)?;
    let duration = parse_capture_duration(duration_secs)?;
    validate_sample_interval(sample_interval_us)?;

    let options = CaptureOptions::new(mode, native, blocking, opcodes);
    let config = CaptureConfig::new(sample_interval_us, options);

    // Fail fast on attachment/config errors so `profile_process` has the same
    // validation timing as `Profiler(...)` instead of deferring to `wait()`.
    let _ = options
        .sampler_builder()
        .attach(pid)
        .map_err(sampler_err_to_py)?;

    let shared = Arc::new((Mutex::new(JobData::default()), Condvar::new()));
    let shared_thread = Arc::clone(&shared);
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_thread = Arc::clone(&cancel);
    let output_path_thread = output_path.clone();
    let (snapshot_tx, snapshot_rx) = std::sync::mpsc::sync_channel::<SnapshotRequest>(1);

    let handle = std::thread::Builder::new()
        .name(format!("chronon-profile-process-{pid}"))
        .spawn(move || {
            struct NotifyOnDrop {
                shared: Arc<(Mutex<JobData>, Condvar)>,
                cancel: Arc<AtomicBool>,
            }
            impl Drop for NotifyOnDrop {
                fn drop(&mut self) {
                    let (lock, cvar) = &*self.shared;
                    if let Ok(mut data) = lock.lock() {
                        if matches!(data.state, JobState::Pending | JobState::Running) {
                            data.state = if self.cancel.load(Ordering::Relaxed) {
                                JobState::Cancelled
                            } else {
                                JobState::Failed
                            };
                            if data.error.is_none() {
                                data.error = Some(SamplingError::Other(
                                    "profile thread panicked".to_string(),
                                ));
                            }
                            cvar.notify_all();
                        }
                    }
                }
            }

            let _guard = NotifyOnDrop {
                shared: Arc::clone(&shared_thread),
                cancel: Arc::clone(&cancel_thread),
            };

            {
                let (lock, cvar) = &*shared_thread;
                if let Ok(mut data) = lock.lock() {
                    data.state = JobState::Running;
                    cvar.notify_all();
                }
            }
            let start = Instant::now();
            let result = sample_until_file(
                pid,
                &output_path_thread,
                config,
                &cancel_thread,
                Some(duration),
                snapshot_rx,
            );
            let elapsed = start.elapsed().as_secs_f64();

            let (lock, cvar) = &*shared_thread;
            if let Ok(mut data) = lock.lock() {
                match result {
                    Ok(sample_count) => {
                        let run_result = ProfileRunResult {
                            pid,
                            output_path: output_path_thread,
                            sample_count,
                            duration_secs: elapsed,
                        };
                        if cancel_thread.load(Ordering::Relaxed) {
                            data.state = JobState::Cancelled;
                        } else {
                            data.state = JobState::Done;
                        }
                        data.result = Some(run_result);
                    }
                    Err(err) => {
                        data.state = if cancel_thread.load(Ordering::Relaxed) {
                            JobState::Cancelled
                        } else {
                            JobState::Failed
                        };
                        data.error = Some(err);
                    }
                }
                cvar.notify_all();
            }
        })
        .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;

    Ok(ProfileProcessJob {
        pid,
        output_path,
        shared,
        cancel,
        handle: Some(handle),
        snapshot_tx,
        snapshot_seq: std::sync::atomic::AtomicU32::new(1),
    })
}

#[pyfunction]
#[pyo3(signature = (pid, sample_interval_us=1000, mode=SamplingMode::All, native=false, blocking=false, opcodes=false, duration_secs=None))]
/// Stream live samples from a process as `SampleRecord` values.
///
/// Args:
///     pid: Process ID to attach to.
///     sample_interval_us: Sampling interval in microseconds.
///     mode: Sampling mode (`All`, `CpuOnly`, `GilOnly`, or `Exception`).
///     native: Enable native (C/C++/Rust) stack unwinding.
///     blocking: Enable blocking mode for atomic sampling.
///     opcodes: Record Python bytecode opcodes when available.
///     duration_secs: Optional capture duration. If omitted, the stream runs
///         until closed or until the target exits.
///
/// Returns:
///     A `ProcessRecordStream` iterator/context manager.
pub fn stream_process(
    pid: i32,
    sample_interval_us: u64,
    mode: SamplingMode,
    native: bool,
    blocking: bool,
    opcodes: bool,
    duration_secs: Option<f64>,
) -> PyResult<ProcessRecordStream> {
    validate_pid(pid)?;
    validate_sample_interval(sample_interval_us)?;
    let duration = parse_optional_duration(duration_secs, parse_capture_duration)?;

    let config = CaptureConfig::new(
        sample_interval_us,
        CaptureOptions::new(mode, native, blocking, opcodes),
    );
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_thread = Arc::clone(&cancel);
    let (tx, rx) = std::sync::mpsc::sync_channel(STREAM_CHANNEL_CAPACITY);

    let handle = std::thread::Builder::new()
        .name(format!("chronon-stream-process-{pid}"))
        .spawn(move || {
            sample_until_stream(pid, config, cancel_thread.as_ref(), &tx, duration);
        })
        .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;

    Ok(ProcessRecordStream {
        cancel,
        receiver: Some(rx),
        handle: Some(handle),
    })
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
    check_maps_permission(pid)?;
    Ok(chronon::is_python_process(pid))
}

/// Check if `/proc/{pid}/maps` is readable, raising `PermissionError` on
/// EPERM / EACCES so that callers get a clear diagnostic instead of a
/// silent `False` from `is_python_process`.
#[cfg(target_os = "linux")]
fn check_maps_permission(pid: i32) -> PyResult<()> {
    use pyo3::exceptions::PyPermissionError;
    use std::io::ErrorKind;

    match std::fs::File::open(format!("/proc/{pid}/maps")) {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == ErrorKind::PermissionDenied => Err(PyPermissionError::new_err(
            "Permission denied - cannot read process memory map. \
             Try running with elevated privileges or check /proc/sys/kernel/yama/ptrace_scope",
        )),
        // Any other error (process not found, etc.) — let the downstream
        // `is_python_process` handle it and return False.
        Err(_) => Ok(()),
    }
}

#[cfg(not(target_os = "linux"))]
fn check_maps_permission(_pid: i32) -> PyResult<()> {
    Ok(())
}
