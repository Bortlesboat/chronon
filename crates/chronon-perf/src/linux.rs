use std::io;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use chronon_formats::collectors::{PreparedReplay, PreparedStackId};
use chronon_native_engine::{
    DirectImageSource, ExactSymModule as ChrononSymModule, ExactSymModuleIdentity,
    NativeSymbol as ChrononNativeSymbol, SharedSymbolMaps, SymModule, SymbolizerWrapper,
};
use chronon_process::{
    FrameInfo, FrameList, HybridFrame, LocationInfo, NativeFrame as ChrononNativeFrame,
    NativeFrameKind as ChrononNativeFrameKind, NativeSymbol as UnwindNativeSymbol,
    SourceLocation as UnwindSourceLocation, ThreadStatus,
};
use rustc_hash::{FxHashMap, FxHashSet};
use stackpulse::process::{Child, Launch};
use stackpulse::profile::{
    AddressSpace, Frame as ResolvedFrame, FrameKey, NativeFrame as StackpulseNativeFrame,
    NativeSymbol as StackpulseNativeSymbol, ResolvedStack,
    SourceLocation as StackpulseSourceLocation,
};
use stackpulse::record::{ProcessScope, RecorderBuilder, MAX_SAMPLE_USER_STACK};
use stackpulse::spool::{LiveReader, ReadStatus, Sample, Spool};
use stackpulse::symbolize::{
    CachedBatch, NativeBatch, NativeImageId, NativeImageSource, NativeLookup, NativeMapping,
    NativeSymbolizer, NativeSymbols, StackEntry,
};
use stackpulse::{Pid, Recorder as PerfRecorder, Replay};

use crate::{
    PerfCollectorContext, PerfCommandError, PerfExitStatus, PerfOutputError, PerfProgressCallback,
    PerfProgressPhase, PerfProgressSnapshot, PerfReplayCancelled, PerfReplaySummary,
    PerfRunOptions, PerfRunOutcome, Result, PYTHON_PERF_SUPPORT_ENV,
};

mod replay;
mod spool;
mod symbolizer;
mod tail;

use replay::*;
use spool::*;
use symbolizer::*;
use tail::*;

const LIVE_REPLAY_STACK_CACHE_LIMIT: usize = 4_096;
const LIVE_CONVERTED_FRAME_CACHE_LIMIT: usize = 16_384;

/// Attach perf events to an existing thread group and replay samples while recording.
///
/// The collector runs on a worker thread. The first cleared `running` flag stops
/// capture; a second clear after capture completes cancels replay.
pub fn run_attach<F>(
    pid: i32,
    running: Arc<AtomicBool>,
    options: PerfRunOptions,
    collector_factory: F,
) -> Result<PerfRunOutcome>
where
    F: FnOnce(PerfCollectorContext) -> Result<PreparedReplay> + Send,
{
    let pid = thread_group_id(pid);
    let stackpulse_pid = Pid::try_from(pid)?;
    let effective_rate = effective_frequency(options.rate)?;
    let perf_options = recorder_options(effective_rate, &options)?;
    let (_spool_path, spool_writer) = temporary_spool()?;

    let mut recorder = perf_options.attach(stackpulse_pid, spool_writer)?;
    let live_tail = recorder.take_reader()?;
    notify_start(&options, &recorder);
    let start = Instant::now();
    let mut observed_processes = FxHashSet::default();
    let (elapsed_secs, summary, replay) = record_with_live_tail(
        recorder,
        live_tail,
        &mut observed_processes,
        LiveTailContext {
            root_pid: pid,
            output: &options.output,
            include_kernel: options.include_kernel,
            running: &running,
        },
        collector_factory,
        |recorder, worker_error| {
            run_recording_loop(
                recorder,
                &running,
                options.duration,
                None,
                false,
                RecordingLoopServices {
                    progress: options.progress.as_ref(),
                    worker_error,
                },
            )?;
            emit_progress(
                options.progress.as_ref(),
                PerfProgressPhase::Finalizing,
                start,
                recorder,
            );
            Ok(start.elapsed().as_secs_f64())
        },
    )?;
    Ok(PerfRunOutcome {
        summary,
        elapsed_secs,
        exit_status: None,
        replay,
        effective_rate,
    })
}

