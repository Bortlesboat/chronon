//! Sampling loops shared by file and streaming output.

use crate::capture::CaptureConfig;
use crate::error::{SamplingError, SnapshotError};
use chronon_formats::collectors::binary_format::{
    FrameEncoding, ProfileProcessId, ProfileWriter, WriteOptions,
};
use std::io::{Seek, Write};
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender};
use std::time::{Duration, Instant, SystemTime, SystemTimeError, UNIX_EPOCH};

const MAX_CONSECUTIVE_SAMPLE_FAILURES: u32 = 100;

/// Request sent to the file writer between samples.
pub(crate) struct SnapshotRequest {
    path: PathBuf,
    response: SyncSender<Result<(), SnapshotError>>,
}

impl SnapshotRequest {
    pub(crate) fn new(path: PathBuf, response: SyncSender<Result<(), SnapshotError>>) -> Self {
        Self { path, response }
    }
}

fn epoch_micros_now() -> Result<u64, SystemTimeError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_micros().min(u128::from(u64::MAX)) as u64)
}

fn sampling_loop_tick(
    pid: i32,
    cancel: &AtomicBool,
    clock: &chronon::timing::SampleClock,
    duration: Option<Duration>,
    interval: Duration,
    needs_sleep: &mut bool,
) -> Result<bool, SamplingError> {
    if cancel.load(Ordering::Relaxed) {
        return Ok(false);
    }
    if clock.expired(duration) {
        return Ok(false);
    }
    if chronon_process::state::process_liveness(chronon_process::Pid::from_raw(pid))
        .map_err(|error| SamplingError::Internal(std::sync::Arc::new(error.into())))?
        == chronon_process::state::ProcessLiveness::Gone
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
    error: chronon::SamplerError,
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

fn write_thread_sample<W: Write + Seek>(
    writer: &mut ProfileWriter<W>,
    process_id: ProfileProcessId,
    thread: &chronon::ThreadInfo,
    timestamp_us: u64,
    encoding: FrameEncoding,
    frame_indices: &mut Vec<u32>,
) -> chronon_formats::collectors::binary_format::Result<()> {
    frame_indices.clear();
    for frame in thread.stack.iter_all() {
        let (_, frame_index) = writer.intern_frame_ref(&frame, encoding)?;
        frame_indices.push(frame_index);
    }
    writer.write_sample_raw(
        thread.thread_id,
        process_id,
        timestamp_us,
        chronon::ThreadStatus::from_bits_truncate(thread.status.bits()),
        frame_indices,
    )
}

fn build_writer(
    pid: i32,
    sampler: &chronon::Sampler,
    output_path: &Path,
    sample_interval_us: NonZeroU64,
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
    writer.set_sample_interval(Some(sample_interval_us));
    let (major, minor, micro) = sampler.python_version();
    let version_component = |component, value| {
        u8::try_from(value).map_err(|_| SamplingError::PythonVersionOutOfRange { component, value })
    };
    let major = version_component("major", major)?;
    let minor = version_component("minor", minor)?;
    let micro = version_component("micro", micro)?;
    writer.set_python_version(major, minor, micro);
    if let Some(metadata) =
        chronon_formats::collectors::capture_metadata_for_process(pid, Default::default())
    {
        writer.set_capture_metadata(metadata);
    }
    Ok((writer, start_timestamp_us))
}

/// Boundary events emitted by the common sampling loop.
enum SamplingEvent<'a> {
    /// Gives a file writer time to handle control requests before sampling.
    Tick,
    /// One successful unwinder result with its capture time.
    Sample {
        timestamp_us: u64,
        interpreters: &'a [chronon::InterpreterResult],
    },
}

