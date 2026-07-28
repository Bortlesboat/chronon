//! Multi-source merged replay.

use std::num::NonZeroU64;
use std::path::{Path, PathBuf};

use colored::Colorize;
use rustc_hash::{FxHashMap, FxHashSet};

use chronon_formats::collectors::binary_format::{ProfileProcessId, ReplayCursor};
use chronon_formats::collectors::{CaptureMetadata, Collector, OpcodeLabels, ProcessCaptureInfo};

use crate::cli::collector_factory;
use crate::cli::merge_bundle::MergeBundle;
use crate::cli::output::{fatal_with, symbols, write_status_line, CliDiagnostic};
use crate::cli::{OutputFormat, PythonVersion, ReplayOutputFormat};

use super::discovery::{discover_merge_sources, MergeSourceInput};
use super::driver::{ReplayDriver, ReplayIdentity, ReplayPolicy, REPLAY_PREPARED_BATCH_LIMIT};
use super::single::finish_replay_output;
use super::types::{
    new_replay_progress_bar, validate_replay_output_path, FrameTable, IdentityGroup,
    MergeReplayOptions, OutputPid, ReplayError,
};

pub(super) struct MergeSource {
    pub(super) path: PathBuf,
    pub(super) sample_count: u32,
    pub(super) start_timestamp: u64,
    pub(super) sample_interval: Option<NonZeroU64>,
    pub(super) python_version: PythonVersion,
    pub(super) frame_table: FrameTable,
    pub(super) cursor: ReplayCursor,
    pub(super) identity_group: IdentityGroup,
    pub(super) process_name: Option<String>,
    pub(super) pid_fallback: i32,
    pub(super) opcode_labels: Option<OpcodeLabels>,
    pub(super) capture_metadata: Option<CaptureMetadata>,
}

#[derive(Debug)]
struct MergeReplaySummary {
    total_samples: u64,
    start_timestamp: u64,
    sample_interval: Option<NonZeroU64>,
    python_version: PythonVersion,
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
    ) -> Result<OutputPid, ReplayError> {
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
                    .ok_or(ReplayError::SyntheticProcessIdsExhausted)?;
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
    let Some(format) = format else {
        fatal_with(
            CliDiagnostic::error("Merged replay requires an output format.")
                .fix("Pass `--format binary`, `--format gecko`, `--format speedscope`, or `--format chrometrace`."),
        )
    };
    let format = if format.supports_merge() {
        format.as_output_format()
    } else {
        fatal_with(
            CliDiagnostic::error("This replay format does not support `--merge`.")
                .detail(format!(
                    "`{}` merged replay currently supports only `binary`, `gecko`, `speedscope`, and `chrometrace`.",
                    format.as_output_format().cli_name()
                ))
                .fix("Pick `-f binary`, `-f gecko`, `-f speedscope`, or `-f chrometrace`."),
        )
    };

    let output = output.unwrap_or_else(|| format.default_filename().to_string());
    let sources = discover_merge_sources(MergeSourceInput::Paths(&inputs), format, opcodes)
        .unwrap_or_else(|err| fatal_with(err));
    let options = MergeReplayOptions {
        downsample_stride: merge_downsample,
        collector: collector_factory::ReplayOptions {
            filter_python_runtime: false,
            gecko_skip_idle: false,
            full_filenames,
            hide_importlib,
            binary_compression: false,
        },
    };

    run_merged_sources(sources, format, &output, &options, "merged replay");
}

pub(crate) fn run_merge_from_bundle(
    bundle: &MergeBundle,
    format: OutputFormat,
    output: &str,
    opcodes: bool,
    options: &MergeReplayOptions,
) -> bool {
    let sources = discover_merge_sources(MergeSourceInput::Bundle(bundle), format, opcodes)
        .unwrap_or_else(|err| fatal_with(err));
    if sources.is_empty() {
        return false;
    }

    write_status_line(format_args!(
        "{} Merging subprocess spools from {}...",
        symbols::BULLET.blue(),
        bundle.dir.display().to_string().cyan().bold()
    ));
    run_merged_sources(sources, format, output, options, "merged subprocess replay");
    true
}

fn run_merged_sources(
    mut sources: Vec<MergeSource>,
    format: OutputFormat,
    output: &str,
    options: &MergeReplayOptions,
    label: &str,
) {
    if !sources.is_empty() {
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
    }

    let collector = merge_replay_core(&mut sources, format, output, options)
        .unwrap_or_else(|err| fatal_with(err));

    finish_replay_output(collector, output, format);
}

