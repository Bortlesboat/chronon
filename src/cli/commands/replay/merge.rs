//! Multi-source merged replay: read several spools at once and weave their
//! samples together by timestamp.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use colored::Colorize;
use rustc_hash::{FxHashMap, FxHashSet};

use chronon_formats::collectors::binary_format::{
    LendingIterator, ReplayCursor, ReplayRecordRef, StatusFlags,
};
use chronon_formats::collectors::{Collector, OpcodeLabels, ReplaySampleInfo};
use chronon_unwind::native::{HybridFrame, HybridStack, NativeFrame, NativeSymbol};
use chronon_unwind::types::{FrameInfo, FrameList};

use crate::cli::collector_factory;
use crate::cli::merge_bundle::{
    self, build_manifest_from_bundle, read_manifest, sanitize_manifest,
};
use crate::cli::output::{fatal_with, symbols, write_status_line, CliDiagnostic};
use crate::cli::{OutputFormat, ReplayOutputFormat};

use super::discovery::discover_merge_sources;
use super::single::finish_replay_output;
use super::types::{
    new_replay_progress_bar, replay_effective_pid, statusflags_to_threadstatus,
    CachedReplayFrameData, CachedReplayFrameList, FrameTable, IdentityGroup, MergeKey,
    MergeReplayOptions, OutputPid, OwnedRepeatRecord, OwnedReplayRecord, OwnedSampleRecord,
    ProcessRank, ReplayFrame, ReplayNativeFrame, ReplayProgress, SharedFrames,
    REPLAY_PREPARED_BATCH_LIMIT,
};

pub(super) struct MergeSource {
    pub(super) path: PathBuf,
    pub(super) sample_count: u32,
    pub(super) start_timestamp: u64,
    pub(super) sample_interval: u64,
    pub(super) frame_table: FrameTable,
    pub(super) cursor: ReplayCursor,
    pub(super) next_record: Option<OwnedReplayRecord>,
    pub(super) cached_frame_list: Option<CachedReplayFrameList>,
    pub(super) process_rank: ProcessRank,
    pub(super) identity_group: IdentityGroup,
    pub(super) process_name: Option<String>,
    pub(super) pid_fallback: i32,
    pub(super) opcode_labels: Option<OpcodeLabels>,
}

#[derive(Debug)]
struct MergeReplaySummary {
    total_samples: u64,
    start_timestamp: u64,
    sample_interval: u64,
}

pub(super) struct MergeIdentityNamespaces {
    enabled: bool,
    next_synthetic_pid: i32,
    mapped_pids: FxHashMap<(IdentityGroup, i32), OutputPid>,
}

impl MergeIdentityNamespaces {
    fn new(sources: &[MergeSource]) -> Self {
        let groups: FxHashSet<IdentityGroup> =
            sources.iter().map(|source| source.identity_group).collect();
        Self {
            enabled: groups.len() > 1,
            next_synthetic_pid: i32::MAX,
            mapped_pids: FxHashMap::default(),
        }
    }

    pub(super) fn maybe_map_pid(
        &mut self,
        group: IdentityGroup,
        raw_pid: i32,
    ) -> Result<OutputPid, &'static str> {
        if !self.enabled {
            return Ok(OutputPid(raw_pid));
        }

        use std::collections::hash_map::Entry;
        match self.mapped_pids.entry((group, raw_pid)) {
            Entry::Occupied(entry) => Ok(*entry.get()),
            Entry::Vacant(entry) => {
                let synthetic_pid = OutputPid(self.next_synthetic_pid);
                self.next_synthetic_pid = self
                    .next_synthetic_pid
                    .checked_sub(1)
                    .ok_or("ran out of synthetic process ids for merged replay")?;
                Ok(*entry.insert(synthetic_pid))
            }
        }
    }
}

pub(super) fn run_merged_cli(
    inputs: Vec<String>,
    format: Option<ReplayOutputFormat>,
    output: Option<String>,
    opcodes: bool,
    merge_downsample: Option<std::num::NonZeroUsize>,
    full_filenames: bool,
    hide_importlib: bool,
) {
    let format = format.expect("clap enforces --merge requires --format");
    let format = if format.supports_merge() {
        format.as_output_format()
    } else {
        fatal_with(
            CliDiagnostic::error("This replay format does not support `--merge`.")
                .detail(format!(
                    "`{}` merged replay currently supports only `gecko`, `speedscope`, and `chrometrace`.",
                    format.as_output_format().cli_name()
                ))
                .fix("Pick `-f gecko`, `-f speedscope`, or `-f chrometrace`."),
        )
    };

    let output = output.unwrap_or_else(|| format.default_filename().to_string());
    let sources =
        discover_merge_sources(&inputs, format, opcodes).unwrap_or_else(|err| fatal_with(err));
    let options = MergeReplayOptions {
        downsample_stride: merge_downsample,
        gecko_skip_idle: false,
        full_filenames,
        hide_importlib,
    };

    run_merged_sources(sources, format, &output, &options, "merged replay");
}

