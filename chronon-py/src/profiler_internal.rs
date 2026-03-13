use crate::profiler_common::MAX_CONSECUTIVE_SAMPLE_FAILURES;
use crate::profiler_types::{
    CaptureConfig, FrameSnapshot, JobData, SampleRecord, SamplingMode, SnapshotRequest,
    ThreadSnapshot,
};
use crate::thread_flags::ThreadFlags;
use chronon_formats::collectors::binary_format::{
    FramePosition, ProfileWriter, StatusFlags, WriteOptions,
};
use nix::sys::signal::kill;
use nix::unistd::Pid;
use pyo3::exceptions::{PyRuntimeError, PyTimeoutError};
use pyo3::prelude::*;
use std::collections::HashMap;
use std::io::{Seek, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

// Re-export for internal use.
pub(super) use crate::profiler_types::SamplingError;

// Shared string table used by stream snapshots so repeated symbols
// across samples reuse the same allocation.
type SharedStrTable = HashMap<Arc<str>, Arc<str>>;

#[derive(Default)]
pub(crate) struct StreamInterners {
    files: SharedStrTable,
    functions: SharedStrTable,
}

impl StreamInterners {
    #[inline]
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        Self {
            files: SharedStrTable::with_capacity(capacity),
            functions: SharedStrTable::with_capacity(capacity),
        }
    }

    #[inline]
    fn intern_in(table: &mut SharedStrTable, value: &str) -> Arc<str> {
        if let Some(existing) = table.get(value) {
            return Arc::clone(existing);
        }
        // Store the same Arc as key and value so lookups are by &str while
        // returned handles are cheap Arc clones with shared backing memory.
        let interned: Arc<str> = Arc::from(value);
        table.insert(Arc::clone(&interned), Arc::clone(&interned));
        interned
    }

    #[inline]
    fn file(&mut self, value: &str) -> Arc<str> {
        Self::intern_in(&mut self.files, value)
    }

    #[inline]
    fn function(&mut self, value: &str) -> Arc<str> {
        Self::intern_in(&mut self.functions, value)
    }
}

#[inline]
pub(super) fn status_flags(status: chronon::ApiThreadStatus) -> StatusFlags {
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

#[inline]
pub(super) fn build_sampler_builder(
    mode: SamplingMode,
    native: bool,
    blocking: bool,
    opcodes: bool,
) -> chronon::SamplerBuilder {
    let mut builder = chronon::Sampler::builder().mode(mode.into());
    if native {
        builder = builder.native();
    }
    if blocking {
        builder = builder.blocking();
    }
    if opcodes {
        builder = builder.opcodes();
    }
    builder
}

#[inline]
pub(super) fn elapsed_timestamp_us(start_timestamp_us: u64, start: Instant) -> u64 {
    let elapsed = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);
    start_timestamp_us.saturating_add(elapsed)
}

#[inline]
pub(super) fn frame_position(frame: &chronon::Frame) -> FramePosition {
    FramePosition {
        lineno: frame.line().unwrap_or(-1),
        end_lineno: frame.end_line().unwrap_or(-1),
        column: frame.column().unwrap_or(-1),
        end_column: frame.end_column().unwrap_or(-1),
        opcode: frame.opcode(),
    }
}

pub(super) fn write_thread_sample<W: Write + Seek>(
    writer: &mut ProfileWriter<W>,
    thread: &chronon::Thread,
    timestamp: u64,
    status: StatusFlags,
    include_positions: bool,
    frame_indices: &mut Vec<u32>,
) {
    frame_indices.clear();
    if include_positions {
        frame_indices.extend(thread.frames().iter().map(|frame| {
            writer.intern_frame_with_position(
                frame.file_name(),
                frame.func_name(),
                frame_position(frame),
            )
        }));
    } else {
        frame_indices.extend(thread.frames().iter().map(|frame| {
            writer.intern_frame(
                frame.file_name(),
                frame.func_name(),
                frame.line().unwrap_or(-1),
            )
        }));
    }
    writer.write_sample_raw(thread.id(), 0, timestamp, status, frame_indices);
}