/// Fallible bundle merge for live snapshots; errors are returned so sampling can continue.
pub(crate) fn try_merge_bundle_dir(
    dir: &std::path::Path,
    format: OutputFormat,
    output: &str,
    opcodes: bool,
    options: &MergeReplayOptions,
) -> Result<(), CliDiagnostic> {
    let bundle = MergeBundle::load(dir).map_err(|err| {
        CliDiagnostic::error("Chronon couldn't load the live merge bundle.")
            .cause(err.to_string())
            .fix("Check the bundle metadata and spool files, then retry the snapshot.")
    })?;
    let mut sources = discover_merge_sources(MergeSourceInput::Bundle(&bundle), format, opcodes)?;
    let collector = merge_replay_core(&mut sources, format, output, options)?;
    collector.finish(output).map_err(|err| {
        CliDiagnostic::error("Chronon couldn't write the merged snapshot.")
            .cause(err.to_string())
            .fix("Check the output path and available disk space, then retry.")
    })
}

/// Shared collector setup and spool replay for fatal CLI replay and live snapshots.
fn merge_replay_core(
    sources: &mut [MergeSource],
    format: OutputFormat,
    output: &str,
    options: &MergeReplayOptions,
) -> Result<Box<dyn Collector>, CliDiagnostic> {
    if sources.is_empty() {
        return Err(
            CliDiagnostic::error("Chronon couldn't find any replayable binary inputs to merge.")
                .detail("`--merge` only operates on Chronon's own binary spools (`.bin` / `.chronon`); other profilers' outputs (gecko, speedscope, cpuprofile) cannot be merged.")
                .fix("Pass one or more `.bin`/`.chronon` files, or a directory containing them. If you used a shell glob, double-check that it actually matched any files."),
        );
    }
    validate_replay_output_path(
        Path::new(output),
        sources.iter().map(|source| source.path.as_path()),
    )?;

    let summary = summarize_merged_sources(sources, format)?;
    let mut collector = collector_factory::build_replay_collector_with_options(
        format,
        output,
        summary.start_timestamp,
        merged_replay_sample_interval(format, summary.sample_interval, options),
        summary.python_version,
        sources
            .first()
            .and_then(|source| source.opcode_labels.clone()),
        &options.collector,
    )
    .map_err(|err| {
        CliDiagnostic::error("Chronon couldn't create the requested replay output collector.")
            .cause(err.to_string())
            .fix("Check the requested format and output path, then retry.")
    })?;
    // Assign every source's output pid up front so the merged metadata — the
    // sole source of process display names — can be seeded before replay. The
    // streaming formats (chrometrace especially) emit a process's name lazily on
    // its first sample, so the names must already be in place when replay starts.
    let mut identity_namespaces = MergeIdentityNamespaces::new(sources);
    let merged_metadata = merge_capture_metadata(sources, &mut identity_namespaces);
    if !merged_metadata.is_empty() {
        collector.set_capture_metadata(&merged_metadata);
    }

    replay_merged_sources(
        sources,
        collector.as_mut(),
        options,
        summary.total_samples,
        &mut identity_namespaces,
    )
    .map_err(|err| {
        CliDiagnostic::error(
            "Chronon couldn't replay the merged profile into the requested output format.",
        )
        .cause(err.to_string())
        .fix("The input profiles may be truncated, corrupted, or incompatible with the selected output format.")
    })?;

    Ok(collector)
}

/// Assemble one [`CaptureMetadata`] from every source, assigning each process's
/// output pid through the identity namespaces.
///
/// This runs before replay and populates `identity_namespaces` so replay reuses
/// the same pid assignments — the merged metadata is the only source of process
/// display names, and streaming formats need those names seeded before the first
/// sample. Each source carries a single process whose metadata pid matches the
/// pid in its samples, so pre-mapping here lines up exactly with replay.
///
/// Labels live on the processes, so a merge is just a concatenation: each
/// process keeps its own labels and nothing has to be reconciled at the top
/// level. Pre-metadata (version-3) profiles have no embedded metadata; a minimal
/// process is synthesized from the source's display name so its name still
/// survives the merge instead of degrading to `Process <pid>`.
///
/// The profiler version is kept only when every input reports the same version.
/// A merge across different versions, or with an input that has no metadata,
/// has no single version to report, so it is dropped rather than picked
/// arbitrarily. Subprocess merges share the executable, so they always agree.
fn merge_capture_metadata(
    sources: &[MergeSource],
    identity_namespaces: &mut MergeIdentityNamespaces,
) -> CaptureMetadata {
    let mut processes = Vec::new();
    let profiler_version = agreed_profiler_version(sources.iter().map(|source| {
        source
            .capture_metadata
            .as_ref()
            .and_then(|metadata| metadata.profiler_version.as_deref())
    }));

    for source in sources {
        match &source.capture_metadata {
            Some(metadata) => {
                for process in &metadata.processes {
                    // A pid too large for i32 can't be mapped; skip it rather
                    // than aliasing it onto the pid -1 sentinel.
                    let Ok(raw_pid) = i32::try_from(process.pid) else {
                        continue;
                    };
                    let mut remapped = process.clone();
                    remapped.pid = mapped_output_pid(identity_namespaces, source, raw_pid);
                    processes.push(remapped);
                }
            }
            // Version-3 profile: no embedded metadata. Preserve the display name
            // by synthesizing a minimal process for it.
            None => {
                let Some(name) = source.process_name.clone() else {
                    continue;
                };
                processes.push(ProcessCaptureInfo {
                    pid: mapped_output_pid(identity_namespaces, source, source.pid_fallback),
                    name: Some(name),
                    ..ProcessCaptureInfo::default()
                });
            }
        }
    }

    CaptureMetadata {
        profiler_version,
        processes,
    }
}