pub(crate) fn run_merge_from_bundle_dir(
    bundle_dir: &Path,
    format: OutputFormat,
    output: &str,
    opcodes: bool,
    options: &MergeReplayOptions,
) {
    if !format.supports_merge() {
        fatal_with(
            CliDiagnostic::error("This output format cannot be assembled from a merge bundle.")
                .detail(format!(
                    "`{}` merged subprocess replay currently supports only `gecko`, `speedscope`, and `chrometrace`.",
                    format.cli_name()
                ))
                .fix("Pick `-f gecko`, `-f speedscope`, or `-f chrometrace`."),
        );
    }
    let input = bundle_dir.to_string_lossy().into_owned();
    let sources =
        discover_merge_sources(&[input], format, opcodes).unwrap_or_else(|err| fatal_with(err));
    run_merged_sources(sources, format, output, options, "merged subprocess replay");
}

pub(super) fn load_or_build_manifest(
    bundle_dir: &Path,
) -> Result<merge_bundle::MergeManifest, CliDiagnostic> {
    match read_manifest(bundle_dir).map_err(|err| {
        CliDiagnostic::error("Chronon couldn't read a merge bundle manifest.")
            .cause(err.to_string())
            .fix("Check the bundle directory and retry.")
    })? {
        Some(manifest) => Ok(sanitize_manifest(manifest)),
        None => build_manifest_from_bundle(bundle_dir, None).map_err(|err| {
            CliDiagnostic::error("Chronon couldn't assemble merge bundle metadata.")
                .cause(err.to_string())
                .fix("Check the bundle directory contents and retry.")
        }),
    }
}

fn run_merged_sources(
    mut sources: Vec<MergeSource>,
    format: OutputFormat,
    output: &str,
    options: &MergeReplayOptions,
    label: &str,
) {
    if sources.is_empty() {
        fatal_with(
            CliDiagnostic::error("Chronon couldn't find any replayable binary inputs to merge.")
                .detail("`--merge` only operates on Chronon's own binary spools (`.bin` / `.chronon`); other profilers' outputs (gecko, speedscope, cpuprofile) cannot be merged.")
                .fix("Pass one or more `.bin`/`.chronon` files, or a directory containing them. If you used a shell glob, double-check that it actually matched any files."),
        );
    }

    let replay_summary = summarize_merged_sources(&sources).unwrap_or_else(|err| fatal_with(err));

    write_status_line(format_args!(
        "\n{} Replaying {} input(s) -> {} ({})",
        symbols::BULLET.blue(),
        sources.len().to_string().yellow().bold(),
        output.cyan().bold(),
        format.label().bright_black()
    ));
    write_status_line(format_args!(
        "  {} {}",
        "Mode:".bright_black(),
        label.cyan()
    ));
    for source in &sources {
        write_status_line(format_args!(
            "  {} {} ({} samples{})",
            symbols::BULLET.magenta(),
            source.path.display().to_string().yellow().bold(),
            source.sample_count.to_string().cyan(),
            source
                .process_name
                .as_deref()
                .map(|name| format!(", {}", name.bright_black()))
                .unwrap_or_default(),
        ));
    }

    let mut collector = match collector_factory::build_replay_collector_with_options(
        format,
        output,
        replay_summary.start_timestamp,
        merged_replay_sample_interval(format, replay_summary.sample_interval, options),
        sources
            .first()
            .and_then(|source| source.opcode_labels.clone()),
        &collector_factory::ReplayOptions {
            filter_python_runtime: false,
            gecko_skip_idle: options.gecko_skip_idle,
            full_filenames: options.full_filenames,
            hide_importlib: options.hide_importlib,
        },
    ) {
        Ok(collector) => collector,
        Err(err) => fatal_with(
            CliDiagnostic::error("Chronon couldn't create the requested replay output collector.")
                .cause(err)
                .fix("Check the requested format and output path, then retry."),
        ),
    };

    replay_merged_sources(
        &mut sources,
        collector.as_mut(),
        options,
        replay_summary.total_samples,
        matches!(format, OutputFormat::Gecko),
    )
    .unwrap_or_else(
        |err| {
            fatal_with(
                CliDiagnostic::error(
                    "Chronon couldn't replay the merged profile into the requested output format.",
                )
                .cause(err)
                .fix("The input profiles may be truncated, corrupted, or incompatible with the selected output format."),
            )
        },
    );

    finish_replay_output(collector, output, format);
}