/// Spawn a command under perf and replay samples while it runs.
///
/// `on_target` runs after the child has executed. This lets callers inspect the
/// real target before they create collectors that store target metadata.
pub fn run_spawn_with_target<F>(
    command: &[String],
    running: Arc<AtomicBool>,
    options: PerfRunOptions,
    on_target: impl FnOnce(i32) -> Result<F>,
) -> Result<PerfRunOutcome>
where
    F: FnOnce(PerfCollectorContext) -> Result<PreparedReplay> + Send,
{
    let (program, args) = command
        .split_first()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing command"))?;
    preflight_spawn_command(command)?;
    let launch = Launch::new(program)
        .args(args)
        .env(PYTHON_PERF_SUPPORT_ENV, "1");
    let effective_rate = effective_frequency(options.rate)?;
    let (stackpulse_spool, spool_writer) = temporary_spool()?;
    let mut prepared = recorder_options(effective_rate, &options)?
        .prepare(launch, spool_writer)
        .map_err(|err| {
            if err.kind() == stackpulse::ErrorKind::ProcessLaunch {
                command_error(program, err)
            } else {
                err.into()
            }
        })?;
    let pid = prepared.pid().get();
    let live_tail = prepared.take_reader()?;
    let (recorder, mut process) = prepared
        .start()
        .map_err(|err| command_error(program, err))?;
    // Metadata callbacks must observe the executed target, not the suspended
    // pre-exec fork that the recorder attaches to.
    let mut perf_map_cleanup = PerfMapCleanup::new(&stackpulse_spool, pid);
    let collector_factory = match on_target(pid) {
        Ok(factory) => factory,
        Err(err) => {
            kill_process_tree(pid);
            let _ = process.wait();
            let _ = recorder.finish();
            return Err(err);
        }
    };
    notify_start(&options, &recorder);

    let start = Instant::now();
    let mut observed_processes = FxHashSet::default();
    let replay_result = record_with_live_tail(
        recorder,
        live_tail,
        &mut observed_processes,
        LiveTailContext {
            root_pid: pid,
            output: &options.output,
            include_kernel: options.include_kernel,
            running: &running,
        },
        collector_factory,
        |recorder, worker_error| {
            let recording_result = run_recording_loop(
                recorder,
                &running,
                options.duration,
                Some(&mut process),
                options.inherit_child_processes,
                RecordingLoopServices {
                    progress: options.progress.as_ref(),
                    worker_error,
                },
            );
            let exit_status = recording_exit_status(pid, process, recording_result)?;
            emit_progress(
                options.progress.as_ref(),
                PerfProgressPhase::Finalizing,
                start,
                recorder,
            );
            Ok((exit_status, start.elapsed().as_secs_f64()))
        },
    );
    for process_id in observed_processes {
        perf_map_cleanup.track_process(process_id);
    }
    let ((exit_status, elapsed_secs), summary, replay) = replay_result?;
    perf_map_cleanup.finish_tracking();

    Ok(PerfRunOutcome {
        summary,
        elapsed_secs,
        exit_status,
        replay,
        effective_rate,
    })
}

/// Reap a spawned target after recording and preserve the recording result.
///
/// A requested stop or recording error kills a process tree that is still
/// running. A natural exit keeps the status observed by the recording loop.
fn recording_exit_status(
    pid: i32,
    mut process: Child,
    recording_result: Result<RecordingLoopOutcome>,
) -> Result<Option<PerfExitStatus>> {
    let exit_status = match recording_result {
        Ok(outcome) if !outcome.stopped => outcome.exit_status.map(PerfExitStatus::from),
        Ok(outcome) => {
            if outcome.exit_status.is_none() {
                kill_process_tree(pid);
            }
            let _ = process.wait();
            outcome.exit_status.map(PerfExitStatus::from)
        }
        Err(err) => {
            if matches!(process.try_wait(), Ok(None)) {
                kill_process_tree(pid);
            }
            let _ = process.wait();
            return Err(err);
        }
    };
    Ok(exit_status)
}

fn command_error(
    program: &str,
    err: impl std::error::Error + Send + Sync + 'static,
) -> Box<dyn std::error::Error + Send + Sync> {
    Box::new(PerfCommandError::new(program, Box::new(err)))
}

/// Check that the first command element resolves to an executable file.
///
/// This does not start the command.
pub fn preflight_spawn_command(command: &[String]) -> Result<()> {
    let (program, _) = command
        .split_first()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing command"))?;
    chronon_process::command::preflight_command(program).map_err(|err| command_error(program, err))
}

/// Select the perf sampling frequency in hertz.
///
/// Zero selects the kernel maximum. A positive value is limited to that
/// maximum.
fn effective_frequency(rate: u64) -> Result<u32> {
    let kernel_max = stackpulse::record::max_sample_rate()
        .unwrap_or(u64::from(u32::MAX))
        .min(u64::from(u32::MAX));
    let selected = if rate == 0 {
        kernel_max
    } else {
        rate.min(kernel_max)
    };
    if selected == 0 {
        return Err(io::Error::other("kernel perf sample-rate limit is zero").into());
    }
    u32::try_from(selected)
        .map_err(|_| io::Error::other("effective perf sample rate exceeds u32::MAX").into())
}

fn recorder_options(frequency: u32, options: &PerfRunOptions) -> Result<RecorderBuilder> {
    let stack_size = resolve_stack_size(options.native_stack_size)?;
    Ok(
        PerfRecorder::builder(stackpulse::SampleRate::hz(frequency)?)
            .sampling_event(stackpulse::record::SamplingEvent::CpuClock)
            .stack_size(stack_size)
            .include_kernel(options.include_kernel)
            .scope(if options.inherit_child_processes {
                ProcessScope::Descendants
            } else {
                ProcessScope::Process
            })
            .publish_interval(Duration::from_millis(500)),
    )
}

