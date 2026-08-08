use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chronon_formats::collectors::{
    BinaryCollector, ChrometraceCollector, FlamegraphCollector, GeckoCollector, GeckoOptions,
    PreparedReplay, PreparedSampleBatch, PreparedStackId, SpeedscopeCollector,
    StackCollapseCollector,
};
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
    spool_name_tail, spool_owner_pid, stackpulse_spool_path, PerfCommandError, PerfExitStatus,
    PerfOutputError, PerfOutputFormat, PerfProgressCallback, PerfProgressSnapshot,
    PerfReplayProgressCallback, PerfReplayProgressSnapshot, PerfReplaySummary, PerfRunOptions,
    PerfRunOutcome, Result, PYTHON_PERF_SUPPORT_ENV,
};

const MICROS_PER_SECOND: u64 = 1_000_000;
const REPLAY_PREPARED_BATCH_LIMIT: usize = 4_096;
const REPLAY_PROGRESS_CHECK_STRIDE: u64 = 64;
const REPLAY_PROGRESS_MIN_INTERVAL: Duration = Duration::from_millis(80);

fn remove_file_quiet(path: &Path) {
    let _ = std::fs::remove_file(path);
}

struct SpoolCleanup {
    path: PathBuf,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileIdentity {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl FileIdentity {
    fn for_path(path: &Path) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;

        let metadata = std::fs::symlink_metadata(path).ok()?;
        if !metadata.file_type().is_file() {
            return None;
        }
        Some(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.size(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }
}

#[derive(Default)]
struct PerfMapCleanup {
    spool: Option<PathBuf>,
    processes: FxHashSet<i32>,
    files: FxHashMap<PathBuf, FileIdentity>,
}

impl PerfMapCleanup {
    fn new(spool: &Path) -> Self {
        Self {
            spool: Some(spool.to_path_buf()),
            processes: FxHashSet::default(),
            files: FxHashMap::default(),
        }
    }

    fn track_path(&mut self, path: PathBuf) {
        if let std::collections::hash_map::Entry::Vacant(entry) = self.files.entry(path) {
            if let Some(identity) = FileIdentity::for_path(entry.key()) {
                entry.insert(identity);
            }
        }
    }

    fn track_process(&mut self, process_id: i32) {
        if self.processes.insert(process_id) {
            self.track_path(crate::python_perf_map_path(process_id));
        }
    }

    fn track_finished_process(&mut self, process_id: i32) {
        let pid = chronon_process::Pid::from_raw(process_id);
        if matches!(
            chronon_process::state::process_liveness(pid),
            Ok(chronon_process::state::ProcessLiveness::Gone)
        ) {
            self.track_process(process_id);
        }
    }

    fn track_runtime_records(&mut self, records: &[stackpulse::PythonRuntimeRecord]) {
        for record in records.iter().filter(|record| record.is_python_runtime) {
            self.track_finished_process(record.process_id);
        }
    }

    fn track_replay_reader(&mut self, reader: &PerfSpoolReplayReader) {
        self.spool = None;
        self.track_runtime_records(reader.python_runtime_records());
    }
}

impl Drop for PerfMapCleanup {
    fn drop(&mut self) {
        if let Some(spool) = self.spool.take() {
            if let Ok(reader) = PerfSpoolReplayReader::open(spool) {
                self.track_runtime_records(reader.python_runtime_records());
            }
        }
        for (path, identity) in &self.files {
            if FileIdentity::for_path(path).as_ref() == Some(identity) {
                remove_file_quiet(path);
            }
        }
    }
}

impl SpoolCleanup {
    fn new(path: PathBuf) -> Self {
        remove_file_quiet(&path);
        reap_abandoned_spools(&path);
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

/// Delete spools left behind by runs that died before their `Drop` ran.
///
/// The spool name carries the recorder's pid so concurrent runs sharing one
/// `--output` do not collide, which also means a killed run's spool is no
/// longer overwritten by the next one. Perf spools can be large, so sweep the
/// siblings whose owning process is gone.
fn reap_abandoned_spools(spool_path: &Path) {
    let (Some(dir), Some(name)) = (spool_path.parent(), spool_path.file_name()) else {
        return;
    };
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    // Abandoned siblings share this run's spool name except for the pid, so
    // recover the prefix by stripping our own tail rather than re-parsing the
    // naming scheme.
    let own_tail = spool_name_tail(std::process::id());
    let Some(prefix) = name.to_str().and_then(|name| name.strip_suffix(&own_tail)) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(pid) = file_name
            .to_str()
            .and_then(|name| name.strip_prefix(prefix))
            .and_then(spool_owner_pid)
        else {
            continue;
        };
        if should_reap_spool(spool_owner_liveness(pid)) {
            remove_file_quiet(&entry.path());
        }
    }
}

fn spool_owner_liveness(pid: u32) -> Option<chronon_process::state::ProcessLiveness> {
    let pid = i32::try_from(pid).ok()?;
    chronon_process::state::process_liveness(chronon_process::Pid::from_raw(pid)).ok()
}

fn should_reap_spool(liveness: Option<chronon_process::state::ProcessLiveness>) -> bool {
    liveness == Some(chronon_process::state::ProcessLiveness::Gone)
}

impl Drop for SpoolCleanup {
    fn drop(&mut self) {
        remove_file_quiet(&self.path);
    }
}

pub fn run_attach(
    pid: i32,
    running: Arc<AtomicBool>,
    options: PerfRunOptions,
) -> Result<PerfRunOutcome> {
    run_attach_with_target(pid, running, options, |_pid, _options| Ok(()))
}

pub fn run_attach_with_target<G>(
    pid: i32,
    running: Arc<AtomicBool>,
    mut options: PerfRunOptions,
    on_target: impl FnOnce(i32, &mut PerfRunOptions) -> Result<G>,
) -> Result<PerfRunOutcome> {
    let pid = thread_group_id(pid);
    let pid_u32 = u32::try_from(pid)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "pid must be positive"))?;
    let effective_rate = effective_frequency(options.rate)?;
    let perf_options = recorder_options(effective_rate, &options)?;
    let target_guard = on_target(pid, &mut options)?;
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
    let replay = replay_stackpulse_spool(stackpulse_spool.path(), pid, &options, None)?;

    Ok(PerfRunOutcome {
        summary,
        elapsed_secs,
        exit_status: None,
        replay,
        effective_rate,
    })
}

pub fn run_spawn(
    command: &[String],
    running: Arc<AtomicBool>,
    options: PerfRunOptions,
) -> Result<PerfRunOutcome> {
    run_spawn_with_target(command, running, options, |_pid, _options| Ok(()))
}

pub fn run_spawn_with_target<G>(
    command: &[String],
    running: Arc<AtomicBool>,
    mut options: PerfRunOptions,
    on_target: impl FnOnce(i32, &mut PerfRunOptions) -> Result<G>,
) -> Result<PerfRunOutcome> {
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
    let setup = || -> Result<(u32, G, SpoolCleanup, PerfRecorder)> {
        let effective_rate = effective_frequency(options.rate)?;
        let perf_options = recorder_options(effective_rate, &options)?;
        let target_guard = on_target(pid, &mut options)?;
        let stackpulse_spool = SpoolCleanup::new(stackpulse_spool_path(&options.output));
        let recorder = PerfRecorder::attach(
            pid_u32,
            stackpulse_spool.path(),
            AttachMode::AttachWithEnableOnExec,
            perf_options,
        )?;
        Ok((effective_rate, target_guard, stackpulse_spool, recorder))
    };
    let (effective_rate, target_guard, stackpulse_spool, mut recorder) = match setup() {
        Ok(setup) => setup,
        Err(err) => {
            abandon_suspended_process(suspended, pid_u32);
            return Err(err);
        }
    };
    notify_start(&options, &recorder);
    let process = match suspended.unsuspend_and_run() {
        Ok(process) => process,
        Err(err) => {
            let _ = recorder.finish();
            reap_child(pid_u32);
            return Err(command_error(program, err));
        }
    };

    let start = Instant::now();
    let mut perf_map_cleanup = PerfMapCleanup::new(stackpulse_spool.path());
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
        &options,
        Some(&mut perf_map_cleanup),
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

        if !running.load(Ordering::SeqCst) {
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

fn replay_stackpulse_spool(
    stackpulse_spool: &std::path::Path,
    root_pid: i32,
    options: &PerfRunOptions,
    perf_map_cleanup: Option<&mut PerfMapCleanup>,
) -> Result<PerfReplaySummary> {
    let reader = PerfSpoolReplayReader::open(stackpulse_spool)?;
    if let Some(cleanup) = perf_map_cleanup {
        cleanup.track_replay_reader(&reader);
    }
    let mut symbolizer = PerfSymbolizerBuilder::for_replay(&reader)
        .native_symbolizer_factory(native_symbolizer_factory())
        .build();
    let mut collector = build_collector(
        options,
        root_pid,
        reader.start_timestamp_us(),
        reader.sample_interval_us(),
    )?;
    let mut stack_cache = FxHashMap::default();
    let mut prepared = PreparedSampleBatch::with_capacity(REPLAY_PREPARED_BATCH_LIMIT.min(8));
    let mut filtered_stack_samples = 0;
    let mut progress = PerfReplayProgress::new(
        options.replay_progress.as_ref(),
        reader.sample_count() as u64,
    );
    progress.start(0, 0);

    for sample in reader.samples() {
        if progress.inc(1) {
            progress.update(collector.sample_count(), filtered_stack_samples);
        }
        let stack_key = (sample.process_id, sample.stack_id);
        let stack_lookup = match stack_cache.get(&stack_key).copied() {
            Some(cached) => StackLookup::Cached(cached),
            None => {
                let sample_stack = ReplaySampleStack {
                    sample,
                    frames: reader.stack_frame_refs(sample.stack_id)?,
                };
                match resolve_frame_list(&reader, &mut symbolizer, sample_stack)? {
                    Some(frame_list) => StackLookup::Resolved(frame_list),
                    None => {
                        stack_cache.insert(stack_key, CachedPreparedStack::Rejected);
                        filtered_stack_samples += 1;
                        continue;
                    }
                }
            }
        };
        if matches!(
            stack_lookup,
            StackLookup::Cached(CachedPreparedStack::Rejected)
        ) {
            filtered_stack_samples += 1;
            continue;
        }

        let timestamp_us = reader.timestamp_us(&sample);
        // UNKNOWN: perf never measures GIL/exception state
        let Some(prepared_sample) = collector.prepare_sample(
            sample.process_id,
            sample.thread_id,
            timestamp_us,
            ThreadStatus::ON_CPU | ThreadStatus::UNKNOWN,
        )?
        else {
            continue;
        };

        let cached_stack = match stack_lookup {
            StackLookup::Cached(cached_stack) => cached_stack,
            StackLookup::Resolved(frame_list) => {
                let prepared = collector.prepare_stack(&frame_list)?;
                let cached_stack =
                    prepared.map_or(CachedPreparedStack::Filtered, CachedPreparedStack::Prepared);
                stack_cache.insert(stack_key, cached_stack);
                cached_stack
            }
        };
        let CachedPreparedStack::Prepared(stack) = cached_stack else {
            continue;
        };

        if let Err(error) = prepared.push(stack, prepared_sample) {
            if !error.is_mixed_group() {
                return Err(error.into());
            }
            let (stack, sample) = error.into_parts();
            flush_prepared_samples(&mut collector, &mut prepared)?;
            prepared.push(stack, sample)?;
        }
        if prepared.len() >= REPLAY_PREPARED_BATCH_LIMIT {
            flush_prepared_samples(&mut collector, &mut prepared)?;
        }
    }
    flush_prepared_samples(&mut collector, &mut prepared)?;

    let sample_count = collector.sample_count();
    progress.complete_processing(sample_count, filtered_stack_samples);
    // Avoid overlapping replay caches with collector finalization buffers.
    drop(prepared);
    drop(stack_cache);
    drop(symbolizer);
    drop(reader);
    collector
        .finish(&options.output)
        .map_err(|err| output_error(&options.output, err))?;
    if sample_count == 0 {
        remove_stale_output(&options.output)?;
    }
    progress.finish(sample_count, filtered_stack_samples);
    Ok(PerfReplaySummary {
        output_samples: sample_count,
        filtered_stack_samples,
    })
}

fn output_error(
    output: &str,
    err: impl std::error::Error + Send + Sync + 'static,
) -> Box<dyn std::error::Error + Send + Sync> {
    Box::new(PerfOutputError::new(output, Box::new(err)))
}

fn remove_stale_output(output: &str) -> Result<()> {
    match std::fs::remove_file(output) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(output_error(output, err)),
    }
}

struct PerfReplayProgress<'a> {
    callback: Option<&'a PerfReplayProgressCallback>,
    total_samples: u64,
    processed_samples: u64,
    next_clock_check: u64,
    last_emit: Instant,
}

impl<'a> PerfReplayProgress<'a> {
    fn new(callback: Option<&'a PerfReplayProgressCallback>, total_samples: u64) -> Self {
        Self {
            callback,
            total_samples,
            processed_samples: 0,
            next_clock_check: 1,
            last_emit: Instant::now(),
        }
    }

    fn start(&mut self, output_samples: u64, filtered_stack_samples: u64) {
        if self.callback.is_none() {
            return;
        }
        self.last_emit = Instant::now();
        self.next_clock_check = 1;
        self.emit(output_samples, filtered_stack_samples, false);
    }

    fn inc(&mut self, count: u64) -> bool {
        if self.callback.is_none() {
            return false;
        }
        self.processed_samples = self.processed_samples.saturating_add(count);
        if self.processed_samples >= self.total_samples {
            return false;
        }
        if self.processed_samples < self.next_clock_check {
            return false;
        }
        self.next_clock_check = self
            .processed_samples
            .saturating_add(REPLAY_PROGRESS_CHECK_STRIDE);
        self.processed_samples == 1 || self.last_emit.elapsed() >= REPLAY_PROGRESS_MIN_INTERVAL
    }

    fn update(&mut self, output_samples: u64, filtered_stack_samples: u64) {
        self.emit(output_samples, filtered_stack_samples, false);
        self.last_emit = Instant::now();
    }

    fn finish(&mut self, output_samples: u64, filtered_stack_samples: u64) {
        self.processed_samples = self.total_samples;
        self.emit(output_samples, filtered_stack_samples, true);
    }

    fn complete_processing(&mut self, output_samples: u64, filtered_stack_samples: u64) {
        self.processed_samples = self.total_samples;
        self.emit(output_samples, filtered_stack_samples, false);
    }

    fn emit(&self, output_samples: u64, filtered_stack_samples: u64, finished: bool) {
        let Some(callback) = self.callback else {
            return;
        };

        callback(PerfReplayProgressSnapshot {
            processed_samples: self.processed_samples.min(self.total_samples),
            total_samples: self.total_samples,
            output_samples,
            filtered_stack_samples,
            finished,
        });
    }
}

fn flush_prepared_samples(
    collector: &mut PreparedReplay,
    prepared: &mut PreparedSampleBatch,
) -> Result<()> {
    if prepared.is_empty() {
        return Ok(());
    }

    collector.collect_batch(prepared)?;
    Ok(())
}

fn build_collector(
    options: &PerfRunOptions,
    root_pid: i32,
    start_timestamp_us: u64,
    sample_interval_us: u64,
) -> Result<PreparedReplay> {
    let filter_runtime = !options.show_python_runtime;
    let sample_interval = std::num::NonZeroU64::new(sample_interval_us);
    let collector = match options.format {
        PerfOutputFormat::Flamegraph => PreparedReplay::from(
            FlamegraphCollector::new(root_pid)
                .with_filter_python_runtime(filter_runtime)
                .with_hide_importlib(options.hide_importlib)
                .with_full_filenames(options.full_filenames),
        ),
        PerfOutputFormat::Binary => PreparedReplay::from(
            BinaryCollector::new(
                &options.output,
                options.python_version,
                start_timestamp_us,
                sample_interval,
                options.binary_compression,
            )
            .map_err(|err| output_error(&options.output, err))?
            .with_filter_python_runtime(filter_runtime)
            .with_hide_importlib(options.hide_importlib),
        ),
        PerfOutputFormat::Gecko => PreparedReplay::from(
            GeckoCollector::with_options(
                &options.output,
                start_timestamp_us,
                sample_interval,
                GeckoOptions {
                    skip_idle: options.gecko_skip_idle,
                    full_filenames: options.full_filenames,
                },
            )
            .map_err(|err| output_error(&options.output, err))?
            .with_filter_python_runtime(filter_runtime)
            .with_hide_importlib(options.hide_importlib),
        ),
        PerfOutputFormat::Speedscope => PreparedReplay::from(
            SpeedscopeCollector::new(&options.output, sample_interval)
                .map_err(|err| output_error(&options.output, err))?
                .with_filter_python_runtime(filter_runtime)
                .with_hide_importlib(options.hide_importlib)
                .with_full_filenames(options.full_filenames),
        ),
        PerfOutputFormat::Chrometrace => PreparedReplay::from(
            ChrometraceCollector::new(&options.output, start_timestamp_us, sample_interval)
                .map_err(|err| output_error(&options.output, err))?
                .with_filter_python_runtime(filter_runtime)
                .with_hide_importlib(options.hide_importlib)
                .with_full_filenames(options.full_filenames),
        ),
        PerfOutputFormat::Stackcollapse => PreparedReplay::from(
            StackCollapseCollector::new()
                .with_filter_python_runtime(filter_runtime)
                .with_hide_importlib(options.hide_importlib)
                .with_full_filenames(options.full_filenames),
        ),
    };
    Ok(collector)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CachedPreparedStack {
    Rejected,
    Filtered,
    Prepared(PreparedStackId),
}

enum StackLookup {
    Cached(CachedPreparedStack),
    Resolved(FrameList),
}

fn resolve_frame_list(
    reader: &PerfSpoolReplayReader,
    symbolizer: &mut PerfSymbolizer,
    sample_stack: ReplaySampleStack<'_>,
) -> Result<Option<FrameList>> {
    if !has_usable_stack_frames(reader.stack_frame_refs(sample_stack.sample.stack_id)?) {
        return Ok(None);
    }

    let mut frames = Vec::with_capacity(sample_stack.frames.len());
    symbolizer.for_each_replay_sample_stack_without_stack_cache(sample_stack, |frame| {
        frames.push(convert_frame(frame));
    });

    Ok((!should_filter_stack_sample(&frames)).then(|| FrameList::from_hybrid(frames)))
}

fn has_usable_stack_frames<'a>(frames: impl IntoIterator<Item = &'a FrameRecord>) -> bool {
    frames
        .into_iter()
        .any(|frame| !frame.is_truncated_stack_marker())
}

fn should_filter_stack_sample(frames: &[HybridFrame]) -> bool {
    frames.len() <= 3 && frames.iter().any(is_evaluator_trampoline_frame)
}

fn is_evaluator_trampoline_frame(frame: &HybridFrame) -> bool {
    match frame {
        HybridFrame::Native(frame) => frame
            .symbol
            .as_ref()
            .is_some_and(|symbol| symbol.name.contains("trampoline_evaluator")),
        HybridFrame::Python(_) => false,
    }
}

fn convert_frame(frame: &ResolvedFrame) -> HybridFrame {
    match frame {
        ResolvedFrame::Python(frame) => HybridFrame::Python(FrameInfo {
            file_name: Rc::clone(&frame.file_name),
            location: LocationInfo {
                lineno: frame.location.lineno,
                end_lineno: frame.location.end_lineno,
                column: frame.location.column,
                end_column: frame.location.end_column,
            },
            func_name: Rc::clone(&frame.func_name),
            opcode: frame.opcode,
            is_entry: frame.is_entry,
            basename_start: chronon_process::basename_start(&frame.file_name),
        }),
        ResolvedFrame::Native(frame) => HybridFrame::Native(convert_native_frame(frame)),
    }
}

fn convert_native_frame(frame: &stackpulse::NativeFrame) -> ChrononNativeFrame {
    let symbol = frame
        .symbol
        .as_ref()
        .map(|symbol| convert_native_symbol(symbol).into())
        .or_else(|| {
            (frame.kind == FrameKind::Kernel).then(|| kernel_fallback_symbol(frame.pc).into())
        });

    ChrononNativeFrame {
        pc: frame.pc,
        sp: frame.sp,
        symbol,
        is_python_runtime: frame.is_python_runtime
            || frame.flags.contains(FrameFlags::PYTHON_RUNTIME),
        kind: match frame.kind {
            FrameKind::Kernel => ChrononNativeFrameKind::Kernel,
            FrameKind::Python | FrameKind::Native | FrameKind::Unknown => {
                ChrononNativeFrameKind::Native
            }
            _ => ChrononNativeFrameKind::Native,
        },
    }
}

fn convert_native_symbol(symbol: &stackpulse::NativeSymbol) -> UnwindNativeSymbol {
    UnwindNativeSymbol::with_flags(
        Rc::clone(&symbol.name),
        UnwindSourceLocation {
            file: symbol.source.file.clone(),
            line: symbol.source.line,
            column: symbol.source.column,
            function_start_line: symbol.source.function_start_line,
            function_start_column: symbol.source.function_start_column,
        },
        Rc::clone(&symbol.module),
        symbol.offset,
        UnwindNativeSymbolFlags {
            is_eval_frame: symbol.is_eval_frame,
            is_python_runtime: symbol.should_ignore,
        },
    )
}

fn kernel_fallback_symbol(pc: u64) -> UnwindNativeSymbol {
    UnwindNativeSymbol::with_flags(
        "[kernel]",
        UnwindSourceLocation::default(),
        "[kernel]",
        pc,
        UnwindNativeSymbolFlags::default(),
    )
}

struct ChrononNativeSymbolizer {
    inner: Option<SymbolizerWrapper>,
    symbols_buf: Vec<chronon_native_engine::SymbolsRc>,
}

#[derive(Debug, thiserror::Error)]
enum ChrononNativeSymbolizerInitError {
    #[error("invalid process id {pid}")]
    InvalidProcessId { pid: i32 },
    #[error(transparent)]
    NativeEngine(#[from] chronon_native_engine::Error),
}

impl ChrononNativeSymbolizer {
    fn new(pid: i32, shared_symbol_maps: SharedSymbolMaps) -> Self {
        match Self::try_new(pid, shared_symbol_maps) {
            Ok(symbolizer) => symbolizer,
            Err(error) => {
                tracing::warn!(pid, error = %error, "native symbolizer initialization failed");
                Self {
                    inner: None,
                    symbols_buf: Vec::new(),
                }
            }
        }
    }

    fn try_new(
        pid: i32,
        shared_symbol_maps: SharedSymbolMaps,
    ) -> std::result::Result<Self, ChrononNativeSymbolizerInitError> {
        let pid = u32::try_from(pid)
            .map_err(|_| ChrononNativeSymbolizerInitError::InvalidProcessId { pid })?;
        Ok(Self {
            inner: Some(SymbolizerWrapper::with_shared_symbol_maps(
                pid,
                shared_symbol_maps,
            )?),
            symbols_buf: Vec::with_capacity(1),
        })
    }
}

impl NativeSymbolizer for ChrononNativeSymbolizer {
    fn set_modules(&mut self, modules: Vec<StackpulseSymModule>) {
        if let Some(inner) = self.inner.as_mut() {
            inner.set_modules(modules.into_iter().map(convert_sym_module).collect());
        }
    }

    fn symbolize_one(&mut self, addr: u64) -> StackpulseSymbolsRc {
        let Some(inner) = self.inner.as_mut() else {
            return Rc::from([]);
        };
        inner.symbolize_batch_into(&[addr], &mut self.symbols_buf);
        self.symbols_buf
            .first()
            .cloned()
            .map(convert_symbols)
            .unwrap_or_else(|| Rc::from([]))
    }
}

/// Build the per-process symbolizer factory used for one replay.
///
/// Stackpulse asks for a symbolizer per process id and never shares one across
/// processes, so every process in the tree gets its own. They all read the same
/// binaries, though, so the factory hands each one the same symbol-map cache:
/// a 40-worker tree then loads libpython's debug info once instead of 40 times.
fn native_symbolizer_factory() -> impl FnMut(i32) -> Box<dyn NativeSymbolizer> {
    let shared_symbol_maps = SharedSymbolMaps::new();
    move |pid| {
        Box::new(ChrononNativeSymbolizer::new(
            pid,
            shared_symbol_maps.clone(),
        ))
    }
}

fn convert_sym_module(module: StackpulseSymModule) -> ChrononSymModule {
    ChrononSymModule::new(
        module.path,
        module.avma_range,
        module.image_base.map(|base| (base.avma, base.svma)),
        module.is_executable,
        module.is_python_runtime,
    )
}

fn convert_symbols(symbols: chronon_native_engine::SymbolsRc) -> StackpulseSymbolsRc {
    Rc::from(
        symbols
            .iter()
            .map(|symbol| convert_chronon_symbol(symbol.as_ref()))
            .collect::<Box<[_]>>(),
    )
}

fn convert_chronon_symbol(symbol: &ChrononNativeSymbol) -> stackpulse::NativeSymbol {
    stackpulse::NativeSymbol::new(
        Rc::clone(&symbol.name),
        StackpulseSourceLocation {
            file: symbol.file.clone(),
            line: symbol.line,
            column: symbol.column,
            function_start_line: symbol.function_start_line,
            function_start_column: symbol.function_start_column,
        },
        Rc::clone(&symbol.module),
        symbol.offset,
        symbol.is_eval_frame,
        symbol.should_ignore,
    )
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
mod tests {
    use super::*;

    #[test]
    fn perf_map_cleanup_removes_owned_file_but_preserves_replacement() {
        let temp = tempfile::tempdir().unwrap();
        let owned = temp.path().join("owned.map");
        let replaced = temp.path().join("replaced.map");
        let original = temp.path().join("original.map");
        std::fs::write(&owned, "owned").unwrap();
        std::fs::write(&replaced, "first owner").unwrap();

        let mut cleanup = PerfMapCleanup::default();
        cleanup.track_path(owned.clone());
        cleanup.track_path(replaced.clone());

        std::fs::rename(&replaced, &original).unwrap();
        std::fs::write(&replaced, "second owner").unwrap();
        drop(cleanup);

        assert!(!owned.exists());
        assert!(replaced.exists());
        assert!(original.exists());
    }

    #[test]
    fn abandoned_spool_cleanup_requires_positive_exit_evidence() {
        use chronon_process::state::ProcessLiveness;

        assert!(should_reap_spool(Some(ProcessLiveness::Gone)));
        assert!(!should_reap_spool(Some(ProcessLiveness::Alive)));
        assert!(!should_reap_spool(None));
        assert_eq!(spool_owner_liveness(u32::MAX), None);
    }

    #[test]
    fn native_symbolizer_rejects_negative_process_id() {
        let Err(error) = ChrononNativeSymbolizer::try_new(-1, SharedSymbolMaps::new()) else {
            panic!("negative process id was accepted");
        };

        assert!(matches!(
            error,
            ChrononNativeSymbolizerInitError::InvalidProcessId { pid: -1 }
        ));
    }

    fn perf_run_options(inherit_child_processes: bool) -> PerfRunOptions {
        PerfRunOptions {
            output: "profile.svg".to_string(),
            format: PerfOutputFormat::Flamegraph,
            duration: Duration::ZERO,
            rate: 100,
            binary_compression: false,
            gecko_skip_idle: false,
            full_filenames: false,
            show_python_runtime: false,
            hide_importlib: false,
            python_version: (0, 0, 0),
            include_kernel: false,
            inherit_child_processes,
            native_stack_size: None,
            kernel_unavailable: None,
            progress: None,
            replay_progress: None,
        }
    }

    fn native_frame(name: &str) -> HybridFrame {
        HybridFrame::Native(ChrononNativeFrame {
            pc: 0,
            sp: 0,
            symbol: Some(
                UnwindNativeSymbol::with_flags(
                    name,
                    UnwindSourceLocation::default(),
                    "python",
                    0,
                    UnwindNativeSymbolFlags::default(),
                )
                .into(),
            ),
            is_python_runtime: false,
            kind: Default::default(),
        })
    }

    #[test]
    fn filters_short_stack_with_evaluator_trampoline() {
        let frames = vec![
            native_frame("py_trampoline_evaluator"),
            native_frame("PyEval_EvalFrameDefault"),
        ];

        assert!(should_filter_stack_sample(&frames));
    }

    #[test]
    fn keeps_long_stack_with_evaluator_trampoline() {
        let frames = vec![
            native_frame("root"),
            native_frame("caller"),
            native_frame("py_trampoline_evaluator"),
            native_frame("leaf"),
        ];

        assert!(!should_filter_stack_sample(&frames));
    }

    #[test]
    fn keeps_short_stack_without_evaluator_trampoline() {
        let frames = vec![
            native_frame("PyEval_EvalFrameDefault"),
            native_frame("leaf"),
        ];

        assert!(!should_filter_stack_sample(&frames));
    }

    #[test]
    fn keeps_partial_stack_with_truncation_marker() {
        let frame = FrameRecord {
            module_id: None,
            file_relative_ip: 0,
            abs_ip: 0x1234,
            mode: stackpulse::FrameMode::User,
        };

        assert!(has_usable_stack_frames(&[
            frame,
            FrameRecord::truncated_stack_marker(),
        ]));
    }

    #[test]
    fn filters_stack_with_only_truncation_marker() {
        assert!(!has_usable_stack_frames(&[
            FrameRecord::truncated_stack_marker(),
        ]));
    }

    #[test]
    fn converts_truncation_marker_to_visible_frame() {
        let converted = convert_native_frame(&stackpulse::NativeFrame::truncated_stack_marker());

        assert_eq!(
            converted
                .symbol
                .expect("truncation marker symbol")
                .name
                .as_ref(),
            "<stack truncated>"
        );
    }

    #[test]
    fn resolve_stack_size_defaults_to_perf_max() {
        assert_eq!(resolve_stack_size(None).unwrap(), MAX_SAMPLE_USER_STACK);
    }

    #[test]
    fn recorder_options_uses_child_inheritance_flag() {
        let without_children = recorder_options(100, &perf_run_options(false)).unwrap();
        let with_children = recorder_options(100, &perf_run_options(true)).unwrap();

        assert!(!without_children.inherit_child_processes);
        assert!(with_children.inherit_child_processes);
    }

    #[test]
    fn resolve_stack_size_passes_through_in_range_value() {
        assert_eq!(resolve_stack_size(Some(8_192)).unwrap(), 8_192);
        assert_eq!(
            resolve_stack_size(Some(MAX_SAMPLE_USER_STACK)).unwrap(),
            MAX_SAMPLE_USER_STACK
        );
    }

    #[test]
    fn resolve_stack_size_rounds_up_to_eight_byte_multiple() {
        assert_eq!(resolve_stack_size(Some(1)).unwrap(), 8);
        assert_eq!(resolve_stack_size(Some(65_521)).unwrap(), 65_528);
    }

    #[test]
    fn convert_native_frame_preserves_kernel_symbol_name() {
        let frame = stackpulse::NativeFrame {
            pc: 0xffff_ffff_8000_106d,
            sp: 0,
            symbol: Some(stackpulse::NativeSymbol::new(
                "do_syscall_64+0x6d",
                StackpulseSourceLocation::default(),
                "[kernel]",
                0x6d,
                false,
                false,
            )),
            is_python_runtime: false,
            kind: FrameKind::Kernel,
            origin: stackpulse::SymbolOrigin::KernelSymbols,
            flags: FrameFlags::empty(),
        };

        let converted = convert_native_frame(&frame);

        assert_eq!(converted.kind, ChrononNativeFrameKind::Kernel);
        let symbol = converted.symbol.expect("kernel symbol");
        assert_eq!(symbol.name.as_ref(), "do_syscall_64+0x6d");
        assert_eq!(symbol.module.as_ref(), "[kernel]");
        assert_eq!(symbol.offset, 0x6d);
    }

    #[test]
    fn convert_native_frame_preserves_kernel_fallback_pc() {
        let frame = stackpulse::NativeFrame {
            pc: 0xffff_ffff_8000_1234,
            sp: 0,
            symbol: None,
            is_python_runtime: false,
            kind: FrameKind::Kernel,
            origin: stackpulse::SymbolOrigin::KernelSymbols,
            flags: FrameFlags::empty(),
        };

        let converted = convert_native_frame(&frame);

        let symbol = converted.symbol.expect("kernel fallback symbol");
        assert_eq!(symbol.name.as_ref(), "[kernel]");
        assert_eq!(symbol.module.as_ref(), "[kernel]");
        assert_eq!(symbol.offset, 0xffff_ffff_8000_1234);
    }

    #[test]
    fn resolve_stack_size_rejects_zero() {
        let err = resolve_stack_size(Some(0)).unwrap_err();
        assert_eq!(err.to_string(), "--native-stack-size must be at least 1");
    }

    #[test]
    fn resolve_stack_size_rejects_above_perf_max() {
        let err = resolve_stack_size(Some(MAX_SAMPLE_USER_STACK + 1)).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "--native-stack-size {} exceeds the perf user-stack limit of \
                 {MAX_SAMPLE_USER_STACK} bytes",
                MAX_SAMPLE_USER_STACK + 1
            )
        );
    }
}