/// Sample until cancellation, duration expiry, process exit, or handler stop.
///
/// Failed samples do not advance output state. Permission failures stop at once;
/// other failures stop after a fixed consecutive limit.
fn run_sampling_loop(
    pid: i32,
    sampler: &mut chronon::Sampler,
    sample_interval_us: NonZeroU64,
    cancel: &AtomicBool,
    duration: Option<Duration>,
    start_timestamp_us: u64,
    mut handle: impl FnMut(SamplingEvent<'_>) -> Result<bool, SamplingError>,
) -> Result<(), SamplingError> {
    let interval = Duration::from_micros(sample_interval_us.get());
    let clock = chronon::timing::SampleClock {
        started_at: Instant::now(),
        start_timestamp_us,
    };
    let mut consecutive_failures = 0;
    let mut needs_sleep = false;

    loop {
        if !sampling_loop_tick(pid, cancel, &clock, duration, interval, &mut needs_sleep)?
            || !handle(SamplingEvent::Tick)?
        {
            break;
        }

        match sampler.sample() {
            Ok(interpreters) => {
                consecutive_failures = 0;
                if !handle(SamplingEvent::Sample {
                    timestamp_us: clock.saturating_timestamp(),
                    interpreters: &interpreters,
                })? {
                    break;
                }
            }
            Err(error) => record_sample_failure(&mut consecutive_failures, error)?,
        }
    }

    Ok(())
}

/// Attached sampler plus the output settings fixed at attach time.
pub(crate) struct AttachedSampler {
    pid: i32,
    sampler: chronon::Sampler,
    sample_interval_us: NonZeroU64,
    include_positions: bool,
}

impl AttachedSampler {
    pub(crate) fn attach(pid: i32, config: CaptureConfig) -> Result<Self, SamplingError> {
        let sampler = chronon::Sampler::attach(pid, config.options)?;
        Ok(Self {
            pid,
            sampler,
            sample_interval_us: config.sample_interval_us(),
            include_positions: config.options.opcodes,
        })
    }

    pub(crate) fn sample_until_file(
        mut self,
        output_path: &Path,
        compression: bool,
        cancel: &AtomicBool,
        duration: Option<Duration>,
        snapshot_rx: Receiver<SnapshotRequest>,
    ) -> Result<u64, SamplingError> {
        let process_id = ProfileProcessId::try_from(self.pid)?;
        let (mut writer, start_timestamp_us) = build_writer(
            self.pid,
            &self.sampler,
            output_path,
            self.sample_interval_us,
            compression,
        )?;
        let encoding = FrameEncoding::Module {
            include_positions: self.include_positions,
        };
        let mut frame_indices = Vec::new();

        run_sampling_loop(
            self.pid,
            &mut self.sampler,
            self.sample_interval_us,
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
                        interpreters,
                    } => {
                        for thread in interpreters
                            .iter()
                            .flat_map(|interpreter| &interpreter.threads)
                        {
                            write_thread_sample(
                                &mut writer,
                                process_id,
                                thread,
                                timestamp_us,
                                encoding,
                                &mut frame_indices,
                            )?;
                        }
                    }
                }
                Ok(true)
            },
        )?;

        // Wake callers whose requests raced with the end of the sampling loop.
        while let Ok(request) = snapshot_rx.try_recv() {
            let _ = request.response.send(Err(SnapshotError::JobEnded));
        }

        let sample_count = u64::from(writer.sample_count());
        writer.finish()?;
        Ok(sample_count)
    }
}

/// Send successful samples to `emit` until it returns `false` or capture ends.
pub(crate) fn sample_until_stream(
    pid: i32,
    config: CaptureConfig,
    cancel: &AtomicBool,
    duration: Option<Duration>,
    mut emit: impl FnMut(u64, &[chronon::InterpreterResult]) -> bool,
) -> Result<(), SamplingError> {
    let mut sampler = chronon::Sampler::attach(pid, config.options)?;

    let start_timestamp_us =
        epoch_micros_now().map_err(|error| SamplingError::Clock(std::sync::Arc::new(error)))?;
    run_sampling_loop(
        pid,
        &mut sampler,
        config.sample_interval_us(),
        cancel,
        duration,
        start_timestamp_us,
        |event| match event {
            SamplingEvent::Tick => Ok(true),
            SamplingEvent::Sample {
                timestamp_us,
                interpreters,
            } => Ok(emit(timestamp_us, interpreters)),
        },
    )
}