/// Read Linux's system-wide perf access setting.
///
/// Returns `None` when procfs is unavailable or contains an invalid value.
pub fn perf_event_paranoid() -> Option<i64> {
    std::fs::read_to_string("/proc/sys/kernel/perf_event_paranoid")
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Thread-group id owning `pid`; returns `pid` unchanged when unreadable.
pub fn thread_group_id(pid: i32) -> i32 {
    let Ok(status) = std::fs::read_to_string(format!("/proc/{pid}/status")) else {
        return pid;
    };
    status
        .lines()
        .find_map(|line| line.strip_prefix("Tgid:"))
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(pid)
}

fn notify_start(options: &PerfRunOptions, recorder: &PerfRecorder) {
    if let Some(callback) = options.kernel_unavailable.as_ref() {
        if options.include_kernel && !recorder.stats().kernel_enabled {
            callback();
        }
    }
}

fn resolve_stack_size(requested: Option<u32>) -> Result<u32> {
    match requested {
        None => Ok(MAX_SAMPLE_USER_STACK),
        Some(0) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--native-stack-size must be at least 1",
        )
        .into()),
        Some(value) if value > MAX_SAMPLE_USER_STACK => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "--native-stack-size {value} exceeds the perf user-stack limit of \
                 {MAX_SAMPLE_USER_STACK} bytes"
            ),
        )
        .into()),
        // perf_event_open requires sample_stack_user to be a multiple of 8
        Some(value) => Ok((value + 7) & !7),
    }
}

fn run_recording_loop(
    recorder: &mut PerfRecorder,
    running: &AtomicBool,
    duration: Duration,
    mut process: Option<&mut Child>,
    wait_for_descendants: bool,
    services: RecordingLoopServices<'_>,
) -> Result<RecordingLoopOutcome> {
    let start = Instant::now();
    let mut exit_status = None;
    loop {
        if let Some(process) = process.as_deref_mut() {
            if exit_status.is_none() {
                exit_status = process.try_wait()?;
            }
        }

        if take_recording_interrupt(running) || (!duration.is_zero() && start.elapsed() >= duration)
        {
            return Ok(RecordingLoopOutcome {
                exit_status,
                stopped: true,
            });
        }

        if services.worker_error.load(Ordering::SeqCst) {
            return Err(OutputWorkerFailed.into());
        }
        let activity = recorder.poll(Duration::from_millis(100))?;
        emit_progress(
            services.progress,
            PerfProgressPhase::Recording,
            start,
            recorder,
        );

        if process.is_some() {
            // Descendant recording ends only after the target has exited and
            // perf has drained every descendant and pending event.
            if exit_status.is_some()
                && (!wait_for_descendants
                    || (activity.active_processes() == 0 && !activity.pending_events()))
            {
                return Ok(RecordingLoopOutcome {
                    exit_status,
                    stopped: false,
                });
            }
        } else if activity.active_processes() == 0 && !activity.pending_events() {
            // An attached target has no child handle to wait on. Perf activity
            // is the only authoritative completion signal available here.
            return Ok(RecordingLoopOutcome {
                exit_status: None,
                stopped: false,
            });
        }
    }
}

struct RecordingLoopServices<'a> {
    progress: Option<&'a PerfProgressCallback>,
    worker_error: &'a AtomicBool,
}

fn take_recording_interrupt(running: &AtomicBool) -> bool {
    // Consume and re-arm the first Ctrl-C so a later one can cancel replay.
    !running.swap(true, Ordering::SeqCst)
}

/// Why a spawned recording loop returned and any status it observed.
struct RecordingLoopOutcome {
    exit_status: Option<ExitStatus>,
    stopped: bool,
}

fn emit_progress(
    progress: Option<&PerfProgressCallback>,
    phase: PerfProgressPhase,
    start: Instant,
    recorder: &PerfRecorder,
) {
    let Some(callback) = progress else {
        return;
    };

    callback(PerfProgressSnapshot {
        phase,
        summary: recorder.stats(),
        elapsed_secs: start.elapsed().as_secs_f64(),
        active_processes: recorder.last_poll().active_processes(),
    });
}

fn kill_process_tree(pid: i32) {
    let pid = chronon_process::Pid::from_raw(pid);
    if let Ok(children) = chronon_process::children::discover_all_descendants(pid) {
        for child in children {
            let _ = chronon_process::state::kill_process(child);
        }
    }
    let _ = chronon_process::state::kill_process(pid);
}

impl From<ExitStatus> for PerfExitStatus {
    fn from(status: ExitStatus) -> Self {
        Self {
            code: status.code(),
            signal: status.signal(),
        }
    }
}

#[cfg(test)]
#[path = "linux_tests.rs"]
mod tests;
