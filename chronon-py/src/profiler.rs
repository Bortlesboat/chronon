//! Python bindings for profiling API.

use nix::sys::signal::kill;
use nix::unistd::Pid;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chronon_formats::collectors::binary_format::{
    FramePosition, ProfileWriter, StatusFlags, WriteOptions,
};

use crate::error::sampler_err_to_py;

/// Sampling mode enumeration.
#[pyclass(eq, eq_int)]
#[derive(Clone, Copy, PartialEq, Eq)]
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

/// Optional settings for [`profile_pid`].
#[pyclass]
#[derive(Clone)]
pub struct ProfilePidOptions {
    #[pyo3(get, set)]
    pub duration_secs: f64,
    #[pyo3(get, set)]
    pub sample_interval_us: u64,
    #[pyo3(get, set)]
    pub mode: SamplingMode,
    #[pyo3(get, set)]
    pub native: bool,
    #[pyo3(get, set)]
    pub blocking: bool,
    #[pyo3(get, set)]
    pub opcodes: bool,
}

impl Default for ProfilePidOptions {
    fn default() -> Self {
        Self {
            duration_secs: 5.0,
            sample_interval_us: 1_000,
            mode: SamplingMode::All,
            native: false,
            blocking: false,
            opcodes: false,
        }
    }
}

#[pymethods]
impl ProfilePidOptions {
    #[new]
    #[pyo3(signature = (duration_secs=5.0, sample_interval_us=1000, mode=SamplingMode::All, native=false, blocking=false, opcodes=false))]
    fn new(
        duration_secs: f64,
        sample_interval_us: u64,
        mode: SamplingMode,
        native: bool,
        blocking: bool,
        opcodes: bool,
    ) -> Self {
        Self {
            duration_secs,
            sample_interval_us,
            mode,
            native,
            blocking,
            opcodes,
        }
    }
}

#[inline]
fn status_flags(status: chronon::ApiThreadStatus) -> StatusFlags {
    let mut flags = StatusFlags::empty();
    if status.has_gil() {
        flags |= StatusFlags::HAS_GIL;
    }
    if status.is_on_cpu() {
        flags |= StatusFlags::ON_CPU;
    }
    if status.is_unknown() {
        flags |= StatusFlags::UNKNOWN;
    }
    if status.gil_requested() {
        flags |= StatusFlags::GIL_REQUESTED;
    }
    if status.has_exception() {
        flags |= StatusFlags::HAS_EXCEPTION;
    }
    if status.in_gc() {
        flags |= StatusFlags::IN_GC;
    }
    flags
}

/// Live profiler that wraps `chronon::Sampler`.
///
/// Attach to a running Python process and sample its stack traces.
///
/// Note: This class is not thread-safe and cannot be shared between threads.
#[pyclass(unsendable)]
pub struct Profiler {
    sampler: chronon::Sampler,
}

#[pymethods]
impl Profiler {
    /// Attach to a running Python process.
    ///
    /// Args:
    ///     pid: Process ID to attach to.
    ///     native: Enable native (C/C++/Rust) stack unwinding.
    ///     mode: Sampling mode (All, `CpuOnly`, or `GilOnly`).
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
        let mut builder = chronon::Sampler::builder().mode(mode.into());

        if native {
            builder = builder.native();
        }
        if blocking {
            builder = builder.blocking();
        }

        let sampler = builder.attach(pid).map_err(sampler_err_to_py)?;
        Ok(Self { sampler })
    }

    /// Take a single sample, returning stack trace as list of dicts.
    ///
    /// Returns:
    ///     List of thread dictionaries, each containing:
    ///     - id: Thread ID
    ///     - `has_gil`: Whether thread holds the GIL
    ///     - `on_cpu`: Whether thread is on CPU
    ///     - `cpu_unknown`: Whether CPU state could not be determined
    ///     - `gil_requested`: Whether thread is waiting to acquire the GIL
    ///     - `has_exception`: Whether thread has an active exception
    ///     - `in_gc`: Whether the interpreter is in garbage collection
    ///     - frames: List of frame dictionaries
    fn sample(&mut self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let trace = self.sampler.sample().map_err(sampler_err_to_py)?;

        let result = PyList::empty(py);
        for thread in trace.threads() {
            let thread_dict = PyDict::new(py);
            thread_dict.set_item("id", thread.id())?;
            thread_dict.set_item("has_gil", thread.status().has_gil())?;
            thread_dict.set_item("on_cpu", thread.status().is_on_cpu())?;
            thread_dict.set_item("cpu_unknown", thread.status().is_unknown())?;
            thread_dict.set_item("gil_requested", thread.status().gil_requested())?;
            thread_dict.set_item("has_exception", thread.status().has_exception())?;
            thread_dict.set_item("in_gc", thread.status().in_gc())?;

            let frames = PyList::empty(py);
            for frame in thread.frames() {
                let frame_dict = PyDict::new(py);
                frame_dict.set_item("function", frame.func_name())?;
                frame_dict.set_item("file", frame.file_name())?;
                frame_dict.set_item("line", frame.line())?;
                frame_dict.set_item("is_native", frame.is_native())?;
                frames.append(frame_dict)?;
            }
            thread_dict.set_item("frames", frames)?;
            result.append(thread_dict)?;
        }

        Ok(result.into())
    }

    /// Get the Python version of the attached process.
    ///
    /// Returns:
    ///     Tuple of (major, minor, micro) version numbers.
    fn python_version(&self) -> (u8, u8, u8) {
        self.sampler.python_version()
    }
}