pub(super) fn replay_merged_sources(
    sources: &mut [MergeSource],
    collector: &mut dyn Collector,
    options: &MergeReplayOptions,
    total_samples: u64,
    flush_between_records: bool,
) -> Result<(), String> {
    let mut identity_namespaces = MergeIdentityNamespaces::new(sources);
    let mut registered_named_pids = FxHashSet::<OutputPid>::default();
    let pb = new_replay_progress_bar(total_samples);
    let mut progress = ReplayProgress::new(Some(&pb));
    let mut current_opcode_source = None::<usize>;
    let mut downsample_counters = FxHashMap::<OutputPid, usize>::default();
    let mut batch = MergeBatchState::new();
    let mut state = MergeReplayState {
        collector,
        options,
        downsample_counters: &mut downsample_counters,
        batch: &mut batch,
        flush_between_records,
        progress: &mut progress,
        identity_namespaces: &mut identity_namespaces,
        registered_named_pids: &mut registered_named_pids,
    };

    while let Some((source_idx, runner_up_key)) = select_next_source_with_competing(sources) {
        if current_opcode_source != Some(source_idx) {
            state
                .collector
                .set_opcode_labels(sources[source_idx].opcode_labels.clone());
            current_opcode_source = Some(source_idx);
        }

        replay_merged_source_burst(
            &mut sources[source_idx],
            source_idx,
            &mut state,
            runner_up_key,
        )?;
    }

    progress.flush();
    pb.finish_and_clear();
    Ok(())
}

fn merged_replay_sample_interval(
    format: OutputFormat,
    sample_interval: u64,
    options: &MergeReplayOptions,
) -> u64 {
    match (format, options.downsample_stride) {
        (OutputFormat::Speedscope, Some(stride)) => {
            sample_interval.saturating_mul(stride.get() as u64)
        }
        _ => sample_interval,
    }
}

struct BatchKey {
    pid: OutputPid,
    thread: u64,
    frames: SharedFrames,
}

impl BatchKey {
    fn matches(&self, pid: OutputPid, thread: u64, frames: &SharedFrames) -> bool {
        self.pid == pid
            && self.thread == thread
            && (Arc::ptr_eq(&self.frames, frames) || self.frames.as_ref() == frames.as_ref())
    }
}

struct MergeBatchState {
    /// `Some` exactly when `samples` is non-empty.
    key: Option<BatchKey>,
    samples: Vec<ReplaySampleInfo>,
}

impl MergeBatchState {
    fn new() -> Self {
        Self {
            key: None,
            samples: Vec::with_capacity(REPLAY_PREPARED_BATCH_LIMIT.min(8)),
        }
    }

    fn flush(
        &mut self,
        collector: &mut dyn Collector,
        frame_table: &[ReplayFrame],
        cached_frame_list: &mut Option<CachedReplayFrameList>,
    ) -> Result<(), String> {
        let Some(key) = self.key.take() else {
            return Ok(());
        };
        let frame_list = merged_frame_list(frame_table, cached_frame_list, &key.frames);
        let result = collector
            .replay_collect_prepared(*key.pid, key.thread, &frame_list, &self.samples)
            .map_err(|e| format!("Failed to collect merged replay sample: {e}"));
        self.samples.clear();
        result
    }
}

struct MergeReplayState<'a, 'p> {
    collector: &'a mut dyn Collector,
    options: &'a MergeReplayOptions,
    downsample_counters: &'a mut FxHashMap<OutputPid, usize>,
    batch: &'a mut MergeBatchState,
    flush_between_records: bool,
    progress: &'a mut ReplayProgress<'p>,
    identity_namespaces: &'a mut MergeIdentityNamespaces,
    registered_named_pids: &'a mut FxHashSet<OutputPid>,
}

/// Stable per-burst view of a `MergeSource`: the fields that don't change
/// while we're draining records and that the inner drain code needs to label
/// samples and compare keys.
struct MergeSourceIdentity<'a> {
    source_idx: usize,
    process_rank: ProcessRank,
    identity_group: IdentityGroup,
    pid_fallback: i32,
    process_name: Option<&'a str>,
}

impl MergeSourceIdentity<'_> {
    fn merge_key_at(&self, timestamp_us: u64) -> MergeKey {
        (timestamp_us, self.process_rank, self.source_idx)
    }

    /// Map a record's raw `(process_id, thread_id)` into the merged output's
    /// PID/TID space and register the source's process name on first sight.
    fn resolve_pid_and_thread(
        &self,
        ctx: &mut MergeDrainCtx<'_, '_>,
        raw_process_id: u32,
        raw_thread_id: u64,
    ) -> Result<(OutputPid, u64), String> {
        let raw_pid = replay_effective_pid(raw_process_id, self.pid_fallback);
        let process_id = ctx
            .identity_namespaces
            .maybe_map_pid(self.identity_group, raw_pid)
            .map_err(str::to_string)?;
        register_source_process_name(ctx, process_id, self.process_name);
        let thread_id = merged_effective_thread_id(raw_pid, raw_thread_id, process_id);
        Ok((process_id, thread_id))
    }
}