#[inline]
fn snapshot_frame_from(frame: &chronon::Frame, interners: &mut StreamInterners) -> FrameSnapshot {
    FrameSnapshot {
        function: interners.function(frame.func_name()),
        file: interners.file(frame.file_name()),
        line: frame.line().unwrap_or(-1),
        is_native: frame.is_native(),
    }
}

#[inline]
fn snapshot_thread_from(
    thread: &chronon::Thread,
    interners: &mut StreamInterners,
) -> ThreadSnapshot {
    let frames = thread
        .frames()
        .iter()
        .map(|frame| snapshot_frame_from(frame, interners))
        .collect();

    ThreadSnapshot {
        id: thread.id(),
        flags: ThreadFlags::from_api(thread.status()),
        frames,
    }
}

pub(super) fn snapshot_threads_from(
    threads: &[chronon::Thread],
    interners: &mut StreamInterners,
) -> Vec<ThreadSnapshot> {
    threads
        .iter()
        .map(|thread| snapshot_thread_from(thread, interners))
        .collect()
}

#[inline]
fn sampling_loop_tick(
    pid: i32,
    cancel: &AtomicBool,
    start: Instant,
    duration: Option<Duration>,
    interval: Duration,
    needs_sleep: &mut bool,
) -> bool {
    if cancel.load(Ordering::Relaxed) {
        return false;
    }
    if duration.is_some_and(|d| start.elapsed() >= d) {
        return false;
    }
    if kill(Pid::from_raw(pid), None).is_err() {
        return false;
    }
    if *needs_sleep {
        std::thread::sleep(interval);
    }
    *needs_sleep = true;
    true
}

pub(super) fn wait_for_job_terminal(
    shared: &Arc<(Mutex<JobData>, Condvar)>,
    timeout: Option<Duration>,
) -> PyResult<JobData> {
    let deadline = timeout.map(|t| Instant::now() + t);
    let (lock, cvar) = &**shared;
    let mut data = lock
        .lock()
        .map_err(|_| PyRuntimeError::new_err("job lock poisoned"))?;

    loop {
        if data.state.is_terminal() {
            return Ok(data.clone());
        }

        match deadline {
            Some(deadline) => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(PyTimeoutError::new_err("profile job wait timed out"));
                }
                let remaining = deadline.saturating_duration_since(now);
                let (next, wait) = cvar
                    .wait_timeout(data, remaining)
                    .map_err(|_| PyRuntimeError::new_err("job lock poisoned"))?;
                data = next;
                if wait.timed_out() && !data.state.is_terminal() {
                    return Err(PyTimeoutError::new_err("profile job wait timed out"));
                }
            }
            None => {
                data = cvar
                    .wait(data)
                    .map_err(|_| PyRuntimeError::new_err("job lock poisoned"))?;
            }
        }
    }
}

pub(super) fn build_sampler_and_writer(
    pid: i32,
    output_path: &Path,
    config: &CaptureConfig,
) -> Result<
    (
        chronon::Sampler,
        ProfileWriter<std::io::BufWriter<std::fs::File>>,
        u64,
    ),
    SamplingError,
> {
    let sampler =
        build_sampler_builder(config.mode, config.native, config.blocking, config.opcodes)
            .attach(pid)
            .map_err(SamplingError::from_api)?;

    let mut writer = ProfileWriter::create(output_path, WriteOptions::no_compression())
        .map_err(|e| SamplingError::Other(e.to_string()))?;
    let start_time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| SamplingError::Other(e.to_string()))?
        .as_micros();
    let start_time = u64::try_from(start_time).unwrap_or(u64::MAX);
    writer.set_start_timestamp(start_time);
    writer.set_sample_interval(config.sample_interval_us);
    let (major, minor, micro) = sampler.python_version();
    writer.set_python_version(major, minor, micro);
    Ok((sampler, writer, start_time))
}

