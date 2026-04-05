use crate::error::{classify_sampler_err, SamplerErrorKind};
use crate::thread_flags::{py_bool, ThreadFlags};
use pyo3::exceptions::{PyPermissionError, PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::OnceLock;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

/// Error type for background profiling operations that preserves
/// permission-denied semantics across thread boundaries.
#[derive(Debug, Clone)]
pub(crate) enum SamplingError {
    PermissionDenied(String),
    NotPython(String),
    Other(String),
}

impl SamplingError {
    pub(crate) fn from_api(err: chronon::api::Error) -> Self {
        let (kind, message) = classify_sampler_err(&err);
        match kind {
            SamplerErrorKind::PermissionDenied => SamplingError::PermissionDenied(message),
            SamplerErrorKind::NotPython => SamplingError::NotPython(message),
            SamplerErrorKind::Runtime => SamplingError::Other(message),
        }
    }

    pub(crate) fn into_pyerr(self) -> PyErr {
        match self {
            SamplingError::PermissionDenied(msg) => PyPermissionError::new_err(msg),
            SamplingError::NotPython(msg) => PyValueError::new_err(msg),
            SamplingError::Other(msg) => PyRuntimeError::new_err(msg),
        }
    }
}

impl fmt::Display for SamplingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SamplingError::PermissionDenied(msg)
            | SamplingError::NotPython(msg)
            | SamplingError::Other(msg) => f.write_str(msg),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::SamplingError;

    #[test]
    fn from_api_preserves_not_python_as_distinct_variant() {
        let err = SamplingError::from_api(chronon::api::Error::NotPython);

        match err {
            SamplingError::NotPython(message) => {
                assert!(message.contains("not a Python interpreter"));
            }
            other => panic!("expected NotPython, got {other:?}"),
        }
    }
}

/// A request to write a point-in-time snapshot of the profile data.
pub(crate) struct SnapshotRequest {
    pub(crate) path: PathBuf,
    pub(crate) response: SyncSender<Result<(), String>>,
}

/// Sampling mode enumeration.
#[pyclass(module = "chronon.types", eq, eq_int)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SamplingMode {
    /// Sample all threads (wall-clock profiling).
    All = 0,
    /// Only sample threads currently on CPU.
    CpuOnly = 1,
    /// Only sample the thread holding the GIL.
    GilOnly = 2,
    /// Only sample threads with active exceptions.
    Exception = 3,
}