fn replay_merged_source_burst(
    source: &mut MergeSource,
    source_idx: usize,
    state: &mut MergeReplayState<'_, '_>,
    runner_up_key: Option<MergeKey>,
) -> Result<(), String> {
    let identity = MergeSourceIdentity {
        source_idx,
        process_rank: source.process_rank,
        identity_group: source.identity_group,
        pid_fallback: source.pid_fallback,
        process_name: source.process_name.as_deref(),
    };

    loop {
        let exhausted = {
            let Some(record) = source.next_record.as_mut() else {
                break;
            };
            let mut ctx = MergeDrainCtx {
                collector: &mut *state.collector,
                frame_table: &source.frame_table,
                cached_frame_list: &mut source.cached_frame_list,
                options: state.options,
                downsample_counters: &mut *state.downsample_counters,
                batch: &mut *state.batch,
                progress: &mut *state.progress,
                identity_namespaces: &mut *state.identity_namespaces,
                registered_named_pids: &mut *state.registered_named_pids,
            };
            drain_merged_record(&mut ctx, record, &identity, runner_up_key)?
        };

        if exhausted {
            if state.flush_between_records {
                state.batch.flush(
                    &mut *state.collector,
                    &source.frame_table,
                    &mut source.cached_frame_list,
                )?;
            }
            source.next_record = next_owned_record(&mut source.cursor)?;
            let should_continue = source.next_record.as_ref().is_some_and(|record| {
                let own_key = identity.merge_key_at(record.next_timestamp());
                runner_up_key.is_none_or(|runner_up| own_key < runner_up)
            });
            if should_continue {
                continue;
            }
        }

        break;
    }

    state.batch.flush(
        &mut *state.collector,
        &source.frame_table,
        &mut source.cached_frame_list,
    )
}

struct MergeDrainCtx<'a, 'p> {
    collector: &'a mut dyn Collector,
    frame_table: &'a [ReplayFrame],
    cached_frame_list: &'a mut Option<CachedReplayFrameList>,
    options: &'a MergeReplayOptions,
    downsample_counters: &'a mut FxHashMap<OutputPid, usize>,
    batch: &'a mut MergeBatchState,
    progress: &'a mut ReplayProgress<'p>,
    identity_namespaces: &'a mut MergeIdentityNamespaces,
    registered_named_pids: &'a mut FxHashSet<OutputPid>,
}

fn drain_merged_record(
    ctx: &mut MergeDrainCtx<'_, '_>,
    record: &mut OwnedReplayRecord,
    identity: &MergeSourceIdentity<'_>,
    runner_up_key: Option<MergeKey>,
) -> Result<bool, String> {
    match record {
        OwnedReplayRecord::Sample(sample) => {
            let (process_id, thread_id) =
                identity.resolve_pid_and_thread(ctx, sample.process_id, sample.thread_id)?;
            prepare_merged_sample(
                ctx,
                process_id,
                thread_id,
                &sample.frames,
                sample.timestamp_us,
                sample.status,
            )?;
            ctx.progress.inc(1);
            Ok(true)
        }
        OwnedReplayRecord::Repeat(run) => {
            let (process_id, thread_id) =
                identity.resolve_pid_and_thread(ctx, run.process_id, run.thread_id)?;
            while let Some(entry) = run.entries.get(run.next_entry).copied() {
                let entry_key = identity.merge_key_at(entry.timestamp_us);
                if runner_up_key.is_some_and(|runner_up| entry_key >= runner_up) {
                    return Ok(false);
                }
                prepare_merged_sample(
                    ctx,
                    process_id,
                    thread_id,
                    &run.frames,
                    entry.timestamp_us,
                    entry.status,
                )?;
                run.next_entry += 1;
                ctx.progress.inc(1);
            }
            Ok(true)
        }
    }
}

fn register_source_process_name(
    ctx: &mut MergeDrainCtx<'_, '_>,
    process_id: OutputPid,
    process_name: Option<&str>,
) {
    let Some(name) = process_name else {
        return;
    };
    if ctx.registered_named_pids.insert(process_id) {
        ctx.collector.set_process_name(*process_id, name);
    }
}

