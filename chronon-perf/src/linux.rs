use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chronon_formats::collectors::{PreparedReplay, PreparedSampleBatch, PreparedStackId};
use chronon_native_engine::{
    NativeSymbol as ChrononNativeSymbol, SharedSymbolMaps, SymModule as ChrononSymModule,
    SymbolizerWrapper,
};
use chronon_unwind::{
    FrameInfo, FrameList, HybridFrame, LocationInfo, NativeFrame as ChrononNativeFrame,
    NativeFrameKind as ChrononNativeFrameKind, NativeSymbol as UnwindNativeSymbol,
    NativeSymbolFlags as UnwindNativeSymbolFlags, SourceLocation as UnwindSourceLocation,
    ThreadStatus,
};
use rustc_hash::{FxHashMap, FxHashSet};
use stackpulse::process::{RunningProcess, SuspendedLaunchedProcess};
use stackpulse::{
    AttachMode, FrameFlags, FrameKind, FrameRecord, NativeSymbolizer, PerfRecorder,
    PerfRecorderOptions, PerfSpoolReplayReader, PerfSymbolizer, PerfSymbolizerBuilder,
    ReplaySampleStack, ResolvedFrame, SourceLocation as StackpulseSourceLocation,
    SymModule as StackpulseSymModule, SymbolsRc as StackpulseSymbolsRc, MAX_SAMPLE_USER_STACK,
};

use crate::{
    spool_name_tail, spool_owner_pid, stackpulse_spool_path, PerfCollectorContext,
    PerfCommandError, PerfExitStatus, PerfOutputError, PerfProgressCallback, PerfProgressSnapshot,
    PerfReplayCancelled, PerfReplayProgressCallback, PerfReplayProgressSnapshot, PerfReplaySummary,
    PerfRunOptions, PerfRunOutcome, Result, PYTHON_PERF_SUPPORT_ENV,
};

mod replay;
mod spool;
mod symbolizer;

use replay::*;
use spool::*;
use symbolizer::*;

const MICROS_PER_SECOND: u64 = 1_000_000;
const REPLAY_PREPARED_BATCH_LIMIT: usize = 4_096;
const REPLAY_PROGRESS_CHECK_STRIDE: u64 = 64;
const REPLAY_PROGRESS_MIN_INTERVAL: Duration = Duration::from_millis(80);

pub fn run_attach<F>(
    pid: i32,
    running: Arc<AtomicBool>,
    options: PerfRunOptions,
    collector_factory: F,
) -> Result<PerfRunOutcome>
where
    F: Fn(PerfCollectorContext) -> Result<PreparedReplay>,
{
    run_attach_with_target(pid, running, options, move |_pid, _options| {
        Ok(((), collector_factory))
    })
}

pub fn run_attach_with_target<G, F>(
    pid: i32,
    running: Arc<AtomicBool>,
    mut options: PerfRunOptions,
    on_target: impl FnOnce(i32, &mut PerfRunOptions) -> Result<(G, F)>,
) -> Result<PerfRunOutcome>
where
    F: Fn(PerfCollectorContext) -> Result<PreparedReplay>,
{
    let pid = thread_group_id(pid);
    let pid_u32 = u32::try_from(pid)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "pid must be positive"))?;
    let effective_rate = effective_frequency(options.rate)?;
    let perf_options = recorder_options(effective_rate, &options)?;
    let (target_guard, collector_factory) = on_target(pid, &mut options)?;
    let stackpulse_spool = SpoolCleanup::new(stackpulse_spool_path(&options.output));

    let mut recorder = PerfRecorder::attach(
        pid_u32,
        stackpulse_spool.path(),
        AttachMode::StopAttachEnableResume,
        perf_options,
    )?;
    if options.inherit_child_processes {
        // perf inherit only covers children forked after attach
        for child in chronon_process::children::discover_all_descendants(
            chronon_process::Pid::from_raw(pid),
        )? {
            if let Ok(child_u32) = u32::try_from(child.as_raw()) {
                let _ = recorder.open_process(child_u32, AttachMode::StopAttachEnableResume);
            }
        }
    }
    notify_start(&options, &recorder);
    let start = Instant::now();
    run_recording_loop(
        pid,
        &mut recorder,
        &running,
        options.duration,
        None,
        false,
        options.progress.as_ref(),
    )?;
    let summary = recorder.finish()?;
    let elapsed_secs = start.elapsed().as_secs_f64();
    drop(target_guard);
    let replay = replay_stackpulse_spool(
        stackpulse_spool.path(),
        pid,
        &running,
        &options,
        None,
        &collector_factory,
    )?;

    Ok(PerfRunOutcome {
        summary,
        elapsed_secs,
        exit_status: None,
        replay,
        effective_rate,
    })
}