impl From<SamplingMode> for chronon::SamplingMode {
    fn from(mode: SamplingMode) -> Self {
        match mode {
            SamplingMode::All => chronon::SamplingMode::All,
            SamplingMode::CpuOnly => chronon::SamplingMode::CpuOnly,
            SamplingMode::GilOnly => chronon::SamplingMode::GilOnly,
            SamplingMode::Exception => chronon::SamplingMode::Exception,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct CaptureOptions {
    pub(super) mode: SamplingMode,
    pub(super) native: bool,
    pub(super) blocking: bool,
    pub(super) opcodes: bool,
}

impl CaptureOptions {
    pub(super) fn new(mode: SamplingMode, native: bool, blocking: bool, opcodes: bool) -> Self {
        Self {
            mode,
            native,
            blocking,
            opcodes,
        }
    }

    pub(super) fn sampler_builder(self) -> chronon::SamplerBuilder {
        let mut builder = chronon::Sampler::builder().mode(self.mode.into());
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
}

#[derive(Clone, Copy)]
pub(super) struct CaptureConfig {
    pub(super) sample_interval_us: u64,
    pub(super) options: CaptureOptions,
}

impl CaptureConfig {
    pub(super) fn new(sample_interval_us: u64, options: CaptureOptions) -> Self {
        Self {
            sample_interval_us,
            options,
        }
    }
}

#[pyclass(module = "chronon.types", frozen, eq, hash)]
#[derive(Clone, PartialEq, Eq, Hash)]
/// A frame from a live in-memory sample.
pub struct FrameSnapshot {
    pub(super) function: Arc<str>,
    pub(super) file: Arc<str>,
    #[pyo3(get)]
    pub line: i32,
    #[pyo3(get)]
    pub is_native: bool,
}

#[pyclass(module = "chronon.types", frozen, eq, hash)]
#[derive(Clone, PartialEq, Eq, Hash)]
/// A thread snapshot returned by live sampling.
pub struct ThreadSnapshot {
    #[pyo3(get)]
    pub id: u64,
    pub(super) flags: ThreadFlags,
    #[pyo3(get)]
    pub frames: Vec<FrameSnapshot>,
}

#[pymethods]
impl FrameSnapshot {
    #[getter]
    fn function(&self) -> &str {
        self.function.as_ref()
    }

    #[getter]
    fn file(&self) -> &str {
        self.file.as_ref()
    }

    fn __repr__(&self) -> String {
        format!(
            "FrameSnapshot(function='{}', file='{}', line={}, is_native={})",
            self.function,
            self.file,
            self.line,
            py_bool(self.is_native)
        )
    }

    fn __str__(&self) -> String {
        format!("{} ({}:{})", self.function, self.file, self.line)
    }
}

/// Generates `#[pymethods]` flag-getter properties for any `#[pyclass]` that
/// stores a `flags: ThreadFlags` field.  Keeps the accessors in one place so
/// `ThreadSnapshot` (profiler) and `Sample` (reader) stay in sync.
///
/// Requires the `multiple-pymethods` pyo3 feature.
macro_rules! impl_thread_flag_getters {
    ($ty:ty) => {
        #[pymethods]
        impl $ty {
            #[getter]
            fn has_gil(&self) -> bool {
                self.flags.has_gil
            }

            #[getter]
            fn on_cpu(&self) -> bool {
                self.flags.on_cpu
            }

            #[getter]
            fn cpu_unknown(&self) -> bool {
                self.flags.cpu_unknown
            }

            #[getter]
            fn gil_requested(&self) -> bool {
                self.flags.gil_requested
            }

            #[getter]
            fn has_exception(&self) -> bool {
                self.flags.has_exception
            }

            #[getter]
            fn in_gc(&self) -> bool {
                self.flags.in_gc
            }
        }
    };
}

pub(crate) use impl_thread_flag_getters;

impl_thread_flag_getters!(ThreadSnapshot);

#[pymethods]
impl ThreadSnapshot {
    fn __repr__(&self) -> String {
        format!(
            "ThreadSnapshot(id={}, frames={}, {})",
            self.id,
            self.frames.len(),
            self.flags.repr_fields()
        )
    }
}

#[pyclass(module = "chronon.types", eq, eq_int)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobState {
    Pending = 0,
    Running = 1,
    Done = 2,
    Failed = 3,
    Cancelled = 4,
}

impl JobState {
    pub(crate) fn is_terminal(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Cancelled)
    }
}

#[pyclass(module = "chronon.types", frozen, eq)]
#[derive(Clone, PartialEq)]
/// Result metadata for a completed background profiling job.
pub struct ProfileRunResult {
    #[pyo3(get)]
    pub pid: i32,
    #[pyo3(get)]
    pub output_path: PathBuf,
    #[pyo3(get)]
    pub sample_count: u64,
    #[pyo3(get)]
    pub duration_secs: f64,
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

#[derive(Clone)]
pub(super) struct JobData {
    pub(super) state: JobState,
    pub(super) result: Option<ProfileRunResult>,
    pub(super) error: Option<SamplingError>,
}

impl Default for JobData {
    fn default() -> Self {
        Self {
            state: JobState::Pending,
            result: None,
            error: None,
        }
    }
}

#[pyclass(module = "chronon.types", unsendable)]
/// Handle for a background profiling job writing to a file.
pub struct ProfileProcessJob {
    pub(super) pid: i32,
    pub(super) output_path: PathBuf,
    pub(super) shared: Arc<(Mutex<JobData>, Condvar)>,
    pub(super) cancel: Arc<AtomicBool>,
    pub(super) handle: Option<JoinHandle<()>>,
    pub(super) snapshot_tx: SyncSender<SnapshotRequest>,
    pub(super) snapshot_seq: AtomicU32,
}

static JOIN_REAPER: OnceLock<Option<Sender<JoinHandle<()>>>> = OnceLock::new();

fn join_reaper_sender() -> Option<Sender<JoinHandle<()>>> {
    JOIN_REAPER
        .get_or_init(|| {
            let (tx, rx) = mpsc::channel::<JoinHandle<()>>();
            let spawn = std::thread::Builder::new()
                .name("chronon-join-reaper".to_string())
                .spawn(move || {
                    while let Ok(handle) = rx.recv() {
                        let _ = handle.join();
                    }
                });
            match spawn {
                Ok(_) => Some(tx),
                Err(_) => None,
            }
        })
        .clone()
}

pub(crate) fn reap_join_handle(handle: JoinHandle<()>) {
    if let Some(tx) = join_reaper_sender() {
        match tx.send(handle) {
            Ok(()) => return,
            Err(err) => {
                // Fallback to detached behavior if the reaper channel closed.
                drop(err.0);
                return;
            }
        }
    }
    // Fallback to detached behavior if the reaper is unavailable.
    drop(handle);
}

impl Drop for ProfileProcessJob {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        // Never block Python object destruction on a background profiler thread.
        // `wait()` performs a synchronous joined shutdown when callers need completion.
        if let Some(handle) = self.handle.take() {
            reap_join_handle(handle);
        }
    }
}

#[pyclass(module = "chronon.types", frozen, eq, hash)]
#[derive(Clone, PartialEq, Eq, Hash)]
/// One streamed sample containing per-thread snapshots.
pub struct SampleRecord {
    #[pyo3(get)]
    pub timestamp_us: u64,
    #[pyo3(get)]
    pub threads: Vec<ThreadSnapshot>,
}

#[pymethods]
impl SampleRecord {
    fn __repr__(&self) -> String {
        format!(
            "SampleRecord(timestamp_us={}, threads={})",
            self.timestamp_us,
            self.threads.len()
        )
    }
}

#[pyclass(module = "chronon.types", unsendable)]
/// Iterator/context manager that yields live `SampleRecord` values.
pub struct ProcessRecordStream {
    pub(super) cancel: Arc<AtomicBool>,
    pub(super) receiver: Option<Receiver<Result<SampleRecord, SamplingError>>>,
    pub(super) handle: Option<JoinHandle<()>>,
}