fn agreed_profiler_version<'a>(
    mut versions: impl Iterator<Item = Option<&'a str>>,
) -> Option<String> {
    let first = versions.next().flatten()?;
    versions
        .all(|version| version == Some(first))
        .then(|| first.to_string())
}

/// Map a source-local pid to its merged-output pid, panicking only if the result
/// somehow doesn't fit in `u32` (output pids are either the raw pid or a
/// descending synthetic pid, both well within range).
fn mapped_output_pid(
    identity_namespaces: &mut MergeIdentityNamespaces,
    source: &MergeSource,
    raw_pid: i32,
) -> u32 {
    let output_pid = identity_namespaces
        .maybe_map_pid(source.identity_group, raw_pid)
        .expect("merged metadata pid mapping cannot exhaust synthetic pids before replay");
    u32::try_from(*output_pid).expect("output pid fits in u32")
}

pub(super) fn replay_merged_sources(
    sources: &mut [MergeSource],
    collector: &mut dyn Collector,
    options: &MergeReplayOptions,
    total_samples: u64,
    identity_namespaces: &mut MergeIdentityNamespaces,
) -> Result<(), ReplayError> {
    debug_assert!(
        {
            let mut seen = FxHashSet::default();
            sources
                .iter()
                .all(|source| seen.insert((source.identity_group, source.pid_fallback)))
        },
        "merged replay sources must map to disjoint (identity group, pid) buckets; \
         concat replay relies on each (pid, thread) being fed by a single spool",
    );

    let pb = new_replay_progress_bar(total_samples);
    let mut downsample_counters = FxHashMap::<OutputPid, usize>::default();
    let mut driver = ReplayDriver::new(collector, Some(&pb), REPLAY_PREPARED_BATCH_LIMIT);

    // Concat replay: drain each source spool fully, one after another, rather
    // than weaving them by global timestamp. Each merged output `(pid, thread)`
    // bucket is fed by exactly one source — every spool carries a single PID and
    // `MergeIdentityNamespaces` rewrites PIDs that collide across inputs to
    // distinct synthetic PIDs — and every collector keeps only per-thread
    // ordered state (gecko/speedscope delta weights, chrometrace B/E nesting).
    // Sequential draining therefore preserves the per-thread monotonic
    // timestamps each format needs; the Chrome Trace format explicitly allows
    // B/E events from different threads to be globally out of order.
    for source in sources.iter_mut() {
        driver
            .collector_mut()
            .set_opcode_labels(source.opcode_labels.clone());
        let mut policy = MergedReplayPolicy {
            identity_group: source.identity_group,
            downsample_stride: options.downsample_stride,
            downsample_counters: &mut downsample_counters,
            identity_namespaces: &mut *identity_namespaces,
        };
        driver.run(&mut source.cursor, &source.frame_table, &mut policy)?;
    }

    driver.flush_progress();
    drop(driver);
    pb.finish_and_clear();
    Ok(())
}

fn merged_replay_sample_interval(
    format: OutputFormat,
    sample_interval: Option<NonZeroU64>,
    options: &MergeReplayOptions,
) -> Option<NonZeroU64> {
    match (format, options.downsample_stride) {
        (OutputFormat::Speedscope | OutputFormat::Binary, Some(stride)) => sample_interval
            .and_then(|interval| {
                NonZeroU64::new(interval.get().saturating_mul(stride.get() as u64))
            }),
        _ => sample_interval,
    }
}

struct MergedReplayPolicy<'a> {
    identity_group: IdentityGroup,
    downsample_stride: Option<std::num::NonZeroUsize>,
    downsample_counters: &'a mut FxHashMap<OutputPid, usize>,
    identity_namespaces: &'a mut MergeIdentityNamespaces,
}

impl ReplayPolicy for MergedReplayPolicy<'_> {
    fn map_identity(
        &mut self,
        process_id: ProfileProcessId,
        thread_id: chronon::NativeThreadId,
    ) -> Result<ReplayIdentity, ReplayError> {
        let raw_pid = process_id.as_i32();
        let output_pid = self
            .identity_namespaces
            .maybe_map_pid(self.identity_group, raw_pid)?;
        Ok(ReplayIdentity {
            process_id: *output_pid,
            thread_id: merged_effective_thread_id(raw_pid, thread_id.as_u64(), output_pid),
        })
    }

    fn retain_prepared_sample(&mut self, identity: ReplayIdentity) -> bool {
        let Some(stride) = self.downsample_stride else {
            return true;
        };
        let counter = self
            .downsample_counters
            .entry(OutputPid(identity.process_id))
            .or_default();
        let retain = (*counter).is_multiple_of(stride.get());
        *counter = counter.saturating_add(1);
        retain
    }
}

