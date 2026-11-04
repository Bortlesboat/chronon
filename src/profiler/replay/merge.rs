//! Multi-source replay transformations independent of CLI presentation.

use std::io;
use std::num::{NonZeroU64, NonZeroUsize};
use std::path::{Path, PathBuf};

use rustc_hash::{FxHashMap, FxHashSet};

use chronon_formats::collectors::binary_format::{ProfileProcessId, ReplayCursor};
use chronon_formats::collectors::{
    CaptureMetadata, OpcodeLabels, PreparedReplay, ProcessCaptureInfo,
};

use crate::profiler::bundle::MergeBundle;
use crate::profiler::collector::{self, OutputFormat};
use crate::profiler::PythonVersion;

use super::{
    discover_merge_sources, FrameTable, IdentityGroup, MergeDiscoveryError, MergeReplayOptions,
    MergeSourceInput, OutputPid, ReplayDriver, ReplayError, ReplayIdentity, ReplayPolicy,
};

#[derive(Debug)]
/// Capture settings that all sources contribute to a merged output.
pub struct MergeReplaySummary {
    pub total_samples: u64,
    /// Earliest source start time in microseconds since the Unix epoch.
    pub start_timestamp: u64,
    /// Common source interval in microseconds, when recorded.
    pub sample_interval: Option<NonZeroU64>,
    /// Common Python version for binary output, or the first source version for other formats.
    pub python_version: PythonVersion,
}

