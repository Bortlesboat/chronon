use crate::capture::CaptureConfig;
use crate::error::{SamplingError, SnapshotError};
use chronon_formats::collectors::binary_format::{
    ProfileFramePosition, ProfileProcessId, ProfileWriter, StatusFlags, WriteOptions,
};
use chronon_formats::collectors::capture_env::current_host;
use chronon_formats::collectors::{CaptureMetadata, ProcessCaptureInfo};
use std::io::{Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender};
use std::time::{Duration, Instant, SystemTime, SystemTimeError, UNIX_EPOCH};

const MAX_CONSECUTIVE_SAMPLE_FAILURES: u32 = 100;

pub(crate) struct SnapshotRequest {
    path: PathBuf,
    response: SyncSender<Result<(), SnapshotError>>,
}

impl SnapshotRequest {
    pub(crate) fn new(path: PathBuf, response: SyncSender<Result<(), SnapshotError>>) -> Self {
        Self { path, response }
    }
}

fn elapsed_timestamp_us(start_timestamp_us: u64, start: Instant) -> u64 {
    let elapsed = start.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
    start_timestamp_us.saturating_add(elapsed)
}

fn epoch_micros_now() -> Result<u64, SystemTimeError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_micros().min(u128::from(u64::MAX)) as u64)
}

fn sampling_loop_tick(
    pid: i32,
    cancel: &AtomicBool,
    start: Instant,
    duration: Option<Duration>,
    interval: Duration,
    needs_sleep: &mut bool,
) -> Result<bool, SamplingError> {
    if cancel.load(Ordering::Relaxed) {
        return Ok(false);
    }
    if duration.is_some_and(|duration| start.elapsed() >= duration) {
        return Ok(false);
    }
    if chronon::process_liveness(pid)
        .map_err(|error| SamplingError::Internal(std::sync::Arc::new(error)))?
        == chronon::ProcessLiveness::Gone
    {
        return Ok(false);
    }
    if *needs_sleep {
        std::thread::sleep(interval);
    }
    *needs_sleep = true;
    Ok(true)
}

fn record_sample_failure(
    consecutive_failures: &mut u32,
    error: chronon::api::Error,
) -> Result<(), SamplingError> {
    if error.is_permission_denied() {
        return Err(error.into());
    }
    *consecutive_failures += 1;
    if *consecutive_failures < MAX_CONSECUTIVE_SAMPLE_FAILURES {
        return Ok(());
    }
    Err(SamplingError::RepeatedSampleFailure {
        attempts: MAX_CONSECUTIVE_SAMPLE_FAILURES,
        source: std::sync::Arc::new(error),
    })
}

fn frame_position(frame: &chronon::Frame) -> ProfileFramePosition {
    ProfileFramePosition {
        lineno: frame.line().unwrap_or(-1),
        end_lineno: frame.end_line().unwrap_or(-1),
        column: frame.column().unwrap_or(-1),
        end_column: frame.end_column().unwrap_or(-1),
        opcode: frame.opcode(),
    }
}

fn write_thread_sample<W: Write + Seek>(
    writer: &mut ProfileWriter<W>,
    process_id: ProfileProcessId,
    thread_id: chronon::NativeThreadId,
    thread: &chronon::Thread,
    timestamp_us: u64,
    include_positions: bool,
    frame_indices: &mut Vec<u32>,
) -> chronon_formats::collectors::binary_format::Result<()> {
    frame_indices.clear();
    for frame in thread.frames() {
        let position = if include_positions {
            frame_position(frame)
        } else {
            ProfileFramePosition::line_only(frame.line().unwrap_or(-1))
        };
        let frame_index = if frame.is_native() {
            writer.intern_native_frame_with_position(
                frame.file_name(),
                frame.func_name(),
                position,
            )?
        } else {
            writer.intern_frame_with_position(frame.file_name(), frame.func_name(), position)?
        };
        frame_indices.push(frame_index);
    }
    writer.write_sample_raw(
        thread_id,
        process_id,
        timestamp_us,
        StatusFlags::from(thread.status()),
        frame_indices,
    )
}

fn build_writer(
    pid: i32,
    sampler: &chronon::Sampler,
    output_path: &Path,
    config: CaptureConfig,
    compression: bool,
) -> Result<(ProfileWriter<std::io::BufWriter<std::fs::File>>, u64), SamplingError> {
    let start_timestamp_us =
        epoch_micros_now().map_err(|error| SamplingError::Clock(std::sync::Arc::new(error)))?;
    let options = if compression {
        WriteOptions::default()
    } else {
        WriteOptions::no_compression()
    };
    let mut writer = ProfileWriter::create(output_path, options)?;
    writer.set_start_timestamp(start_timestamp_us);
    writer.set_sample_interval(Some(config.sample_interval_us()));
    let (major, minor, micro) = sampler.python_version();
    let version_component = |component, value| {
        u8::try_from(value).map_err(|_| SamplingError::PythonVersionOutOfRange { component, value })
    };
    let major = version_component("major", major)?;
    let minor = version_component("minor", minor)?;
    let micro = version_component("micro", micro)?;
    writer.set_python_version(major, minor, micro);
    writer.set_capture_metadata(capture_metadata_for(pid));
    Ok((writer, start_timestamp_us))
}