fn merged_effective_thread_id(raw_pid: i32, thread_id: u64, output_pid: OutputPid) -> u64 {
    if raw_pid > 0 && thread_id == u64::from(raw_pid as u32) && *output_pid != raw_pid {
        return u64::from(*output_pid as u32);
    }
    thread_id
}

fn summarize_merged_sources(
    sources: &[MergeSource],
    format: OutputFormat,
) -> Result<MergeReplaySummary, CliDiagnostic> {
    let Some(first_source) = sources.first() else {
        return Err(
            CliDiagnostic::error("No profile sources were available to merge.")
                .fix("Add at least one valid profile to the merge bundle and retry."),
        );
    };
    let start_timestamp = sources
        .iter()
        .map(|source| source.start_timestamp)
        .min()
        .unwrap_or(first_source.start_timestamp);
    let total_samples: u64 = sources.iter().map(|s| u64::from(s.sample_count)).sum();

    let interval_examples = distinct_source_values(sources, |source| source.sample_interval);

    if interval_examples.len() > 1 {
        return Err(mixed_sample_interval_diagnostic(&interval_examples));
    }

    let sample_interval = first_source.sample_interval;

    if matches!(format, OutputFormat::Binary) {
        let version_examples = distinct_source_values(sources, |source| source.python_version);
        if version_examples.len() > 1 {
            return Err(mixed_python_version_diagnostic(&version_examples));
        }
    }

    Ok(MergeReplaySummary {
        total_samples,
        start_timestamp,
        sample_interval,
        python_version: first_source.python_version,
    })
}

