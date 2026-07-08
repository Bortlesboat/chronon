use crate::capture::{
    parse_capture_duration, validate_pid, CaptureConfig, CaptureOptions, SamplingMode,
};
use crate::convert::{snapshot_threads_from, StreamInterners, ThreadSnapshot};
use crate::error::SamplingError;
use crate::job::reap_join_handle;
use crate::loops::sample_until_stream;
use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::thread::JoinHandle;

const STREAM_CHANNEL_CAPACITY: usize = 128;

#[pyclass(module = "chronon.types", frozen, eq, hash, from_py_object)]
#[derive(Clone, PartialEq, Eq, Hash)]
/// One streamed sample containing per-thread snapshots.
pub struct SampleRecord {
    #[pyo3(get)]
    pub(crate) timestamp_us: u64,
    #[pyo3(get)]
    pub(crate) threads: Vec<ThreadSnapshot>,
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
    cancel: Arc<AtomicBool>,
    receiver: Option<Receiver<Result<SampleRecord, SamplingError>>>,
    handle: Option<JoinHandle<()>>,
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
    ) -> PyResult<()> {
        self.close(py)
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
            Ok(Err(error)) => {
                self.receiver.take();
                self.join_worker(py)?;
                Err(error.into_pyerr())
            }
            Err(_) => {
                self.receiver.take();
                self.join_worker(py)?;
                Ok(None)
            }
        }
    }

    /// Stop the stream and wait for the background sampling thread to exit.
    fn close(&mut self, py: Python<'_>) -> PyResult<()> {
        if let Some(handle) = self.close_without_join() {
            py.detach(move || handle.join())
                .map_err(|_| PyRuntimeError::new_err("sampling thread panicked"))?;
        }
        Ok(())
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
    fn join_worker(&mut self, py: Python<'_>) -> PyResult<()> {
        if let Some(handle) = self.handle.take() {
            py.detach(move || handle.join())
                .map_err(|_| PyRuntimeError::new_err("sampling thread panicked"))?;
        }
        Ok(())
    }

    fn close_without_join(&mut self) -> Option<JoinHandle<()>> {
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
    let config = CaptureConfig::new(
        sample_interval_us,
        CaptureOptions::new(mode, native, blocking, opcodes),
    )?;
    let duration = parse_capture_duration(duration_secs)?;
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_thread = Arc::clone(&cancel);
    let (sender, receiver) = std::sync::mpsc::sync_channel(STREAM_CHANNEL_CAPACITY);

    let handle = std::thread::Builder::new()
        .name(format!("chronon-stream-process-{pid}"))
        .spawn(move || {
            let mut interners = StreamInterners::with_capacity(256);
            let result = sample_until_stream(
                pid,
                config,
                cancel_thread.as_ref(),
                duration,
                |timestamp_us, trace_threads| {
                    let threads = snapshot_threads_from(trace_threads, &mut interners);
                    sender
                        .send(Ok(SampleRecord {
                            timestamp_us,
                            threads,
                        }))
                        .is_ok()
                },
            );
            if let Err(error) = result {
                let _ = sender.send(Err(error));
            }
        })
        .map_err(|error| PyRuntimeError::new_err(error.to_string()))?;

    Ok(ProcessRecordStream {
        cancel,
        receiver: Some(receiver),
        handle: Some(handle),
    })
}