fn prepare_merged_sample(
    ctx: &mut MergeDrainCtx<'_, '_>,
    process_id: OutputPid,
    thread_id: u64,
    frames: &SharedFrames,
    timestamp_us: u64,
    status_flags: StatusFlags,
) -> Result<(), String> {
    let status = statusflags_to_threadstatus(status_flags);
    let needs_frames = ctx
        .collector
        .replay_prepare_sample(*process_id, thread_id, timestamp_us, status)
        .map_err(|e| format!("Failed to prepare merged replay sample: {e}"))?;
    if !needs_frames {
        return Ok(());
    }
    if let Some(stride) = ctx.options.downsample_stride {
        let counter = ctx.downsample_counters.entry(process_id).or_default();
        let keep = (*counter).is_multiple_of(stride.get());
        *counter = counter.saturating_add(1);
        if !keep {
            return Ok(());
        }
    }

    let needs_flush = ctx
        .batch
        .key
        .as_ref()
        .is_some_and(|key| !key.matches(process_id, thread_id, frames));
    if needs_flush {
        ctx.batch
            .flush(ctx.collector, ctx.frame_table, ctx.cached_frame_list)?;
    }

    ctx.batch.key.get_or_insert_with(|| BatchKey {
        pid: process_id,
        thread: thread_id,
        frames: frames.clone(),
    });
    ctx.batch.samples.push(ReplaySampleInfo {
        timestamp_us,
        status,
    });
    if ctx.batch.samples.len() >= REPLAY_PREPARED_BATCH_LIMIT {
        ctx.batch
            .flush(ctx.collector, ctx.frame_table, ctx.cached_frame_list)?;
    }

    Ok(())
}

fn merged_frame_list(
    frame_table: &[ReplayFrame],
    cached_frame_list: &mut Option<CachedReplayFrameList>,
    frames: &SharedFrames,
) -> FrameList {
    if let Some(cached) = cached_frame_list.as_ref() {
        if Arc::ptr_eq(&cached.frames, frames) || cached.frames.as_ref() == frames.as_ref() {
            return cached.to_frame_list();
        }
    }

    let rebuilt = build_cached_replay_frame_list(frame_table, frames.clone());
    let frame_list = rebuilt.to_frame_list();
    *cached_frame_list = Some(rebuilt);
    frame_list
}

fn build_cached_replay_frame_list(
    frame_table: &[ReplayFrame],
    frame_indices: SharedFrames,
) -> CachedReplayFrameList {
    let mut python_frames = Vec::with_capacity(frame_indices.len());
    let mut hybrid_frames: Option<Vec<HybridFrame>> = None;

    for &idx in frame_indices.iter().rev() {
        let replay_frame = frame_table
            .get(idx as usize)
            .cloned()
            .unwrap_or_else(|| ReplayFrame::Python(FrameInfo::synthetic("<?>")));
        match (&mut hybrid_frames, replay_frame) {
            (None, ReplayFrame::Python(frame)) => python_frames.push(frame),
            (None, ReplayFrame::Native(frame)) => {
                let mut frames = python_frames
                    .drain(..)
                    .map(HybridFrame::Python)
                    .collect::<Vec<_>>();
                frames.push(replay_native_frame_to_hybrid(frame));
                hybrid_frames = Some(frames);
            }
            (Some(frames), ReplayFrame::Python(frame)) => frames.push(HybridFrame::Python(frame)),
            (Some(frames), ReplayFrame::Native(frame)) => {
                frames.push(replay_native_frame_to_hybrid(frame));
            }
        }
    }

    let data = if let Some(frames) = hybrid_frames {
        CachedReplayFrameData::Hybrid(HybridStack::with_frames(frames))
    } else {
        CachedReplayFrameData::Python(std::rc::Rc::new(python_frames))
    };

    CachedReplayFrameList {
        frames: frame_indices,
        data,
    }
}

pub(super) fn replay_native_frame_to_hybrid(frame: ReplayNativeFrame) -> HybridFrame {
    let basename_start = chronon_unwind::native::basename_start(&frame.file_or_module);
    HybridFrame::Native(NativeFrame {
        pc: 0,
        sp: 0,
        symbol: Some(NativeSymbol {
            name: frame.func_name,
            module: frame.file_or_module.clone(),
            file: Some(frame.file_or_module),
            line: frame.line,
            column: frame.column,
            function_start_line: None,
            function_start_column: None,
            module_basename_start: basename_start,
            file_basename_start: basename_start,
            offset: 0,
            is_eval_frame: false,
            should_ignore: false,
        }),
        is_python_runtime: false,
    })
}

