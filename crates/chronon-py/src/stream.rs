//! Background live sampling as a Python iterator.

use crate::capture::{parse_capture_duration, validate_pid, CaptureConfig, SamplingMode};
use crate::convert::{snapshot_threads_from, StreamInterners, ThreadSnapshot};
use crate::error::SamplingError;
use crate::loops::sample_until_stream;
use crate::worker::BackgroundWorker;
use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex, PoisonError};

const STREAM_CHANNEL_CAPACITY: usize = 128;

#[pyclass(module = "chronon.types", frozen, eq, hash, from_py_object)]
#[derive(Clone, PartialEq, Eq, Hash)]
/// One streamed sample containing per-thread snapshots.
pub(crate) struct SampleRecord {
    /// Sample time in microseconds since the Unix epoch.
    #[pyo3(get)]
    timestamp_us: u64,
    #[pyo3(get)]
    threads: Vec<ThreadSnapshot>,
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

#[pyclass(module = "chronon.types")]
/// Iterator/context manager that yields live `SampleRecord` values.
pub(crate) struct ProcessRecordStream {
    worker: BackgroundWorker,
    receiver: Mutex<Option<Receiver<Result<SampleRecord, SamplingError>>>>,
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
        self.worker.check_process()?;
        let Some(receiver) = self
            .receiver
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        else {
            // Preserve iterator contract: exhausted iterators keep returning
            // StopIteration instead of switching to RuntimeError.
            return Ok(None);
        };

        // Release the GIL while blocking on recv() so other Python threads can run.
        let (receiver, result) = py.detach(move || {
            let result = receiver.recv();
            (receiver, result)
        });
        *self
            .receiver
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner) = Some(receiver);

        match result {
            Ok(Ok(record)) => Ok(Some(record)),
            Ok(Err(error)) => {
                self.receiver
                    .get_mut()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take();
                self.worker.join(py, "sampling thread panicked")?;
                Err(error.into())
            }
            Err(_) => {
                self.receiver
                    .get_mut()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take();
                self.worker.join(py, "sampling thread panicked")?;
                Ok(None)
            }
        }
    }

    /// Stop the stream and wait for the background sampling thread to exit.
    fn close(&mut self, py: Python<'_>) -> PyResult<()> {
        self.worker.check_process()?;
        self.close_receiver();
        self.worker.join(py, "sampling thread panicked")
    }

    fn __repr__(&self) -> String {
        let state = if self.worker.is_open() {
            "open"
        } else {
            "closed"
        };
        format!("ProcessRecordStream(state='{state}')")
    }
}

impl ProcessRecordStream {
    fn close_receiver(&mut self) {
        if !self.worker.is_creator_process() {
            return;
        }
        self.worker.cancel();
        // Drop the receiver first to unblock the sender.
        self.receiver
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }
}

impl Drop for ProcessRecordStream {
    fn drop(&mut self) {
        self.close_receiver();
    }
}

#[pyfunction]
#[pyo3(signature = (pid, sample_interval_us=1000, mode=SamplingMode::All, native=false, blocking=false, opcodes=false, duration_secs=None, subinterpreters=false))]
/// Stream live samples from a process as `SampleRecord` values.
///
/// Args:
///     pid: Process ID to attach to.
///     sample_interval_us: Sampling interval in microseconds.
///     mode: Sampling mode (`All`, `CpuOnly`, `GilOnly`, or `Exception`).
///     subinterpreters: Include interpreters other than the main interpreter.
///     native: Enable native (C/C++/Rust) stack unwinding.
///     blocking: Enable blocking mode for atomic sampling.
///     opcodes: Record Python bytecode opcodes when available.
///     duration_secs: Optional capture duration. If omitted, the stream runs
///         until closed or until the target exits.
///
/// Returns:
///     A `ProcessRecordStream` iterator/context manager.
#[allow(clippy::too_many_arguments)]
pub(crate) fn stream_process(
    pid: i32,
    sample_interval_us: u64,
    mode: SamplingMode,
    native: bool,
    blocking: bool,
    opcodes: bool,
    duration_secs: Option<f64>,
    subinterpreters: bool,
) -> PyResult<ProcessRecordStream> {
    validate_pid(pid)?;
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
    let duration = parse_capture_duration(duration_secs)?;
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_thread = Arc::clone(&cancel);
    let (sender, receiver) = std::sync::mpsc::sync_channel(STREAM_CHANNEL_CAPACITY);

    let handle = std::thread::Builder::new()
        .name(format!("chronon-stream-process-{pid}"))
        .spawn(move || {
            let mut interners = StreamInterners::with_capacity(256);
            // A closed receiver makes the callback stop sampling. A final
            // error send is best effort because the receiver can already be gone.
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
        worker: BackgroundWorker::new(cancel, handle),
        receiver: Mutex::new(Some(receiver)),
    })
}