pub fn run_spawn<F>(
    command: &[String],
    running: Arc<AtomicBool>,
    options: PerfRunOptions,
    collector_factory: F,
) -> Result<PerfRunOutcome>
where
    F: Fn(PerfCollectorContext) -> Result<PreparedReplay>,
{
    run_spawn_with_target(command, running, options, move |_pid, _options| {
        Ok(((), collector_factory))
    })
}

pub fn run_spawn_with_target<G, F>(
    command: &[String],
    running: Arc<AtomicBool>,
    mut options: PerfRunOptions,
    on_target: impl FnOnce(i32, &mut PerfRunOptions) -> Result<(G, F)>,
) -> Result<PerfRunOutcome>
where
    F: Fn(PerfCollectorContext) -> Result<PreparedReplay>,
{
    let (program, args) = command
        .split_first()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing command"))?;
    preflight_spawn_command(command)?;
    let command_args: Vec<OsString> = args.iter().map(OsString::from).collect();
    let env_vars = [(OsString::from(PYTHON_PERF_SUPPORT_ENV), OsString::from("1"))];
    let suspended = SuspendedLaunchedProcess::launch_in_suspended_state(
        &OsString::from(program),
        &command_args,
        &env_vars,
    )
    .map_err(|err| command_error(program, err))?;

    let pid_u32 = suspended.pid();
    let pid = match i32::try_from(pid_u32) {
        Ok(pid) => pid,
        Err(_) => {
            abandon_suspended_process(suspended, pid_u32);
            return Err(
                io::Error::new(io::ErrorKind::InvalidData, "child pid exceeds i32::MAX").into(),
            );
        }
    };
    let setup = || -> Result<(u32, SpoolCleanup, PerfRecorder)> {
        let effective_rate = effective_frequency(options.rate)?;
        let perf_options = recorder_options(effective_rate, &options)?;
        let stackpulse_spool = SpoolCleanup::new(stackpulse_spool_path(&options.output));
        let recorder = PerfRecorder::attach(
            pid_u32,
            stackpulse_spool.path(),
            AttachMode::AttachWithEnableOnExec,
            perf_options,
        )?;
        Ok((effective_rate, stackpulse_spool, recorder))
    };
    let (effective_rate, stackpulse_spool, mut recorder) = match setup() {
        Ok(setup) => setup,
        Err(err) => {
            abandon_suspended_process(suspended, pid_u32);
            return Err(err);
        }
    };
    let process = match suspended.unsuspend_and_run() {
        Ok(process) => process,
        Err(err) => {
            let _ = recorder.finish();
            reap_child(pid_u32);
            return Err(command_error(program, err));
        }
    };
    // Metadata callbacks must observe the executed target, not the suspended
    // pre-exec fork that the recorder attaches to.
    let mut perf_map_cleanup = PerfMapCleanup::new(stackpulse_spool.path(), pid);
    let (target_guard, collector_factory) = match on_target(pid, &mut options) {
        Ok(target) => target,
        Err(err) => {
            kill_process_tree(pid);
            let _ = process.wait();
            let _ = recorder.finish();
            return Err(err);
        }
    };
    notify_start(&options, &recorder);

    let start = Instant::now();
    let recording_result = run_recording_loop(
        pid,
        &mut recorder,
        &running,
        options.duration,
        Some(&process),
        options.inherit_child_processes,
        options.progress.as_ref(),
    );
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
            let _ = recorder.finish();
            return Err(err);
        }
    };
    let summary = recorder.finish()?;
    let elapsed_secs = start.elapsed().as_secs_f64();
    drop(target_guard);
    let replay = replay_stackpulse_spool(
        stackpulse_spool.path(),
        pid,
        &running,
        &options,
        Some(&mut perf_map_cleanup),
        &collector_factory,
    )?;

    Ok(PerfRunOutcome {
        summary,
        elapsed_secs,
        exit_status,
        replay,
        effective_rate,
    })
}

fn abandon_suspended_process(suspended: SuspendedLaunchedProcess, pid: u32) {
    drop(suspended);
    reap_child(pid);
}