/// Returns `(best_source_idx, runner_up_key)` in a single pass. `runner_up_key`
/// is the full `MergeKey` of the second-best source, so callers can keep
/// emitting from the best source as long as their next key stays strictly
/// below the runner-up — including the tie-break dimensions, not just the
/// timestamp.
fn select_next_source_with_competing(sources: &[MergeSource]) -> Option<(usize, Option<MergeKey>)> {
    let mut best: Option<MergeKey> = None;
    let mut runner_up: Option<MergeKey> = None;

    for (idx, source) in sources.iter().enumerate() {
        let Some(record) = source.next_record.as_ref() else {
            continue;
        };
        let key: MergeKey = (record.next_timestamp(), source.process_rank, idx);
        match best {
            Some(prev) if key < prev => {
                runner_up = Some(runner_up.map_or(prev, |existing| existing.min(prev)));
                best = Some(key);
            }
            Some(_) => {
                runner_up = Some(runner_up.map_or(key, |existing| existing.min(key)));
            }
            None => best = Some(key),
        }
    }

    best.map(|(_, _, idx)| (idx, runner_up))
}

impl From<ReplayRecordRef<'_>> for OwnedReplayRecord {
    fn from(record: ReplayRecordRef<'_>) -> Self {
        match record {
            ReplayRecordRef::Sample(sample) => Self::Sample(OwnedSampleRecord {
                thread_id: sample.thread_id,
                process_id: sample.process_id,
                timestamp_us: sample.timestamp_us,
                status: sample.status,
                frames: Arc::from(sample.frames),
            }),
            ReplayRecordRef::Repeat(run) => Self::Repeat(OwnedRepeatRecord {
                thread_id: run.thread_id,
                process_id: run.process_id,
                frames: Arc::from(run.frames),
                entries: Box::from(run.entries),
                next_entry: 0,
            }),
        }
    }
}

pub(super) fn next_owned_record(
    cursor: &mut ReplayCursor,
) -> Result<Option<OwnedReplayRecord>, String> {
    cursor
        .next()
        .map(|res| {
            res.map(OwnedReplayRecord::from)
                .map_err(|err| format!("Failed to read merged replay record: {err}"))
        })
        .transpose()
}

fn merged_effective_thread_id(raw_pid: i32, thread_id: u64, output_pid: OutputPid) -> u64 {
    if raw_pid > 0 && thread_id == u64::from(raw_pid as u32) && *output_pid != raw_pid {
        return u64::from(*output_pid as u32);
    }
    thread_id
}

fn summarize_merged_sources(sources: &[MergeSource]) -> Result<MergeReplaySummary, CliDiagnostic> {
    let total_samples: u64 = sources.iter().map(|s| u64::from(s.sample_count)).sum();
    let start_timestamp = sources.iter().map(|s| s.start_timestamp).min().unwrap_or(0);

    let mut interval_examples = Vec::<(PathBuf, u64)>::new();
    for source in sources {
        let sample_interval = source.sample_interval;
        if !interval_examples
            .iter()
            .any(|(_, interval)| *interval == sample_interval)
        {
            interval_examples.push((source.path.clone(), sample_interval));
        }
    }

    if interval_examples.len() > 1 {
        return Err(mixed_sample_interval_diagnostic(&interval_examples));
    }

    Ok(MergeReplaySummary {
        total_samples,
        start_timestamp,
        sample_interval: interval_examples
            .first()
            .map(|(_, interval)| *interval)
            .unwrap_or(0),
    })
}

pub(super) fn preview_with_remainder<T>(
    items: &[T],
    take: usize,
    fmt: impl Fn(&T) -> String,
) -> String {
    let preview = items
        .iter()
        .take(take)
        .map(fmt)
        .collect::<Vec<_>>()
        .join(", ");
    let remaining = items.len().saturating_sub(take);
    if remaining > 0 {
        format!("{preview}, and {remaining} more")
    } else {
        preview
    }
}

