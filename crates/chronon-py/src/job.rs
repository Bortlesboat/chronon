//! Background file capture jobs and snapshot requests.

#![allow(
    clippy::clone_on_copy,
    reason = "PyO3 generates Clone-based extraction for Copy enums in this module."
)]

use crate::capture::{
    parse_capture_duration, parse_wait_timeout, validate_pid, CaptureConfig, SamplingMode,
};
use crate::error::{SamplingError, SnapshotError};
use crate::loops::{AttachedSampler, SnapshotRequest};
use crate::worker::BackgroundWorker;
use pyo3::exceptions::{PyRuntimeError, PyTimeoutError};
use pyo3::prelude::*;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

#[pyclass(module = "chronon.types", eq, eq_int, from_py_object)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// State of a background profiling job.
pub(crate) enum JobState {
    /// The worker has not finished attaching.
    Pending = 0,
    /// The worker is sampling the target.
    Running = 1,
    /// Sampling completed and the final profile was written.
    Done = 2,
    /// The worker returned an error.
    Failed = 3,
    /// The caller requested cancellation.
    Cancelled = 4,
}

impl JobState {
    fn is_terminal(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Cancelled)
    }
}

#[pyclass(module = "chronon.types", frozen, eq, from_py_object)]
#[derive(Clone, PartialEq)]
/// Result metadata for a completed background profiling job.
pub(crate) struct ProfileRunResult {
    #[pyo3(get)]
    pid: i32,
    #[pyo3(get)]
    output_path: PathBuf,
    #[pyo3(get)]
    sample_count: u64,
    #[pyo3(get)]
    duration_secs: f64,
}

#[pymethods]
impl ProfileRunResult {
    fn __repr__(&self) -> String {
        format!(
            "ProfileRunResult(pid={}, output_path='{}', sample_count={}, duration_secs={:.6})",
            self.pid,
            self.output_path.display(),
            self.sample_count,
            self.duration_secs
        )
    }
}

#[derive(Clone, Default)]
/// Internal state plus any terminal result or error.
enum JobData {
    #[default]
    Pending,
    Running,
    Done(ProfileRunResult),
    Failed(SamplingError),
    Cancelled(Option<ProfileRunResult>),
}

impl JobData {
    fn state(&self) -> JobState {
        match self {
            Self::Pending => JobState::Pending,
            Self::Running => JobState::Running,
            Self::Done(_) => JobState::Done,
            Self::Failed(_) => JobState::Failed,
            Self::Cancelled(_) => JobState::Cancelled,
        }
    }

    fn is_terminal(&self) -> bool {
        self.state().is_terminal()
    }
}

#[derive(Default)]
/// Job state shared by Python callers and the sampling worker.
struct JobShared {
    data: Mutex<JobData>,
    changed: Condvar,
}

impl JobShared {
    fn data(&self) -> MutexGuard<'_, JobData> {
        self.data.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn update(&self, update: impl FnOnce(&mut JobData)) {
        let mut data = self.data();
        update(&mut data);
        self.changed.notify_all();
    }

    fn state(&self) -> JobState {
        self.data().state()
    }

    fn wait_terminal(&self, timeout: Option<Duration>) -> PyResult<JobData> {
        let deadline = timeout.map(|duration| Instant::now() + duration);
        let mut data = self.data();

        loop {
            if data.is_terminal() {
                return Ok(data.clone());
            }

            match deadline {
                Some(deadline) => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(PyTimeoutError::new_err("profile job wait timed out"));
                    }
                    let remaining = deadline.saturating_duration_since(now);
                    let (next, wait) = self
                        .changed
                        .wait_timeout(data, remaining)
                        .unwrap_or_else(PoisonError::into_inner);
                    data = next;
                    if wait.timed_out() && !data.is_terminal() {
                        return Err(PyTimeoutError::new_err("profile job wait timed out"));
                    }
                }
                None => {
                    data = self
                        .changed
                        .wait(data)
                        .unwrap_or_else(PoisonError::into_inner);
                }
            }
        }
    }

    fn finish(&self, cancelled: bool, outcome: Result<ProfileRunResult, SamplingError>) {
        self.update(|data| {
            if data.is_terminal() {
                return;
            }
            *data = match (cancelled, outcome) {
                (true, Ok(result)) => JobData::Cancelled(Some(result)),
                (true, Err(_)) => JobData::Cancelled(None),
                (false, Ok(result)) => JobData::Done(result),
                (false, Err(error)) => JobData::Failed(error),
            };
        });
    }
}

/// Moves the job to a terminal state even if the worker unwinds.
struct JobCompletionGuard {
    shared: Arc<JobShared>,
    cancel: Arc<AtomicBool>,
    armed: bool,
}