pub(super) fn sample_until_file(
    pid: i32,
    output_path: &Path,
    config: CaptureConfig,
    cancel: &AtomicBool,
    duration: Option<Duration>,
    snapshot_rx: Receiver<SnapshotRequest>,
) -> Result<u64, SamplingError> {
    let (mut sampler, mut writer, start_timestamp_us) =
        build_sampler_and_writer(pid, output_path, &config)?;
    let interval = Duration::from_micros(config.sample_interval_us);
    let start = Instant::now();
    let mut sample_count = 0u64;
    let mut consecutive_failures = 0u32;
    let mut frame_indices: Vec<u32> = Vec::new();
    let mut needs_sleep = false;

    loop {
        if !sampling_loop_tick(pid, cancel, start, duration, interval, &mut needs_sleep) {
            break;
        }

        if let Ok(req) = snapshot_rx.try_recv() {
            let result = writer.snapshot(&req.path).map_err(|e| e.to_string());
            let _ = req.response.send(result);
        }

        match sampler.sample() {
            Ok(trace) => {
                consecutive_failures = 0;
                let timestamp_us = elapsed_timestamp_us(start_timestamp_us, start);
                for thread in trace.threads() {
                    let status = status_flags(thread.status());
                    write_thread_sample(
                        &mut writer,
                        thread,
                        timestamp_us,
                        status,
                        config.opcodes,
                        &mut frame_indices,
                    );
                    sample_count = sample_count.saturating_add(1);
                }
            }
            Err(err) => {
                if err.is_permission_denied() {
                    return Err(SamplingError::from_api(err));
                }
                consecutive_failures += 1;
                if consecutive_failures >= MAX_CONSECUTIVE_SAMPLE_FAILURES {
                    return Err(SamplingError::Other(format!(
                        "sampling failed {MAX_CONSECUTIVE_SAMPLE_FAILURES} \
                         consecutive times (last error: {err})"
                    )));
                }
            }
        }
    }

    // Drain any pending snapshot requests so callers don't hang.
    while let Ok(req) = snapshot_rx.try_recv() {
        let _ = req.response.send(Err(
            "profiling ended before snapshot could be written".into()
        ));
    }

    writer
        .finish()
        .map_err(|e| SamplingError::Other(e.to_string()))?;
    Ok(sample_count)
}

pub(super) fn sample_until_stream(
    pid: i32,
    config: CaptureConfig,
    cancel: &AtomicBool,
    sender: &SyncSender<Result<SampleRecord, SamplingError>>,
    duration: Option<Duration>,
) {
    let attach_result =
        build_sampler_builder(config.mode, config.native, config.blocking, config.opcodes)
            .attach(pid);
    let mut sampler = match attach_result {
        Ok(s) => s,
        Err(e) => {
            let _ = sender.send(Err(SamplingError::from_api(e)));
            return;
        }
    };

    let start_timestamp_us = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_micros()).unwrap_or(u64::MAX))
        .unwrap_or(0);
    let interval = Duration::from_micros(config.sample_interval_us);
    let start = Instant::now();
    let mut consecutive_failures = 0u32;
    let mut needs_sleep = false;
    let mut interners = StreamInterners::with_capacity(256);

    loop {
        if !sampling_loop_tick(pid, cancel, start, duration, interval, &mut needs_sleep) {
            break;
        }

        match sampler.sample() {
            Ok(trace) => {
                consecutive_failures = 0;
                let timestamp_us = elapsed_timestamp_us(start_timestamp_us, start);
                let trace_threads = trace.threads();
                let mut threads: Vec<ThreadSnapshot> = Vec::with_capacity(trace_threads.len());
                for thread in trace_threads {
                    threads.push(snapshot_thread_from(thread, &mut interners));
                }
                let record = SampleRecord {
                    timestamp_us,
                    threads,
                };
                if sender.send(Ok(record)).is_err() {
                    break;
                }
            }
            Err(err) => {
                if err.is_permission_denied() {
                    let _ = sender.send(Err(SamplingError::from_api(err)));
                    return;
                }
                consecutive_failures += 1;
                if consecutive_failures >= MAX_CONSECUTIVE_SAMPLE_FAILURES {
                    let _ = sender.send(Err(SamplingError::Other(format!(
                        "sampling failed {MAX_CONSECUTIVE_SAMPLE_FAILURES} \
                         consecutive times (last error: {err})"
                    ))));
                    return;
                }
            }
        }
    }
}
