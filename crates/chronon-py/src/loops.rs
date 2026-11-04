//! Sampling loops shared by file and streaming output.

use crate::capture::CaptureConfig;
use crate::error::{SamplingError, SnapshotError};
use chronon_formats::collectors::binary_format::{
    FrameEncoding, ProfileProcessId, ProfileWriter, WriteOptions,
};
use chronon_formats::collectors::{CaptureMetadata, ProcessCaptureInfo};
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
    if let Ok(pid_value) = u32::try_from(pid) {
        writer.set_capture_metadata(CaptureMetadata::for_process(ProcessCaptureInfo {
            pid: pid_value,
            host: Some(chronon_formats::collectors::current_host()),
            user: chronon_process::process_owner(pid),
            command_line: chronon_process::command_line(pid),
            name: chronon_process::process_name(pid),
            labels: Default::default(),
            thread_names: Default::default(),
        }));
    }
    Ok((writer, start_timestamp_us))
}

/// Boundary events emitted by the common sampling loop.
enum SamplingEvent<'a> {
    /// Gives a file writer time to handle control requests before sampling.
    Tick,
    Interval(f64),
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
    _pid: i32,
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
    use chronon::capture::run::batch::BatchSink;
    use chronon::capture::run::sample_loop::{
        sample_loop, CommandPoll, LoopPolicy, Pacing, TargetPolicy,
    };
    use chronon::capture::run::sampling::SampleTiming;
    let mut sink = BatchSink(PythonBatchHandler {
        handle: &mut handle,
    });
    let mut frontend = PythonFrontend { cancel };
    sample_loop(
        sampler.capture_unwinder(),
        &mut sink,
        &SampleTiming {
            clock,
            end_duration: duration,
            sample_interval: Some(interval),
        },
        LoopPolicy {
            pacing: Pacing::SleepAfterSample,
            target: TargetPolicy::Probe {
                max_consecutive_failures: MAX_CONSECUTIVE_SAMPLE_FAILURES,
            },
            commands: CommandPoll::AfterPacing,
        },
        &mut frontend,
    )?;
    Ok(())
}

struct PythonBatchHandler<'a, F> {
    handle: &'a mut F,
}
impl<F> chronon::capture::run::batch::BatchHandler for PythonBatchHandler<'_, F>
where
    F: FnMut(SamplingEvent<'_>) -> Result<bool, SamplingError>,
{
    type Error = SamplingError;
    fn set_sample_interval_ns(&mut self, interval_ns: f64) -> Result<(), SamplingError> {
        (self.handle)(SamplingEvent::Interval(interval_ns)).map(|_| ())
    }
    fn before_sample(&mut self) -> Result<bool, SamplingError> {
        (self.handle)(SamplingEvent::Tick)
    }
    fn handle(
        &mut self,
        timestamp_us: u64,
        interpreters: &[chronon::InterpreterResult],
    ) -> Result<bool, SamplingError> {
        (self.handle)(SamplingEvent::Sample {
            timestamp_us,
            interpreters,
        })
    }
}
struct PythonFrontend<'a> {
    cancel: &'a AtomicBool,
}
impl<F>
    chronon::capture::run::sample_loop::SamplingFrontend<
        chronon::capture::run::batch::BatchSink<PythonBatchHandler<'_, F>>,
    > for PythonFrontend<'_>
where
    F: FnMut(SamplingEvent<'_>) -> Result<bool, SamplingError>,
{
    fn interrupted(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
    fn poll_command(
        &mut self,
        _: Instant,
    ) -> std::io::Result<Option<chronon::capture::run::control::SessionCommand>> {
        Ok(None)
    }
    fn snapshot(
        &mut self,
        _: &mut chronon::capture::run::control::SessionControl,
        _: &mut chronon::capture::run::batch::BatchSink<PythonBatchHandler<'_, F>>,
    ) -> Result<String, String> {
        Ok(String::new())
    }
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
        #[cfg(target_os = "linux")]
        let mut thread_names = chronon_process::state::ThreadNameCache::default();

        run_sampling_loop(
            self.pid,
            &mut self.sampler,
            self.sample_interval_us,
            cancel,
            duration,
            start_timestamp_us,
            |event| {
                match event {
                    SamplingEvent::Interval(interval_ns) => {
                        writer.set_sample_interval_ns(interval_ns)
                    }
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
                            #[cfg(target_os = "linux")]
                            if let Some(name) = thread_names
                                .refresh(chronon_process::Pid::from_raw(self.pid), thread.thread_id)
                            {
                                writer.set_thread_name(self.pid, thread.thread_id.as_u64(), name);
                            }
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
            SamplingEvent::Tick | SamplingEvent::Interval(_) => Ok(true),
            SamplingEvent::Sample {
                timestamp_us,
                interpreters,
            } => Ok(emit(timestamp_us, interpreters)),
        },
    )
}