impl JobCompletionGuard {
    fn new(shared: Arc<JobShared>, cancel: Arc<AtomicBool>) -> Self {
        Self {
            shared,
            cancel,
            armed: true,
        }
    }

    fn finish(mut self, outcome: Result<ProfileRunResult, SamplingError>) {
        let cancelled = self.cancel.load(Ordering::Relaxed);
        self.shared.finish(cancelled, outcome);
        self.armed = false;
    }
}

impl Drop for JobCompletionGuard {
    fn drop(&mut self) {
        if self.armed {
            let cancelled = self.cancel.load(Ordering::Relaxed);
            self.shared
                .finish(cancelled, Err(SamplingError::WorkerPanicked));
        }
    }
}

#[pyclass(module = "chronon.types", weakref)]
/// Handle for a background profiling job writing to a file.
pub(crate) struct ProfileProcessJob {
    worker: BackgroundWorker,
    pid: i32,
    output_path: PathBuf,
    shared: Arc<JobShared>,
    snapshot_tx: SyncSender<SnapshotRequest>,
    snapshot_seq: AtomicU32,
}

#[pymethods]
impl ProfileProcessJob {
    #[getter]
    fn pid(&self) -> i32 {
        self.pid
    }

    #[getter]
    fn output_path(&self) -> PathBuf {
        self.output_path.clone()
    }

    #[getter]
    fn done(&self) -> PyResult<bool> {
        self.worker.check_process()?;
        Ok(self.shared.state().is_terminal())
    }

    /// Return the current job state without blocking.
    fn poll(&self) -> PyResult<JobState> {
        self.worker.check_process()?;
        Ok(self.shared.state())
    }

    /// Request cooperative cancellation of the background profiling job.
    fn cancel(&self) -> PyResult<()> {
        self.worker.check_process()?;
        self.worker.cancel();
        Ok(())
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
        self.worker.check_process()?;
        if self.shared.state().is_terminal() {
            return Err(PyRuntimeError::new_err(
                "cannot snapshot: profiling job is no longer running",
            ));
        }

        let path = if let Some(output) = output {
            output
        } else {
            let seq = self
                .snapshot_seq
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |seq| {
                    seq.checked_add(1)
                })
                .map_err(|_| PyRuntimeError::new_err("snapshot sequence exhausted"))?;
            let name = chronon_formats::output::snapshot_filename(
                &self.output_path.to_string_lossy(),
                seq,
            );
            PathBuf::from(name)
        };

        let (response, response_rx) = mpsc::sync_channel::<Result<(), SnapshotError>>(1);
        let request = SnapshotRequest::new(path.clone(), response);

        self.snapshot_tx
            .send(request)
            .map_err(|_| PyRuntimeError::new_err("cannot snapshot: profiling thread has exited"))?;