fn distinct_source_values<T: Copy + Eq + std::hash::Hash>(
    sources: &[MergeSource],
    value: impl Fn(&MergeSource) -> T,
) -> Vec<(PathBuf, T)> {
    let mut seen = FxHashSet::default();
    let mut examples = Vec::<(PathBuf, T)>::new();
    for source in sources {
        let value = value(source);
        if seen.insert(value) {
            examples.push((source.path.clone(), value));
        }
    }
    examples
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

fn mixed_sample_interval_diagnostic(examples: &[(PathBuf, Option<NonZeroU64>)]) -> CliDiagnostic {
    let detail = preview_with_remainder(examples, 4, |(path, interval)| {
        let interval =
            interval.map_or_else(|| "unspecified".to_string(), |value| format!("{value} us"));
        format!("{}: {interval}", path.display())
    });
    CliDiagnostic::error("Chronon can't merge profiles recorded with different sampling intervals.")
        .detail(format!(
            "Merged replay found incompatible intervals: {detail}"
        ))
        .fix("Replay inputs captured with the same `--rate`, or replay them separately.")
}

pub(super) fn mixed_python_version_diagnostic(
    examples: &[(PathBuf, PythonVersion)],
) -> CliDiagnostic {
    let detail = preview_with_remainder(examples, 4, |(path, version)| {
        format!("{}: {version}", path.display())
    });
    CliDiagnostic::error(
        "Chronon can't merge profiles from different Python versions into a single `-f binary` output.",
    )
    .detail(format!(
        "The binary format header stores one Python version, but the inputs disagree: {detail}"
    ))
    .fix("Merge to `-f gecko`, `-f speedscope`, or `-f chrometrace` (which tolerate mixed versions), or merge only same-version inputs to binary.")
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;
    use std::path::Path;

    use chronon_formats::collectors::binary_format::{LendingIterator, ProfileReader};
    use chronon_formats::collectors::{
        CaptureMetadata, Collector, ProcessCaptureInfo, ReplaySampleInfo,
    };
    use chronon_unwind::python::stack::ThreadStatus;
    use chronon_unwind::types::FrameList;
    use tempfile::TempDir;

    use super::super::discovery::{discover_merge_sources, MergeSourceInput};
    use super::super::frame_table::build_frame_table;
    use super::super::single::{
        finish_replay_output, replay_with_collector_hidden,
        tests::{write_binary_spool, write_binary_spool_with_metadata},
    };
    use super::super::types::{IdentityGroup, MergeReplayOptions};
    use super::{
        merge_capture_metadata, merge_replay_core, replay_merged_sources, run_merge_from_bundle,
        summarize_merged_sources, MergeIdentityNamespaces, MergeSource,
    };

    #[test]
    fn merged_summary_rejects_empty_sources() {
        assert!(summarize_merged_sources(&[], OutputFormat::Gecko).is_err());
    }
    use crate::cli::merge_bundle;
    use crate::cli::{OutputFormat, PythonVersion};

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
        pid_fallback: i32,
        process_name: Option<&str>,
    ) -> MergeSource {
        let reader = ProfileReader::open(path).expect("open spool");
        let frame_table = build_frame_table(&reader).expect("build frame table");
        let sample_count = reader.sample_count();
        let start_timestamp = reader.start_timestamp();
        let sample_interval = reader.sample_interval();
        let python_version = reader.python_version().into();
        let capture_metadata = reader.capture_metadata().cloned();
        let cursor = reader.replay_records().expect("open replay stream");
        drop(reader);
        MergeSource {
            path: path.to_path_buf(),
            sample_count,
            start_timestamp,
            sample_interval,
            python_version,
            frame_table,
            cursor,
            identity_group: IdentityGroup(0),
            process_name: process_name.map(ToOwned::to_owned),
            pid_fallback,
            opcode_labels: None,
            capture_metadata,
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
        let owned_samples: Vec<_> = samples
            .iter()
            .map(|&(timestamp_us, status, func_name)| {
                (pid, pid as u64, timestamp_us, status, func_name)
            })
            .collect();
        write_bundle_spool(bundle_dir, pid, display_name, &owned_samples);
    }

    fn write_bundle_spool(
        bundle_dir: &Path,
        pid: i32,
        display_name: &str,
        samples: &[(i32, u64, u64, ThreadStatus, &str)],
    ) {
        let spool_path = merge_bundle::spool_path_for_process(bundle_dir, pid);
        write_binary_spool(&spool_path, samples).expect("write spool");
        merge_bundle::write_process_metadata(
            &spool_path,
            &merge_bundle::ProcessMetadata {
                pid,
                display_name: Some(display_name.to_string()),
            },
        )
        .expect("write process metadata");
    }

    fn finalize_bundle(bundle_dir: &Path) -> merge_bundle::MergeBundle {
        let manifest =
            merge_bundle::build_manifest_from_bundle(bundle_dir, None).expect("build manifest");
        merge_bundle::write_manifest(bundle_dir, &manifest).expect("write manifest");
        merge_bundle::MergeBundle {
            dir: bundle_dir.to_path_buf(),
            manifest,
        }
    }

    #[test]
    fn merged_replay_concatenates_sources_preserving_per_thread_order() {
        let temp_dir = TempDir::new().expect("tempdir");
        let spool_a = temp_dir.path().join("a.bin");
        let spool_b = temp_dir.path().join("b.bin");
        write_binary_spool(
            &spool_a,
            &[
                (101, 101, 1_001_000, ThreadStatus::HAS_GIL, "parent"),
                (101, 101, 1_001_100, ThreadStatus::HAS_GIL, "parent"),
                (101, 101, 1_003_000, ThreadStatus::HAS_GIL, "parent"),
            ],
        )
        .expect("write spool a");
        write_binary_spool(
            &spool_b,
            &[(202, 202, 1_002_000, ThreadStatus::ON_CPU, "child")],
        )
        .expect("write spool b");

        let mut sources = vec![
            merge_source_from_spool(&spool_a, 101, Some("parent")),
            merge_source_from_spool(&spool_b, 202, Some("child")),
        ];
        let mut collector = MergeRecordingCollector::default();

        let mut namespaces = MergeIdentityNamespaces::new(&sources);
        replay_merged_sources(
            &mut sources,
            &mut collector,
            &MergeReplayOptions::default(),
            4,
            &mut namespaces,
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
                (101, 1_003_000),
                (202, 1_002_000),
            ]
        );
        assert_eq!(
            collector
                .batches
                .iter()
                .flat_map(|(pid, thread, timestamps)| {
                    timestamps
                        .iter()
                        .map(|timestamp| (*pid, *thread, *timestamp))
                })
                .collect::<Vec<_>>(),
            vec![
                (101, 101, 1_001_000),
                (101, 101, 1_001_100),
                (101, 101, 1_003_000),
                (202, 202, 1_002_000),
            ]
        );
    }

    #[test]
    fn single_and_merged_replay_share_record_ingestion() {
        let temp_dir = TempDir::new().expect("tempdir");
        let spool = temp_dir.path().join("shared.bin");
        write_binary_spool(
            &spool,
            &[
                (101, 101, 1_001_000, ThreadStatus::HAS_GIL, "shared"),
                (101, 101, 1_002_000, ThreadStatus::empty(), "shared"),
                (101, 101, 1_003_000, ThreadStatus::ON_CPU, "shared"),
            ],
        )
        .expect("write spool");

        let reader = ProfileReader::open(&spool).expect("open spool");
        let frame_table = build_frame_table(&reader).expect("build frame table");
        let mut single = MergeRecordingCollector::default();
        replay_with_collector_hidden(&reader, &frame_table, &mut single).expect("single replay");

        let mut sources = vec![merge_source_from_spool(&spool, 101, None)];
        let mut merged = MergeRecordingCollector::default();
        let mut namespaces = MergeIdentityNamespaces::new(&sources);
        replay_merged_sources(
            &mut sources,
            &mut merged,
            &MergeReplayOptions::default(),
            3,
            &mut namespaces,
        )
        .expect("merged replay");

        assert_eq!(single.prepare_calls, merged.prepare_calls);
        assert_eq!(
            single.batches,
            vec![
                (101, 101, vec![1_001_000]),
                (101, 101, vec![1_002_000, 1_003_000]),
            ]
        );
        assert_eq!(single.batches, merged.batches);
    }

    #[test]
    fn merged_replay_downsamples_per_process_with_stride() {
        let temp_dir = TempDir::new().expect("tempdir");
        let spool_a = temp_dir.path().join("a.bin");
        let spool_b = temp_dir.path().join("b.bin");
        write_binary_spool(
            &spool_a,
            &[
                (101, 101, 1_001_000, ThreadStatus::HAS_GIL, "parent"),
                (101, 101, 1_001_500, ThreadStatus::HAS_GIL, "parent"),
                (101, 101, 1_002_000, ThreadStatus::HAS_GIL, "parent"),
                (101, 101, 1_002_500, ThreadStatus::HAS_GIL, "parent"),
            ],
        )
        .expect("write spool a");
        write_binary_spool(
            &spool_b,
            &[
                (202, 202, 1_001_100, ThreadStatus::ON_CPU, "child"),
                (202, 202, 1_001_600, ThreadStatus::ON_CPU, "child"),
                (202, 202, 1_002_100, ThreadStatus::ON_CPU, "child"),
            ],
        )
        .expect("write spool b");

        let mut sources = vec![
            merge_source_from_spool(&spool_a, 101, Some("parent")),
            merge_source_from_spool(&spool_b, 202, Some("child")),
        ];
        let mut collector = MergeRecordingCollector::default();

        let mut namespaces = MergeIdentityNamespaces::new(&sources);
        replay_merged_sources(
            &mut sources,
            &mut collector,
            &MergeReplayOptions {
                downsample_stride: NonZeroUsize::new(2),
                ..Default::default()
            },
            7,
            &mut namespaces,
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
                (101, 1_002_000),
                (202, 1_001_100),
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
        let bundle = finalize_bundle(&bundle_dir);

        let output_path = bundle_dir
            .parent()
            .expect("bundle parent")
            .join("merged.gecko.json");
        assert!(run_merge_from_bundle(
            &bundle,
            OutputFormat::Gecko,
            &output_path.to_string_lossy(),
            false,
            &MergeReplayOptions::default(),
        ));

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

    #[test]
    fn in_memory_bundle_skips_merge_when_every_spool_is_empty() {
        let (_temp_dir, bundle_dir) = create_merge_bundle();
        write_bundle_process(&bundle_dir, 101, "parent", &[]);
        let bundle = finalize_bundle(&bundle_dir);
        let output_path = bundle_dir
            .parent()
            .expect("bundle parent")
            .join("merged.gecko.json");

        assert!(!run_merge_from_bundle(
            &bundle,
            OutputFormat::Gecko,
            &output_path.to_string_lossy(),
            false,
            &MergeReplayOptions::default(),
        ));
        assert!(!output_path.exists());
    }

    fn binary_output_samples(path: &Path) -> Vec<(u32, u64, u64)> {
        let reader = ProfileReader::open(path).expect("open merged binary");
        let mut cursor = reader.samples().expect("open sample stream");
        let mut samples = Vec::new();
        while let Some(sample) = cursor.next() {
            let sample = sample.expect("read sample");
            samples.push((
                sample.process_id.as_u32(),
                sample.thread_id.as_u64(),
                sample.timestamp_us,
            ));
        }
        samples
    }

    #[test]
    fn merged_binary_output_roundtrips_all_processes() {
        let (_temp_dir, bundle_dir) = create_merge_bundle();
        write_bundle_process(
            &bundle_dir,
            101,
            "parent",
            &[
                (1_000, ThreadStatus::HAS_GIL, "parent"),
                (2_000, ThreadStatus::HAS_GIL, "parent"),
            ],
        );
        write_bundle_process(
            &bundle_dir,
            202,
            "child",
            &[(1_500, ThreadStatus::ON_CPU, "child")],
        );
        let bundle = finalize_bundle(&bundle_dir);

        let output_path = bundle_dir
            .parent()
            .expect("bundle parent")
            .join("merged.bin");
        assert!(run_merge_from_bundle(
            &bundle,
            OutputFormat::Binary,
            &output_path.to_string_lossy(),
            false,
            &MergeReplayOptions::default(),
        ));

        let reader = ProfileReader::open(&output_path).expect("open merged binary");
        assert_eq!(reader.sample_count(), 3);
        let identities: Vec<_> = binary_output_samples(&output_path)
            .into_iter()
            .map(|(pid, thread_id, _)| (pid, thread_id))
            .collect();
        assert_eq!(identities, vec![(101, 101), (101, 101), (202, 202)]);
    }

    #[test]
    fn merged_binary_downsample_scales_header_interval() {
        let (_temp_dir, bundle_dir) = create_merge_bundle();
        write_bundle_process(
            &bundle_dir,
            101,
            "parent",
            &[
                (1_001_000, ThreadStatus::HAS_GIL, "parent"),
                (1_002_000, ThreadStatus::HAS_GIL, "parent"),
                (1_003_000, ThreadStatus::HAS_GIL, "parent"),
            ],
        );
        let bundle = finalize_bundle(&bundle_dir);

        let output_path = bundle_dir
            .parent()
            .expect("bundle parent")
            .join("downsampled.bin");
        assert!(run_merge_from_bundle(
            &bundle,
            OutputFormat::Binary,
            &output_path.to_string_lossy(),
            false,
            &MergeReplayOptions {
                downsample_stride: NonZeroUsize::new(2),
                ..MergeReplayOptions::default()
            },
        ));

        let reader = ProfileReader::open(output_path).expect("open downsampled binary");
        assert_eq!(
            reader.sample_interval().map(|interval| interval.get()),
            Some(2_000)
        );
    }

    #[test]
    fn merged_binary_preserves_per_thread_timestamps_when_sources_interleave() {
        let (_temp_dir, bundle_dir) = create_merge_bundle();
        write_bundle_spool(
            &bundle_dir,
            101,
            "parent",
            &[
                (101, 101, 1_001_000, ThreadStatus::HAS_GIL, "parent-a"),
                (101, 111, 1_001_250, ThreadStatus::ON_CPU, "parent-b"),
                (101, 101, 1_002_000, ThreadStatus::HAS_GIL, "parent-a"),
                (101, 111, 1_002_250, ThreadStatus::ON_CPU, "parent-b"),
            ],
        );
        write_bundle_process(
            &bundle_dir,
            202,
            "child",
            &[
                (1_001_500, ThreadStatus::ON_CPU, "child"),
                (1_002_500, ThreadStatus::ON_CPU, "child"),
            ],
        );
        let bundle = finalize_bundle(&bundle_dir);

        let output_path = bundle_dir.parent().expect("bundle parent").join("iv.bin");
        assert!(run_merge_from_bundle(
            &bundle,
            OutputFormat::Binary,
            &output_path.to_string_lossy(),
            false,
            &MergeReplayOptions::default(),
        ));

        let mut by_thread: std::collections::BTreeMap<(u32, u64), Vec<u64>> =
            std::collections::BTreeMap::new();
        for (pid, thread, ts) in binary_output_samples(&output_path) {
            by_thread.entry((pid, thread)).or_default().push(ts);
        }
        assert_eq!(
            by_thread,
            std::collections::BTreeMap::from([
                ((101, 101), vec![1_001_000, 1_002_000]),
                ((101, 111), vec![1_001_250, 1_002_250]),
                ((202, 202), vec![1_001_500, 1_002_500]),
            ])
        );
    }

    #[test]
    fn merged_binary_refuses_mixed_python_versions() {
        let temp_dir = TempDir::new().expect("tempdir");
        let spool_a = temp_dir.path().join("a.bin");
        let spool_b = temp_dir.path().join("b.bin");
        write_binary_spool(&spool_a, &[(101, 101, 1_000, ThreadStatus::HAS_GIL, "a")])
            .expect("write spool a");
        write_binary_spool(&spool_b, &[(202, 202, 1_000, ThreadStatus::ON_CPU, "b")])
            .expect("write spool b");

        let mut sources = vec![
            merge_source_from_spool(&spool_a, 101, Some("a")),
            merge_source_from_spool(&spool_b, 202, Some("b")),
        ];
        sources[1].python_version = PythonVersion::from((3, 12, 0));

        let error = summarize_merged_sources(&sources, OutputFormat::Binary)
            .expect_err("mixed Python versions must be rejected for binary output");
        assert_eq!(
            error.to_string(),
            "Chronon can't merge profiles from different Python versions into a single `-f binary` output."
        );
    }

    fn metadata_with(pid: u32, labels: &[(&str, &str)]) -> CaptureMetadata {
        CaptureMetadata {
            profiler_version: Some("9.9.9".to_string()),
            processes: vec![ProcessCaptureInfo {
                pid,
                host: Some("host".to_string()),
                user: Some("user".to_string()),
                command_line: Some(format!("python3 rank{pid}.py")),
                name: Some("python3".to_string()),
                labels: labels
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            }],
        }
    }

    #[test]
    fn merge_keeps_each_process_labels_on_remapped_pids() {
        let temp_dir = TempDir::new().expect("tempdir");
        let spool_a = temp_dir.path().join("a.bin");
        let spool_b = temp_dir.path().join("b.bin");
        write_binary_spool(&spool_a, &[(101, 101, 1_000, ThreadStatus::HAS_GIL, "a")])
            .expect("write spool a");
        write_binary_spool(&spool_b, &[(202, 202, 1_000, ThreadStatus::ON_CPU, "b")])
            .expect("write spool b");

        let mut source_a = merge_source_from_spool(&spool_a, 101, Some("a"));
        source_a.identity_group = IdentityGroup(0);
        source_a.capture_metadata = Some(metadata_with(101, &[("rank", "0")]));
        let mut source_b = merge_source_from_spool(&spool_b, 202, Some("b"));
        source_b.identity_group = IdentityGroup(1);
        source_b.capture_metadata = Some(metadata_with(202, &[("rank", "1")]));
        let sources = vec![source_a, source_b];

        // Two identity groups → namespaces enabled; merge_capture_metadata
        // assigns both output pids as it walks the sources.
        let mut namespaces = MergeIdentityNamespaces::new(&sources);
        let merged = merge_capture_metadata(&sources, &mut namespaces);
        let out_a = *namespaces.maybe_map_pid(IdentityGroup(0), 101).unwrap();
        let out_b = *namespaces.maybe_map_pid(IdentityGroup(1), 202).unwrap();

        // Distinct output pids, each keeping its own rank label.
        assert_ne!(*out_a, *out_b);
        let rank_for = |pid: i32| {
            merged
                .processes
                .iter()
                .find(|p| p.pid == pid as u32)
                .and_then(|p| p.labels.iter().find(|(k, _)| k == "rank"))
                .map(|(_, v)| v.clone())
        };
        assert_eq!(rank_for(*out_a).as_deref(), Some("0"));
        assert_eq!(rank_for(*out_b).as_deref(), Some("1"));
    }

    fn agreed_version(versions: &[Option<&str>]) -> Option<String> {
        super::agreed_profiler_version(versions.iter().copied())
    }

    #[test]
    fn merged_profiler_version_kept_only_when_all_inputs_agree() {
        assert_eq!(
            agreed_version(&[Some("9.9.9"), Some("9.9.9")]).as_deref(),
            Some("9.9.9")
        );
        assert_eq!(agreed_version(&[Some("9.9.9"), Some("8.8.8")]), None);
        assert_eq!(agreed_version(&[Some("9.9.9"), None]), None);
        assert_eq!(agreed_version(&[None, None]), None);
        assert_eq!(agreed_version(&[]), None);
    }

    #[test]
    fn merged_profiler_version_is_omitted_when_a_source_has_no_metadata() {
        let temp_dir = TempDir::new().expect("tempdir");
        let spool_a = temp_dir.path().join("with_metadata.bin");
        let spool_b = temp_dir.path().join("without_metadata.bin");
        write_binary_spool(&spool_a, &[(101, 101, 1_000, ThreadStatus::HAS_GIL, "a")])
            .expect("write spool a");
        write_binary_spool(&spool_b, &[(202, 202, 1_000, ThreadStatus::ON_CPU, "b")])
            .expect("write spool b");

        let mut source_a = merge_source_from_spool(&spool_a, 101, None);
        source_a.capture_metadata = Some(metadata_with(101, &[]));
        let source_b = merge_source_from_spool(&spool_b, 202, None);
        let sources = vec![source_a, source_b];
        let mut namespaces = MergeIdentityNamespaces::new(&sources);

        assert_eq!(
            merge_capture_metadata(&sources, &mut namespaces).profiler_version,
            None
        );
    }

    #[test]
    fn merged_binary_output_carries_capture_metadata() {
        let temp_dir = TempDir::new().expect("tempdir");
        let spool_a = temp_dir.path().join("rank0.bin");
        let spool_b = temp_dir.path().join("rank1.bin");
        write_binary_spool_with_metadata(
            &spool_a,
            &[(101, 101, 1_000, ThreadStatus::HAS_GIL, "a")],
            Some(&metadata_with(101, &[("rank", "0")])),
        )
        .expect("write spool a");
        write_binary_spool_with_metadata(
            &spool_b,
            &[(202, 202, 1_000, ThreadStatus::ON_CPU, "b")],
            Some(&metadata_with(202, &[("rank", "1")])),
        )
        .expect("write spool b");

        let output = temp_dir.path().join("merged.bin");
        let inputs = vec![
            spool_a.to_string_lossy().into_owned(),
            spool_b.to_string_lossy().into_owned(),
        ];
        let mut sources = discover_merge_sources(
            MergeSourceInput::Paths(&inputs),
            OutputFormat::Binary,
            false,
        )
        .expect("discover sources");
        let options = MergeReplayOptions::default();
        let collector = merge_replay_core(
            &mut sources,
            OutputFormat::Binary,
            &output.to_string_lossy(),
            &options,
        )
        .expect("merge replay");
        finish_replay_output(collector, &output.to_string_lossy(), OutputFormat::Binary);

        let reader = ProfileReader::open(&output).expect("open merged binary");
        let metadata = reader.capture_metadata().expect("merged metadata present");
        let ranks: Vec<_> = metadata
            .processes
            .iter()
            .filter_map(|p| {
                p.labels
                    .iter()
                    .find(|(k, _)| k == "rank")
                    .map(|(_, v)| v.clone())
            })
            .collect();
        assert!(ranks.contains(&"0".to_string()));
        assert!(ranks.contains(&"1".to_string()));
    }
}
