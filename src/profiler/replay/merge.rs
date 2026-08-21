//! Multi-source replay transformations independent of CLI presentation.

use std::io;
use std::num::{NonZeroU64, NonZeroUsize};
use std::path::{Path, PathBuf};

use rustc_hash::{FxHashMap, FxHashSet};

use chronon_formats::collectors::binary_format::{ProfileProcessId, ReplayCursor};
use chronon_formats::collectors::{CaptureMetadata, Collector, OpcodeLabels, ProcessCaptureInfo};

use crate::profiler::bundle::MergeBundle;
use crate::profiler::collector::{self, CollectorFormat};
use crate::profiler::PythonVersion;

use super::{
    discover_merge_sources, FrameTable, IdentityGroup, MergeDiscoveryError, MergeReplayOptions,
    MergeSourceInput, OutputPid, ReplayDriver, ReplayError, ReplayIdentity, ReplayPolicy,
    REPLAY_PREPARED_BATCH_LIMIT,
};

#[derive(Debug)]
pub(crate) struct MergeReplaySummary {
    pub(crate) total_samples: u64,
    pub(crate) start_timestamp: u64,
    pub(crate) sample_interval: Option<NonZeroU64>,
    pub(crate) python_version: PythonVersion,
}

pub(crate) trait MergeReplayProgress {
    fn begin(&mut self, total_samples: u64);
    fn advance(&mut self, count: u64);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MergeBundleOutcome {
    Written,
    Empty,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ReplayOutputError {
    #[error("could not inspect replay path {}", path.display())]
    OutputIdentity {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("replay output {} refers to input {}", output.display(), input.display())]
    WouldOverwriteInput { output: PathBuf, input: PathBuf },
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum MergeWorkflowError {
    #[error("No profile sources were available to merge.")]
    NoSources,
    #[error(transparent)]
    Output(#[from] ReplayOutputError),
    #[error("merge inputs use different sampling intervals")]
    MixedSampleIntervals(Vec<(PathBuf, Option<NonZeroU64>)>),
    #[error("binary merge inputs use different Python versions")]
    MixedPythonVersions(Vec<(PathBuf, PythonVersion)>),
    #[error("could not create replay collector: {0}")]
    Collector(#[source] io::Error),
    #[error(transparent)]
    Replay(#[from] ReplayError),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum BundleReplayError {
    #[error("could not load merge bundle: {0}")]
    Load(#[source] io::Error),
    #[error(transparent)]
    Discovery(#[from] MergeDiscoveryError),
    #[error(transparent)]
    Workflow(#[from] MergeWorkflowError),
}

pub(crate) fn prepare_bundle_replay<P: MergeReplayProgress>(
    directory: &Path,
    format: CollectorFormat,
    output: &str,
    opcodes: bool,
    options: &MergeReplayOptions,
    on_warning: &mut impl FnMut(&str),
    progress: &mut P,
) -> Result<Box<dyn Collector>, BundleReplayError> {
    let bundle = MergeBundle::load(directory).map_err(BundleReplayError::Load)?;
    let mut sources = discover_merge_sources(
        MergeSourceInput::Bundle(&bundle),
        format,
        opcodes,
        on_warning,
    )?;
    build_merged_replay(&mut sources, format, output, options, progress).map_err(Into::into)
}

pub(crate) fn build_merged_replay<P: MergeReplayProgress>(
    sources: &mut [MergeSource],
    format: CollectorFormat,
    output: &str,
    options: &MergeReplayOptions,
    progress: &mut P,
) -> Result<Box<dyn Collector>, MergeWorkflowError> {
    if sources.is_empty() {
        return Err(MergeWorkflowError::NoSources);
    }
    validate_replay_output_path(
        Path::new(output),
        sources.iter().map(|source| source.path.as_path()),
    )?;
    let summary = summarize_merged_sources(sources, format)?;
    let mut collector = collector::build_replay_collector_with_options(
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
    .map_err(MergeWorkflowError::Collector)?;

    let mut identity_namespaces = MergeIdentityNamespaces::new(sources);
    let merged_metadata = merge_capture_metadata(sources, &mut identity_namespaces);
    if !merged_metadata.is_empty() {
        collector.set_capture_metadata(&merged_metadata);
    }
    progress.begin(summary.total_samples);
    let mut advance_progress = |count| progress.advance(count);
    replay_merged_sources(
        sources,
        collector.as_mut(),
        options.downsample_stride,
        &mut advance_progress,
        &mut identity_namespaces,
    )?;
    Ok(collector)
}

pub(crate) fn summarize_merged_sources(
    sources: &[MergeSource],
    format: CollectorFormat,
) -> Result<MergeReplaySummary, MergeWorkflowError> {
    let Some(first_source) = sources.first() else {
        return Err(MergeWorkflowError::NoSources);
    };
    let start_timestamp = sources
        .iter()
        .map(|source| source.start_timestamp)
        .min()
        .unwrap_or(first_source.start_timestamp);
    let total_samples = sources
        .iter()
        .map(|source| u64::from(source.sample_count))
        .sum();
    let interval_examples = distinct_source_values(sources, |source| source.sample_interval);
    if interval_examples.len() > 1 {
        return Err(MergeWorkflowError::MixedSampleIntervals(interval_examples));
    }
    if format == CollectorFormat::Binary {
        let version_examples = distinct_source_values(sources, |source| source.python_version);
        if version_examples.len() > 1 {
            return Err(MergeWorkflowError::MixedPythonVersions(version_examples));
        }
    }
    Ok(MergeReplaySummary {
        total_samples,
        start_timestamp,
        sample_interval: first_source.sample_interval,
        python_version: first_source.python_version,
    })
}

fn merged_replay_sample_interval(
    format: CollectorFormat,
    sample_interval: Option<NonZeroU64>,
    options: &MergeReplayOptions,
) -> Option<NonZeroU64> {
    match (format, options.downsample_stride) {
        (
            CollectorFormat::Gecko | CollectorFormat::Speedscope | CollectorFormat::Binary,
            Some(stride),
        ) => sample_interval.and_then(|interval| {
            NonZeroU64::new(interval.get().saturating_mul(stride.get() as u64))
        }),
        _ => sample_interval,
    }
}

fn distinct_source_values<T: Copy + Eq + std::hash::Hash>(
    sources: &[MergeSource],
    value: impl Fn(&MergeSource) -> T,
) -> Vec<(PathBuf, T)> {
    let mut seen = FxHashSet::default();
    let mut examples = Vec::new();
    for source in sources {
        let value = value(source);
        if seen.insert(value) {
            examples.push((source.path.clone(), value));
        }
    }
    examples
}

pub(crate) fn validate_replay_output_path<'a>(
    output: &Path,
    inputs: impl IntoIterator<Item = &'a Path>,
) -> Result<(), ReplayOutputError> {
    let Some(output_identity) =
        file_identity(output).map_err(|source| ReplayOutputError::OutputIdentity {
            path: output.to_path_buf(),
            source,
        })?
    else {
        return Ok(());
    };
    for input in inputs {
        let input_identity =
            file_identity(input).map_err(|source| ReplayOutputError::OutputIdentity {
                path: input.to_path_buf(),
                source,
            })?;
        if input_identity.as_ref() == Some(&output_identity) {
            return Err(ReplayOutputError::WouldOverwriteInput {
                output: output.to_path_buf(),
                input: input.to_path_buf(),
            });
        }
    }
    Ok(())
}

#[cfg(unix)]
fn file_identity(path: &Path) -> io::Result<Option<(u64, u64)>> {
    use std::os::unix::fs::MetadataExt;
    match path.metadata() {
        Ok(metadata) => Ok(Some((metadata.dev(), metadata.ino()))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(not(unix))]
fn file_identity(path: &Path) -> io::Result<Option<PathBuf>> {
    match std::fs::canonicalize(path) {
        Ok(path) => Ok(Some(path)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(crate) struct MergeSource {
    pub(crate) path: PathBuf,
    pub(crate) sample_count: u32,
    pub(crate) start_timestamp: u64,
    pub(crate) sample_interval: Option<NonZeroU64>,
    pub(crate) python_version: PythonVersion,
    pub(crate) frame_table: FrameTable,
    pub(crate) cursor: ReplayCursor,
    pub(crate) identity_group: IdentityGroup,
    pub(crate) process_name: Option<String>,
    pub(crate) pid_fallback: i32,
    pub(crate) opcode_labels: Option<OpcodeLabels>,
    pub(crate) capture_metadata: Option<CaptureMetadata>,
}

pub(crate) struct MergeIdentityNamespaces {
    enabled: bool,
    next_synthetic_pid: i32,
    mapped_pids: FxHashMap<(IdentityGroup, i32), OutputPid>,
}

impl MergeIdentityNamespaces {
    pub(crate) fn new(sources: &[MergeSource]) -> Self {
        let groups: FxHashSet<IdentityGroup> =
            sources.iter().map(|source| source.identity_group).collect();
        Self {
            enabled: groups.len() > 1,
            next_synthetic_pid: i32::MAX,
            mapped_pids: FxHashMap::default(),
        }
    }

    pub(crate) fn maybe_map_pid(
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

pub(crate) fn merge_capture_metadata(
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
                    let Ok(raw_pid) = i32::try_from(process.pid) else {
                        continue;
                    };
                    let Some(output_pid) = mapped_output_pid(identity_namespaces, source, raw_pid)
                    else {
                        continue;
                    };
                    let mut remapped = process.clone();
                    remapped.pid = output_pid;
                    processes.push(remapped);
                }
            }
            None => {
                let Some(name) = source.process_name.clone() else {
                    continue;
                };
                let Some(output_pid) =
                    mapped_output_pid(identity_namespaces, source, source.pid_fallback)
                else {
                    continue;
                };
                processes.push(ProcessCaptureInfo {
                    pid: output_pid,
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

pub(crate) fn agreed_profiler_version<'a>(
    mut versions: impl Iterator<Item = Option<&'a str>>,
) -> Option<String> {
    let first = versions.next().flatten()?;
    versions
        .all(|version| version == Some(first))
        .then(|| first.to_string())
}

fn mapped_output_pid(
    identity_namespaces: &mut MergeIdentityNamespaces,
    source: &MergeSource,
    raw_pid: i32,
) -> Option<u32> {
    let output_pid = identity_namespaces
        .maybe_map_pid(source.identity_group, raw_pid)
        .ok()?;
    u32::try_from(output_pid.0).ok()
}

pub(crate) fn replay_merged_sources(
    sources: &mut [MergeSource],
    collector: &mut dyn Collector,
    downsample_stride: Option<NonZeroUsize>,
    progress: &mut impl FnMut(u64),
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
         concat replay relies on each (pid, thread) being fed by a single spool"
    );

    let mut downsample_counters = FxHashMap::<OutputPid, usize>::default();
    let mut driver = ReplayDriver::new(collector, Some(progress), REPLAY_PREPARED_BATCH_LIMIT);

    for source in sources.iter_mut() {
        driver
            .collector_mut()
            .set_opcode_labels(source.opcode_labels.clone());
        let mut policy = MergedReplayPolicy {
            identity_group: source.identity_group,
            downsample_stride,
            downsample_counters: &mut downsample_counters,
            identity_namespaces: &mut *identity_namespaces,
        };
        driver.run(&mut source.cursor, &source.frame_table, &mut policy)?;
    }

    driver.flush_progress();
    Ok(())
}

struct MergedReplayPolicy<'a> {
    identity_group: IdentityGroup,
    downsample_stride: Option<NonZeroUsize>,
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
            process_id: output_pid.0,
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
    if raw_pid > 0 && thread_id == u64::from(raw_pid as u32) && output_pid.0 != raw_pid {
        return u64::from(output_pid.0 as u32);
    }
    thread_id
}