/// Progress callbacks for merged replay setup and sample decoding.
pub trait MergeReplayProgress {
    /// Set the recorded sample count used as the progress total.
    fn begin(&mut self, total_samples: u64);
    /// Report decoded records in batches.
    fn advance(&mut self, count: u64);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
/// Whether replay wrote a bundle output or found no input samples.
pub enum MergeBundleOutcome {
    Written,
    Empty,
}

#[derive(Debug, thiserror::Error)]
/// Output path that cannot be used safely for replay.
pub enum ReplayOutputError {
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
/// Failure after merge inputs have been discovered.
pub enum MergeWorkflowError {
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
/// Failure while loading and replaying a capture bundle.
pub enum BundleReplayError {
    #[error("could not load merge bundle: {0}")]
    Load(#[source] io::Error),
    #[error(transparent)]
    Discovery(#[from] MergeDiscoveryError),
    #[error(transparent)]
    Workflow(#[from] MergeWorkflowError),
}

pub fn prepare_bundle_replay<P: MergeReplayProgress>(
    directory: &Path,
    format: OutputFormat,
    output: &str,
    opcodes: bool,
    options: &MergeReplayOptions,
    on_warning: &mut impl FnMut(&str),
    progress: &mut P,
) -> Result<PreparedReplay, BundleReplayError> {
    let bundle = MergeBundle::load(directory).map_err(BundleReplayError::Load)?;
    let mut sources = discover_merge_sources(
        MergeSourceInput::Bundle(&bundle),
        format,
        opcodes,
        on_warning,
    )?;
    build_merged_replay(&mut sources, format, output, options, progress).map_err(Into::into)
}

/// Validate compatible inputs, remap identities, and replay into one collector.
pub fn build_merged_replay<P: MergeReplayProgress>(
    sources: &mut [MergeSource],
    format: OutputFormat,
    output: &str,
    options: &MergeReplayOptions,
    progress: &mut P,
) -> Result<PreparedReplay, MergeWorkflowError> {
    if sources.is_empty() {
        return Err(MergeWorkflowError::NoSources);
    }
    validate_replay_output_path(
        Path::new(output),
        sources.iter().map(|source| source.path.as_path()),
    )?;
    let summary = summarize_merged_sources(sources, format)?;
    let mut replay = collector::build_prepared_replay(
        format,
        output,
        summary.start_timestamp,
        merged_replay_sample_interval(format, summary.sample_interval, options),
        summary.python_version,
        sources
            .first()
            .and_then(|source| source.opcode_labels.clone()),
        &options.collector,
        options.pprof_kind,
    )
    .map_err(MergeWorkflowError::Collector)?;

    let mut identity_namespaces = MergeIdentityNamespaces::new(sources);
    let mut merged_metadata = merge_capture_metadata(sources, &mut identity_namespaces);
    let mut total_ns = 0.0;
    let mut has_measured_interval = false;
    for source in sources.iter() {
        let average = source
            .capture_metadata
            .as_ref()
            .and_then(CaptureMetadata::sample_interval_ns);
        has_measured_interval |= average.is_some();
        let interval = average
            .unwrap_or(source.sample_interval.map_or(1_000, NonZeroU64::get) as f64 * 1_000.0);
        total_ns += interval * f64::from(source.sample_count);
    }
    if has_measured_interval && summary.total_samples > 0 {
        merged_metadata.set_sample_interval_ns(
            total_ns / summary.total_samples as f64
                * options.downsample_stride.map_or(1, NonZeroUsize::get) as f64,
        );
    }
    if !merged_metadata.is_empty() {
        replay.set_capture_metadata(&merged_metadata);
    }
    progress.begin(summary.total_samples);
    let mut advance_progress = |count| progress.advance(count);
    replay_merged_sources(
        sources,
        replay,
        options.downsample_stride,
        &mut advance_progress,
        &mut identity_namespaces,
    )
    .map_err(Into::into)
}

/// Derive shared output metadata and reject incompatible source settings.
pub fn summarize_merged_sources(
    sources: &[MergeSource],
    format: OutputFormat,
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
    // Binary has one Python-version field in its header. Other collectors can
    // switch opcode labels before each source is replayed.
    if format == OutputFormat::Binary {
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

/// Scale the retained sample's weight by the downsample stride for formats
/// that use a fixed interval. Trace events retain their original timestamps.
/// Missing source intervals remain absent; multiplication saturates at `u64::MAX`.
fn merged_replay_sample_interval(
    format: OutputFormat,
    sample_interval: Option<NonZeroU64>,
    options: &MergeReplayOptions,
) -> Option<NonZeroU64> {
    match (format, options.downsample_stride) {
        (
            OutputFormat::Gecko
            | OutputFormat::Speedscope
            | OutputFormat::Binary
            | OutputFormat::Pprof,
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

/// Reject an existing output file that aliases any replay input.
pub fn validate_replay_output_path<'a>(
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

/// Open cursor and metadata for one prepared replay spool.
pub struct MergeSource {
    pub path: PathBuf,
    pub sample_count: u32,
    /// Profile start time in microseconds since the Unix epoch.
    pub start_timestamp: u64,
    /// Recorded sample interval in microseconds.
    pub sample_interval: Option<NonZeroU64>,
    pub python_version: PythonVersion,
    pub frame_table: FrameTable,
    pub cursor: ReplayCursor,
    pub identity_group: IdentityGroup,
    pub process_name: Option<String>,
    /// Metadata PID used to synthesize process details, or zero when absent.
    pub pid_fallback: i32,
    pub opcode_labels: Option<OpcodeLabels>,
    pub capture_metadata: Option<CaptureMetadata>,
}

/// Assigns distinct output PIDs when unrelated captures reuse process IDs.
pub struct MergeIdentityNamespaces {
    enabled: bool,
    next_synthetic_pid: i32,
    mapped_pids: FxHashMap<(IdentityGroup, i32), OutputPid>,
}

impl MergeIdentityNamespaces {
    pub fn new(sources: &[MergeSource]) -> Self {
        let groups: FxHashSet<IdentityGroup> =
            sources.iter().map(|source| source.identity_group).collect();
        Self {
            enabled: groups.len() > 1,
            next_synthetic_pid: i32::MAX,
            mapped_pids: FxHashMap::default(),
        }
    }

    pub fn maybe_map_pid(
        &mut self,
        group: IdentityGroup,
        raw_pid: i32,
    ) -> Result<OutputPid, ReplayError> {
        if !self.enabled {
            return Ok(OutputPid(raw_pid));
        }

        // The mapping is stable for the whole replay. Starting at i32::MAX
        // keeps synthetic IDs away from the small positive PIDs usually found
        // in capture metadata.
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

/// Combine process metadata after applying the same PID mapping as samples.
pub fn merge_capture_metadata(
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
                    remapped.thread_names = std::mem::take(&mut remapped.thread_names)
                        .into_iter()
                        .map(|(tid, name)| {
                            (
                                merged_effective_thread_id(
                                    raw_pid,
                                    tid,
                                    OutputPid(output_pid as i32),
                                ),
                                name,
                            )
                        })
                        .collect();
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

/// Return the profiler version only when every source records the same value.
pub fn agreed_profiler_version<'a>(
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

/// Replay sources in order, preserving one downsampling counter per output PID.
pub fn replay_merged_sources(
    sources: &mut [MergeSource],
    replay: PreparedReplay,
    downsample_stride: Option<NonZeroUsize>,
    progress: &mut impl FnMut(u64),
    identity_namespaces: &mut MergeIdentityNamespaces,
) -> Result<PreparedReplay, ReplayError> {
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
    let mut driver = ReplayDriver::new(replay, Some(progress));

    for source in sources.iter_mut() {
        // Opcode names depend on the source Python version, so update the
        // collector before consuming each spool.
        driver
            .replay_mut()
            .set_opcode_labels(source.opcode_labels.clone());
        let mut policy = MergedReplayPolicy {
            identity_group: source.identity_group,
            downsample_stride,
            downsample_counters: &mut downsample_counters,
            identity_namespaces: &mut *identity_namespaces,
        };
        driver.run(&mut source.cursor, &source.frame_table, &mut policy)?;
    }

    Ok(driver.into_replay())
}

/// Applies PID namespacing and per-process downsampling during merged replay.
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
    // Linux main-thread IDs equal the PID. Keep that relationship after a PID
    // remap so output formats still recognize the main thread.
    if raw_pid > 0 && thread_id == u64::from(raw_pid as u32) && output_pid.0 != raw_pid {
        return u64::from(output_pid.0 as u32);
    }
    thread_id
}