/// Profile a PID for a duration and write to binary file.
///
/// This function attaches to a running Python process, samples its stack
/// traces at the specified interval, and writes the results to a binary
/// profile file.
///
/// Args:
///     pid: Process ID to profile.
///     `output_path`: Path to write the binary profile file.
///     `duration_secs`: How long to profile in seconds (default: 5.0).
///     `sample_interval_us`: Sample interval in microseconds (default: 1000).
///     mode: Sampling mode (default: SamplingMode.All).
///     native: Enable native stack unwinding (default: False).
///     blocking: Enable blocking mode (default: False).
///
/// Returns:
///     Number of samples collected.
///
/// Raises:
///     `PermissionError`: If permission is denied.
///     `ValueError`: If target is not a Python process.
///     `RuntimeError`: If profiling fails.
///     `IOError`: If writing the profile fails.
#[pyfunction]
#[pyo3(signature = (pid, output_path, options=None))]
pub fn profile_pid(
    pid: i32,
    output_path: PathBuf,
    options: Option<ProfilePidOptions>,
) -> PyResult<u32> {
    let options = options.unwrap_or_default();
    let mut builder = chronon::Sampler::builder().mode(options.mode.into());
    if options.native {
        builder = builder.native();
    }
    if options.blocking {
        builder = builder.blocking();
    }
    if options.opcodes {
        builder = builder.opcodes();
    }

    if !options.duration_secs.is_finite() || options.duration_secs <= 0.0 {
        return Err(pyo3::exceptions::PyValueError::new_err(
            "duration_secs must be a finite positive number",
        ));
    }

    let mut sampler = builder.attach(pid).map_err(sampler_err_to_py)?;

    let mut writer = ProfileWriter::create(output_path, WriteOptions::no_compression())
        .map_err(|e| pyo3::exceptions::PyIOError::new_err(e.to_string()))?;

    let micros = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))?
        .as_micros();
    let start_time = u64::try_from(micros).unwrap_or(u64::MAX);
    writer.set_start_timestamp(start_time);
    writer.set_sample_interval(options.sample_interval_us);

    let (major, minor, micro) = sampler.python_version();
    writer.set_python_version(major, minor, micro);

    let duration = Duration::from_secs_f64(options.duration_secs);
    let interval = Duration::from_micros(options.sample_interval_us);

    let start = Instant::now();
    let mut sample_count = 0u32;
    let mut timestamp = start_time;
    let mut consecutive_failures = 0u32;

    // Note: We don't release the GIL here because Sampler uses Rc<str> internally.
    // For long-running profiles, consider using a subprocess-based approach.
    while start.elapsed() < duration {
        if kill(Pid::from_raw(pid), None).is_err() {
            break;
        }

        if let Ok(trace) = sampler.sample() {
            consecutive_failures = 0;
            for thread in trace.threads() {
                let status = status_flags(thread.status());

                if options.opcodes {
                    let frames: Vec<(&str, &str, FramePosition)> = thread
                        .frames()
                        .iter()
                        .map(|f| {
                            (
                                f.file_name(),
                                f.func_name(),
                                FramePosition {
                                    lineno: f.line().unwrap_or(-1),
                                    end_lineno: f.end_line().unwrap_or(-1),
                                    column: f.column().unwrap_or(-1),
                                    end_column: f.end_column().unwrap_or(-1),
                                    opcode: f.opcode(),
                                },
                            )
                        })
                        .collect();

                    writer.write_sample_with_positions(thread.id(), 0, timestamp, status, &frames);
                } else {
                    let frames: Vec<(&str, &str, i32)> = thread
                        .frames()
                        .iter()
                        .map(|f| (f.file_name(), f.func_name(), f.line().unwrap_or(-1)))
                        .collect();

                    writer.write_sample(thread.id(), 0, timestamp, status, &frames);
                }
                sample_count += 1;
            }
        } else {
            consecutive_failures += 1;
            // If we fail 10 times in a row, process likely exited
            if consecutive_failures >= 10 {
                break;
            }
        }

        timestamp += options.sample_interval_us;
        std::thread::sleep(interval);
    }

    writer
        .finish()
        .map_err(|e| pyo3::exceptions::PyIOError::new_err(e.to_string()))?;

    Ok(sample_count)
}

/// Check if a process is a Python process.
///
/// Args:
///     pid: Process ID to check.
///
/// Returns:
///     True if the process is a Python process, False otherwise.
#[pyfunction]
pub fn is_python_process(pid: i32) -> bool {
    chronon::is_python_process(pid)
}