/// Build self-describing capture metadata for a Python-API profile, mirroring
/// the CLI so `profile_process()` output carries the same fields.
fn capture_metadata_for(pid: i32) -> CaptureMetadata {
    let command_line = chronon::command_line(pid);
    let name = command_line
        .as_deref()
        .and_then(program_name_from_cmdline);
    let process = ProcessCaptureInfo {
        pid: u32::try_from(pid).unwrap_or_default(),
        host: Some(current_host()),
        user: chronon::process_owner(pid),
        command_line,
        name,
        labels: Vec::new(),
    };
    CaptureMetadata {
        profiler_version: Some(env!("CARGO_PKG_VERSION").to_string()),
        processes: vec![process],
    }
}

/// Derive a display name from a command line: the basename of argv[0], or `None`
/// when empty.
fn program_name_from_cmdline(cmdline: &str) -> Option<String> {
    let argv0 = cmdline.split_whitespace().next()?;
    let base = argv0.rsplit(['/', '\\']).next().unwrap_or(argv0);
    (!base.is_empty()).then(|| base.to_string())
}

enum SamplingEvent<'a> {
    Tick,
    Sample {
        timestamp_us: u64,
        threads: &'a [chronon::Thread],
    },
}

fn run_sampling_loop(
    pid: i32,
    sampler: &mut chronon::Sampler,
    config: CaptureConfig,
    cancel: &AtomicBool,
    duration: Option<Duration>,
    start_timestamp_us: u64,
    mut handle: impl FnMut(SamplingEvent<'_>) -> Result<bool, SamplingError>,
) -> Result<(), SamplingError> {
    let interval = Duration::from_micros(config.sample_interval_us().get());
    let start = Instant::now();
    let mut consecutive_failures = 0;
    let mut needs_sleep = false;

    loop {
        if !sampling_loop_tick(pid, cancel, start, duration, interval, &mut needs_sleep)?
            || !handle(SamplingEvent::Tick)?
        {
            break;
        }

        match sampler.sample() {
            Ok(trace) => {
                consecutive_failures = 0;
                if !handle(SamplingEvent::Sample {
                    timestamp_us: elapsed_timestamp_us(start_timestamp_us, start),
                    threads: trace.threads(),
                })? {
                    break;
                }
            }
            Err(error) => record_sample_failure(&mut consecutive_failures, error)?,
        }
    }

    Ok(())
}

pub(crate) struct AttachedSampler {
    pid: i32,
    sampler: chronon::Sampler,
}

impl AttachedSampler {
    pub(crate) fn attach(pid: i32, config: CaptureConfig) -> Result<Self, SamplingError> {
        let sampler = config.sampler_builder().attach(pid)?;
        Ok(Self { pid, sampler })
    }

    pub(crate) fn sample_until_file(
        mut self,
        output_path: &Path,
        config: CaptureConfig,
        compression: bool,
        cancel: &AtomicBool,
        duration: Option<Duration>,
        snapshot_rx: Receiver<SnapshotRequest>,
    ) -> Result<u64, SamplingError> {
        let process_id = ProfileProcessId::try_from(self.pid)?;
        let (mut writer, start_timestamp_us) =
            build_writer(self.pid, &self.sampler, output_path, config, compression)?;
        let record_opcodes = config.record_opcodes();
        let mut sample_count = 0u64;
        let mut frame_indices = Vec::new();

        run_sampling_loop(
            self.pid,
            &mut self.sampler,
            config,
            cancel,
            duration,
            start_timestamp_us,
            |event| {
                match event {
                    SamplingEvent::Tick => {
                        if let Ok(request) = snapshot_rx.try_recv() {
                            let result =
                                writer.snapshot(&request.path).map_err(SnapshotError::from);
                            let _ = request.response.send(result);
                        }
                    }
                    SamplingEvent::Sample {
                        timestamp_us,
                        threads,
                    } => {
                        for thread in threads {
                            let thread_id = chronon::NativeThreadId::try_from(thread.id())
                                .map_err(|error| {
                                    SamplingError::Internal(std::sync::Arc::new(error))
                                })?;
                            write_thread_sample(
                                &mut writer,
                                process_id,
                                thread_id,
                                thread,
                                timestamp_us,
                                record_opcodes,
                                &mut frame_indices,
                            )?;
                            sample_count = sample_count.saturating_add(1);
                        }
                    }
                }
                Ok(true)
            },
        )?;

        while let Ok(request) = snapshot_rx.try_recv() {
            let _ = request.response.send(Err(SnapshotError::JobEnded));
        }

        writer.finish()?;
        Ok(sample_count)
    }
}

pub(crate) fn sample_until_stream(
    pid: i32,
    config: CaptureConfig,
    cancel: &AtomicBool,
    duration: Option<Duration>,
    mut emit: impl FnMut(u64, &[chronon::Thread]) -> bool,
) -> Result<(), SamplingError> {
    let mut sampler = config.sampler_builder().attach(pid)?;

    let start_timestamp_us =
        epoch_micros_now().map_err(|error| SamplingError::Clock(std::sync::Arc::new(error)))?;
    run_sampling_loop(
        pid,
        &mut sampler,
        config,
        cancel,
        duration,
        start_timestamp_us,
        |event| match event {
            SamplingEvent::Tick => Ok(true),
            SamplingEvent::Sample {
                timestamp_us,
                threads,
            } => Ok(emit(timestamp_us, threads)),
        },
    )
}