        py.detach(move || response_rx.recv())
            .map_err(|_| SnapshotError::WorkerExited)
            .and_then(|result| result)?;
        Ok(path)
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
    #[pyo3(signature = (timeout=None))]
    fn wait(&mut self, py: Python<'_>, timeout: Option<f64>) -> PyResult<ProfileRunResult> {
        self.worker.check_process()?;
        let timeout = parse_wait_timeout(timeout)?;
        let shared = Arc::clone(&self.shared);
        let data = py.detach(move || shared.wait_terminal(timeout))?;

        self.worker.join(py, "profile thread panicked")?;

        match data {
            JobData::Done(result) | JobData::Cancelled(Some(result)) => Ok(result),
            JobData::Cancelled(None) => Err(PyRuntimeError::new_err("profile job cancelled")),
            JobData::Failed(error) => Err(error.into()),
            JobData::Pending | JobData::Running => {
                Err(PyRuntimeError::new_err("unexpected profile job state"))
            }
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

#[pyfunction]
#[pyo3(signature = (pid, output_path, duration_secs=5.0, sample_interval_us=1000, mode=SamplingMode::All, native=false, blocking=false, opcodes=false, compression=true, subinterpreters=false))]
#[allow(clippy::too_many_arguments)]
/// Start background profiling and write the captured profile to `output_path`.
///
/// Args:
///     pid: Process ID to attach to.
///     output_path: Destination path for the final profile.
///     duration_secs: Optional maximum profiling duration. Defaults to five
///         seconds; pass `None` to continue until cancelled or the target exits.
///     sample_interval_us: Sampling interval in microseconds.
///     mode: Sampling mode (`All`, `CpuOnly`, `GilOnly`, or `Exception`).
///     subinterpreters: Include interpreters other than the main interpreter.
///     native: Enable native (C/C++/Rust) stack unwinding.
///     blocking: Enable blocking mode for atomic sampling.
///     opcodes: Record Python bytecode opcodes when available.
///     compression: Compress binary sample data with zstd.
///
/// Returns:
///     A `ProfileProcessJob` handle that can be polled, cancelled, snapshotted,
///     or waited to completion.
pub(crate) fn profile_process(
    pid: i32,
    output_path: PathBuf,
    duration_secs: Option<f64>,
    sample_interval_us: u64,
    mode: SamplingMode,
    native: bool,
    blocking: bool,
    opcodes: bool,
    compression: bool,
    subinterpreters: bool,
) -> PyResult<ProfileProcessJob> {
    validate_pid(pid)?;
    let duration = parse_capture_duration(duration_secs)?;
    let config = CaptureConfig::new(
        sample_interval_us,
        chronon::SamplingOptions {
            subinterpreters,
            mode: mode.into(),
            native,
            blocking,
            opcodes,
        },
    )?;

    let shared = Arc::new(JobShared::default());
    let shared_thread = Arc::clone(&shared);
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_thread = Arc::clone(&cancel);
    let output_path_thread = output_path.clone();
    let (snapshot_tx, snapshot_rx) = mpsc::sync_channel::<SnapshotRequest>(1);
    let (startup_tx, startup_rx) = mpsc::sync_channel::<Result<(), SamplingError>>(0);

    let handle = std::thread::Builder::new()
        .name(format!("chronon-profile-process-{pid}"))
        .spawn(move || {
            let guard =
                JobCompletionGuard::new(Arc::clone(&shared_thread), Arc::clone(&cancel_thread));

            let sampler = match AttachedSampler::attach(pid, config) {
                Ok(sampler) => sampler,
                Err(error) => {
                    let _ = startup_tx.send(Err(error.clone()));
                    guard.finish(Err(error));
                    return;
                }
            };
            if startup_tx.send(Ok(())).is_err() {
                return;
            }

            shared_thread.update(|data| *data = JobData::Running);
            let start = Instant::now();
            let result = sampler.sample_until_file(
                &output_path_thread,
                compression,
                &cancel_thread,
                duration,
                snapshot_rx,
            );
            let elapsed = start.elapsed().as_secs_f64();

            guard.finish(result.map(|sample_count| ProfileRunResult {
                pid,
                output_path: output_path_thread,
                sample_count,
                duration_secs: elapsed,
            }));
        })
        .map_err(|error| PyRuntimeError::new_err(error.to_string()))?;

    // Do not return a job handle until attach has succeeded. Attach errors stay
    // synchronous Python exceptions instead of becoming later polling errors.
    let startup = startup_rx
        .recv()
        .unwrap_or_else(|_| Err(SamplingError::WorkerPanicked));
    if let Err(error) = startup {
        let _ = handle.join();
        return Err(error.into());
    }

    Ok(ProfileProcessJob {
        worker: BackgroundWorker::new(cancel, handle),
        pid,
        output_path,
        shared,
        snapshot_tx,
        snapshot_seq: AtomicU32::new(1),
    })
}

#[cfg(test)]
mod tests {
    use super::{JobCompletionGuard, JobShared, JobState, ProfileRunResult};
    use crate::error::SamplingError;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    fn profile_result() -> ProfileRunResult {
        ProfileRunResult {
            pid: 42,
            output_path: PathBuf::from("profile.chronon"),
            sample_count: 10,
            duration_secs: 1.0,
        }
    }

    #[test]
    fn job_completion_uses_cancellation_before_outcome() {
        let completed = JobShared::default();
        completed.finish(false, Ok(profile_result()));
        assert_eq!(completed.state(), JobState::Done);

        let failed = JobShared::default();
        failed.finish(false, Err(SamplingError::WorkerPanicked));
        assert_eq!(failed.state(), JobState::Failed);

        let cancelled = JobShared::default();
        cancelled.finish(true, Ok(profile_result()));
        assert_eq!(cancelled.state(), JobState::Cancelled);
    }

    #[test]
    fn unfinished_completion_guard_marks_job_terminal() {
        let shared = Arc::new(JobShared::default());
        let guard = JobCompletionGuard::new(Arc::clone(&shared), Arc::new(AtomicBool::new(false)));

        drop(guard);

        assert_eq!(shared.state(), JobState::Failed);
    }

    #[test]
    fn poisoned_job_lock_does_not_drop_terminal_transition() {
        let shared = JobShared::default();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            shared.update(|_| panic!("poison job state"));
        }));

        shared.finish(false, Ok(profile_result()));

        assert_eq!(shared.state(), JobState::Done);
    }
}