fn reap_child(pid: u32) {
    let Ok(pid) = i32::try_from(pid) else {
        return;
    };
    let _ = nix::sys::wait::waitpid(nix::unistd::Pid::from_raw(pid), None);
}

fn command_error(
    program: &str,
    err: impl std::error::Error + Send + Sync + 'static,
) -> Box<dyn std::error::Error + Send + Sync> {
    Box::new(PerfCommandError::new(program, Box::new(err)))
}

pub fn preflight_spawn_command(command: &[String]) -> Result<()> {
    let (program, _) = command
        .split_first()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing command"))?;
    chronon_process::command::preflight_command(program).map_err(|err| command_error(program, err))
}

fn effective_frequency(rate: u64) -> Result<u32> {
    let kernel_max = stackpulse::max_sample_rate()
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

fn recorder_options(frequency: u32, options: &PerfRunOptions) -> Result<PerfRecorderOptions> {
    let stack_size = resolve_stack_size(options.native_stack_size)?;
    Ok(PerfRecorderOptions {
        frequency,
        stack_size,
        include_kernel: options.include_kernel,
        inherit_child_processes: options.inherit_child_processes,
        start_timestamp_us: now_us(),
        sample_interval_us: (MICROS_PER_SECOND / u64::from(frequency)).max(1),
    })
}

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
        if options.include_kernel && !recorder.summary().kernel_enabled {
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

fn now_us() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros(),
    )
    .unwrap_or(u64::MAX)
}

fn run_recording_loop(
    pid: i32,
    recorder: &mut PerfRecorder,
    running: &AtomicBool,
    duration: Duration,
    process: Option<&RunningProcess>,
    wait_for_descendants: bool,
    progress: Option<&PerfProgressCallback>,
) -> Result<RecordingLoopOutcome> {
    let start = Instant::now();
    let mut exit_status = None;
    loop {
        if let Some(process) = process {
            if exit_status.is_none() {
                exit_status = process.try_wait()?;
            }
        }

        if take_recording_interrupt(running) {
            return Ok(RecordingLoopOutcome {
                exit_status,
                stopped: true,
            });
        }
        if !duration.is_zero() && start.elapsed() >= duration {
            return Ok(RecordingLoopOutcome {
                exit_status,
                stopped: true,
            });
        }

        recorder.wait()?;
        recorder.consume_available()?;
        if let Ok(pid_u32) = u32::try_from(pid) {
            recorder.refresh_threads(pid_u32)?;
        }
        emit_progress(progress, start, recorder);

        if process.is_some() {
            if exit_status.is_some()
                && (!wait_for_descendants
                    || (!recorder.has_active_processes_except(pid)
                        && !recorder.has_pending_events()))
            {
                return Ok(RecordingLoopOutcome {
                    exit_status,
                    stopped: false,
                });
            }
        } else if !recorder.process_is_active(pid) && !recorder.has_active_processes_except(pid) {
            return Ok(RecordingLoopOutcome {
                exit_status: None,
                stopped: false,
            });
        }
    }
}

fn take_recording_interrupt(running: &AtomicBool) -> bool {
    // Consume and re-arm the first Ctrl-C so a later one can cancel replay.
    !running.swap(true, Ordering::SeqCst)
}

struct RecordingLoopOutcome {
    exit_status: Option<nix::sys::wait::WaitStatus>,
    stopped: bool,
}

fn emit_progress(
    progress: Option<&PerfProgressCallback>,
    start: Instant,
    recorder: &mut PerfRecorder,
) {
    let Some(callback) = progress else {
        return;
    };

    callback(PerfProgressSnapshot {
        summary: recorder.summary(),
        elapsed_secs: start.elapsed().as_secs_f64(),
        active_processes: recorder.active_process_count(),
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

impl From<nix::sys::wait::WaitStatus> for PerfExitStatus {
    fn from(status: nix::sys::wait::WaitStatus) -> Self {
        match status {
            nix::sys::wait::WaitStatus::Exited(_, code) => Self {
                code: Some(code),
                signal: None,
            },
            nix::sys::wait::WaitStatus::Signaled(_, signal, _) => Self {
                code: None,
                signal: Some(signal as i32),
            },
            _ => Self {
                code: None,
                signal: None,
            },
        }
    }
}

#[cfg(test)]
#[path = "linux_tests.rs"]
mod tests;