fn mixed_sample_interval_diagnostic(examples: &[(PathBuf, u64)]) -> CliDiagnostic {
    let detail = preview_with_remainder(examples, 4, |(path, interval)| {
        format!("{}: {interval} us", path.display())
    });
    CliDiagnostic::error("Chronon can't merge profiles recorded with different sampling intervals.")
        .detail(format!(
            "Merged replay found incompatible intervals: {detail}"
        ))
        .fix("Replay inputs captured with the same `--rate`, or replay them separately.")
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;
    use std::path::Path;

    use chronon_formats::collectors::binary_format::ProfileReader;
    use chronon_formats::collectors::{Collector, ReplaySampleInfo};
    use chronon_unwind::python::stack::ThreadStatus;
    use chronon_unwind::types::FrameList;
    use tempfile::TempDir;

    use super::super::frame_table::build_frame_table;
    use super::super::single::tests::write_binary_spool;
    use super::super::types::{IdentityGroup, MergeReplayOptions, ProcessRank};
    use super::{next_owned_record, replay_merged_sources, run_merge_from_bundle_dir, MergeSource};
    use crate::cli::merge_bundle;
    use crate::cli::OutputFormat;

    #[derive(Default)]
    struct MergeRecordingCollector {
        prepare_calls: Vec<(i32, u64, ThreadStatus)>,
        batches: Vec<(i32, u64, Vec<u64>)>,
    }

    impl Collector for MergeRecordingCollector {
        fn collect(
            &mut self,
            _process_id: i32,
            _thread_id: u64,
            _timestamp_us: u64,
            _frame_list: &FrameList,
            _status: ThreadStatus,
        ) -> std::io::Result<()> {
            Ok(())
        }

        fn snapshot(&mut self, _output: &str) -> std::io::Result<()> {
            Ok(())
        }

        fn finish(self: Box<Self>, _output: &str) -> std::io::Result<()> {
            Ok(())
        }

        fn replay_prepare_sample(
            &mut self,
            process_id: i32,
            _thread_id: u64,
            timestamp_us: u64,
            status: ThreadStatus,
        ) -> std::io::Result<bool> {
            self.prepare_calls.push((process_id, timestamp_us, status));
            Ok(true)
        }

        fn replay_collect_prepared(
            &mut self,
            process_id: i32,
            thread_id: u64,
            _frame_list: &FrameList,
            samples: &[ReplaySampleInfo],
        ) -> std::io::Result<()> {
            self.batches.push((
                process_id,
                thread_id,
                samples.iter().map(|sample| sample.timestamp_us).collect(),
            ));
            Ok(())
        }

        fn sample_count(&self) -> u64 {
            self.batches
                .iter()
                .map(|(_, _, timestamps)| timestamps.len() as u64)
                .sum()
        }
    }

    fn merge_source_from_spool(
        path: &Path,
        process_rank: ProcessRank,
        pid_fallback: i32,
        process_name: Option<&str>,
    ) -> MergeSource {
        let reader = ProfileReader::open(path).expect("open spool");
        let frame_table = build_frame_table(&reader);
        let sample_count = reader.sample_count();
        let start_timestamp = reader.start_timestamp();
        let sample_interval = reader.sample_interval();
        let mut cursor = reader.replay_records();
        let next_record = next_owned_record(&mut cursor)
            .expect("read record")
            .expect("record present");
        drop(reader);
        MergeSource {
            path: path.to_path_buf(),
            sample_count,
            start_timestamp,
            sample_interval,
            frame_table,
            cursor,
            next_record: Some(next_record),
            cached_frame_list: None,
            process_rank,
            identity_group: IdentityGroup(0),
            process_name: process_name.map(ToOwned::to_owned),
            pid_fallback,
            opcode_labels: None,
        }
    }

    fn create_merge_bundle() -> (TempDir, std::path::PathBuf) {
        let temp_dir = TempDir::new().expect("tempdir");
        let bundle_dir = temp_dir.path().join("merged.gecko.json.chronon.d");
        std::fs::create_dir_all(&bundle_dir).expect("create bundle");
        (temp_dir, bundle_dir)
    }

    fn write_bundle_process(
        bundle_dir: &Path,
        pid: i32,
        display_name: &str,
        samples: &[(u64, ThreadStatus, &str)],
    ) {
        let spool_path = merge_bundle::spool_path_for_process(bundle_dir, pid);
        let owned_samples: Vec<_> = samples
            .iter()
            .map(|&(timestamp_us, status, func_name)| {
                (0, pid as u64, timestamp_us, status, func_name)
            })
            .collect();
        write_binary_spool(&spool_path, &owned_samples).expect("write spool");
        merge_bundle::write_process_metadata(
            &spool_path,
            &merge_bundle::ProcessMetadata {
                pid,
                display_name: Some(display_name.to_string()),
            },
        )
        .expect("write process metadata");
    }

    fn finalize_bundle(bundle_dir: &Path) {
        let manifest =
            merge_bundle::build_manifest_from_bundle(bundle_dir, None).expect("build manifest");
        merge_bundle::write_manifest(bundle_dir, &manifest).expect("write manifest");
    }

    #[test]
    fn merged_replay_orders_samples_globally_and_splits_interleaved_repeat_runs() {
        let temp_dir = TempDir::new().expect("tempdir");
        let spool_a = temp_dir.path().join("a.bin");
        let spool_b = temp_dir.path().join("b.bin");
        write_binary_spool(
            &spool_a,
            &[
                (0, 101, 1_001_000, ThreadStatus::HAS_GIL, "parent"),
                (0, 101, 1_001_100, ThreadStatus::HAS_GIL, "parent"),
                (0, 101, 1_003_000, ThreadStatus::HAS_GIL, "parent"),
            ],
        )
        .expect("write spool a");
        write_binary_spool(
            &spool_b,
            &[(0, 202, 1_002_000, ThreadStatus::ON_CPU, "child")],
        )
        .expect("write spool b");

        let mut sources = vec![
            merge_source_from_spool(&spool_a, ProcessRank(0), 101, Some("parent")),
            merge_source_from_spool(&spool_b, ProcessRank(1), 202, Some("child")),
        ];
        let mut collector = MergeRecordingCollector::default();

        replay_merged_sources(
            &mut sources,
            &mut collector,
            &MergeReplayOptions::default(),
            4,
            false,
        )
        .expect("merged replay");

        assert_eq!(
            collector
                .prepare_calls
                .iter()
                .map(|(pid, timestamp, _)| (*pid, *timestamp))
                .collect::<Vec<_>>(),
            vec![
                (101, 1_001_000),
                (101, 1_001_100),
                (202, 1_002_000),
                (101, 1_003_000),
            ]
        );
        assert_eq!(
            collector.batches,
            vec![
                (101, 101, vec![1_001_000, 1_001_100]),
                (202, 202, vec![1_002_000]),
                (101, 101, vec![1_003_000]),
            ]
        );
    }

    #[test]
    fn merged_replay_downsamples_per_process_with_stride() {
        let temp_dir = TempDir::new().expect("tempdir");
        let spool_a = temp_dir.path().join("a.bin");
        let spool_b = temp_dir.path().join("b.bin");
        write_binary_spool(
            &spool_a,
            &[
                (0, 101, 1_001_000, ThreadStatus::HAS_GIL, "parent"),
                (0, 101, 1_001_500, ThreadStatus::HAS_GIL, "parent"),
                (0, 101, 1_002_000, ThreadStatus::HAS_GIL, "parent"),
                (0, 101, 1_002_500, ThreadStatus::HAS_GIL, "parent"),
            ],
        )
        .expect("write spool a");
        write_binary_spool(
            &spool_b,
            &[
                (0, 202, 1_001_100, ThreadStatus::ON_CPU, "child"),
                (0, 202, 1_001_600, ThreadStatus::ON_CPU, "child"),
                (0, 202, 1_002_100, ThreadStatus::ON_CPU, "child"),
            ],
        )
        .expect("write spool b");

        let mut sources = vec![
            merge_source_from_spool(&spool_a, ProcessRank(0), 101, Some("parent")),
            merge_source_from_spool(&spool_b, ProcessRank(1), 202, Some("child")),
        ];
        let mut collector = MergeRecordingCollector::default();

        replay_merged_sources(
            &mut sources,
            &mut collector,
            &MergeReplayOptions {
                downsample_stride: NonZeroUsize::new(2),
                ..Default::default()
            },
            7,
            false,
        )
        .expect("merged replay");

        let collected: Vec<_> = collector
            .batches
            .iter()
            .flat_map(|(pid, _, timestamps)| timestamps.iter().map(|ts| (*pid, *ts)))
            .collect();
        assert_eq!(
            collected,
            vec![
                (101, 1_001_000),
                (202, 1_001_100),
                (101, 1_002_000),
                (202, 1_002_100),
            ]
        );
    }

    #[test]
    fn merged_gecko_threads_include_process_identity() {
        let (_temp_dir, bundle_dir) = create_merge_bundle();
        write_bundle_process(
            &bundle_dir,
            101,
            "parent",
            &[(1_000, ThreadStatus::HAS_GIL, "parent")],
        );
        write_bundle_process(
            &bundle_dir,
            202,
            "child",
            &[(1_500, ThreadStatus::ON_CPU, "child")],
        );
        finalize_bundle(&bundle_dir);

        let output_path = bundle_dir
            .parent()
            .expect("bundle parent")
            .join("merged.gecko.json");
        run_merge_from_bundle_dir(
            &bundle_dir,
            OutputFormat::Gecko,
            &output_path.to_string_lossy(),
            false,
            &MergeReplayOptions::default(),
        );

        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&output_path).expect("read output"))
                .expect("parse output");
        let threads = json["threads"].as_array().expect("threads");
        let identities = threads
            .iter()
            .map(|thread| {
                (
                    thread["pid"].as_str().expect("pid").to_string(),
                    thread["processName"]
                        .as_str()
                        .expect("process name")
                        .to_string(),
                    thread["isMainThread"].as_bool().expect("main thread"),
                )
            })
            .collect::<Vec<_>>();

        assert!(identities.contains(&("101".to_string(), "parent (101)".to_string(), true)));
        assert!(identities.contains(&("202".to_string(), "child (202)".to_string(), true)));
    }
}
