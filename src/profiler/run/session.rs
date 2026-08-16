use std::num::NonZeroU64;
use std::path::Path;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use chronon_formats::collectors::{CaptureMetadata, Collector};

use crate::profiler::bundle::{
    build_manifest_from_bundle, ensure_bundle_dir, live_snapshot_dir, reset_bundle_dir,
    spool_path_for_process, write_manifest, write_process_metadata, BundleConfig, MergeBundle,
    ProcessMetadata,
};
use crate::profiler::collector::{self, CollectorContext, CollectorFormat, RunCollectorOptions};
use crate::profiler::replay::MergeReplayOptions;
use crate::profiler::run::snapshot::MergeSnapshotter;
use crate::profiler::unwinder::{InitUnwinder, InitializedAnyUnwinder};

const MICROS_PER_SECOND: u64 = 1_000_000;

pub(crate) struct SessionClock {
    pub(crate) started_at: Instant,
    pub(crate) start_timestamp_us: u64,
    pub(crate) sample_interval_us: Option<NonZeroU64>,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum SessionClockError {
    #[error("the system clock is before the Unix epoch: {0}")]
    BeforeEpoch(#[source] std::time::SystemTimeError),
    #[error("the profile start timestamp exceeds the supported range: {0}")]
    TimestampOutOfRange(#[source] std::num::TryFromIntError),
}

impl SessionClock {
    pub(crate) fn start(samples_per_second: Option<NonZeroU64>) -> Result<Self, SessionClockError> {
        let started_at = Instant::now();
        let epoch_duration = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(SessionClockError::BeforeEpoch)?;
        let start_timestamp_us = u64::try_from(epoch_duration.as_micros())
            .map_err(SessionClockError::TimestampOutOfRange)?;
        let sample_interval_us = samples_per_second
            .and_then(|rate| NonZeroU64::new((MICROS_PER_SECOND / rate.get()).max(1)));
        Ok(Self {
            started_at,
            start_timestamp_us,
            sample_interval_us,
        })
    }
}

pub(crate) struct SessionOutputPlan<'a> {
    collector_output: String,
    bundle: Option<&'a BundleConfig>,
    merge_root_bundle_dir: Option<&'a Path>,
}

impl<'a> SessionOutputPlan<'a> {
    pub(crate) fn new(pid: i32, output: &str, bundle: Option<&'a BundleConfig>) -> Self {
        let merge_root_bundle_dir = bundle
            .filter(|bundle| bundle.is_merge_root())
            .map(BundleConfig::bundle_dir);
        let collector_output = if let Some(bundle_dir) = merge_root_bundle_dir {
            spool_path_for_process(bundle_dir, pid)
                .to_string_lossy()
                .into_owned()
        } else {
            output.to_owned()
        };
        Self {
            collector_output,
            bundle,
            merge_root_bundle_dir,
        }
    }

    pub(crate) fn collector_output(&self) -> &str {
        &self.collector_output
    }

    pub(crate) fn merge_root_bundle_dir(&self) -> Option<&'a Path> {
        self.merge_root_bundle_dir
    }

    pub(crate) fn snapshot_spool(&self, pid: i32) -> Option<std::path::PathBuf> {
        self.bundle
            .map(|bundle| spool_path_for_process(&live_snapshot_dir(bundle.bundle_dir()), pid))
    }

    pub(crate) fn merge_snapshotter(
        &self,
        output: &str,
        settings: impl FnOnce(&BundleConfig) -> (CollectorFormat, bool, MergeReplayOptions),
    ) -> Option<MergeSnapshotter> {
        let bundle = self.bundle.filter(|bundle| bundle.is_merge_root())?;
        let snapshot_dir = live_snapshot_dir(bundle.bundle_dir());
        let output = output.to_owned();
        let (format, opcodes, options) = settings(bundle);
        Some(MergeSnapshotter::new(
            snapshot_dir,
            output,
            format,
            opcodes,
            options,
        ))
    }
}

pub(crate) struct PreparedRunCollector {
    pub(crate) clock: SessionClock,
    pub(crate) collector: Box<dyn Collector>,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum PrepareRunCollectorError {
    #[error(transparent)]
    Clock(#[from] SessionClockError),
    #[error("could not determine the target Python version: {0}")]
    PythonVersion(#[source] chronon::Error),
    #[error("could not create the requested output collector: {0}")]
    Collector(#[source] std::io::Error),
}

#[allow(
    clippy::too_many_arguments,
    reason = "session setup requires these independent inputs"
)]
pub(crate) fn prepare_run_collector<'a, I>(
    pid: i32,
    output: &SessionOutputPlan<'_>,
    samples_per_second: Option<NonZeroU64>,
    unwinder: &InitializedAnyUnwinder,
    requested_formats: I,
    primary_format: CollectorFormat,
    options: impl FnOnce() -> RunCollectorOptions<'a>,
    opcodes: bool,
    on_warning: &mut impl FnMut(&str),
) -> Result<PreparedRunCollector, PrepareRunCollectorError>
where
    I: ExactSizeIterator<Item = CollectorFormat> + Clone,
{
    let clock = SessionClock::start(samples_per_second)?;
    let python_version = unwinder
        .python_version()
        .map_err(PrepareRunCollectorError::PythonVersion)?;
    let opcode_format = if output.merge_root_bundle_dir.is_some() {
        CollectorFormat::Binary
    } else {
        requested_formats
            .clone()
            .find(|format| !matches!(format, CollectorFormat::Binary))
            .unwrap_or(primary_format)
    };
    let opcode_plan = collector::plan_opcode_labels(opcode_format, python_version, opcodes);
    if let Some(message) = opcode_plan.warning.as_deref() {
        on_warning(message);
    }
    let options = options();

    let collector_context = CollectorContext {
        pid,
        output: output.collector_output(),
        python_version,
        start_timestamp_us: clock.start_timestamp_us,
        sample_interval_us: clock.sample_interval_us,
    };
    let collector = if output.merge_root_bundle_dir.is_some() {
        collector::build_run_collector(
            &collector_context,
            std::iter::once(CollectorFormat::Binary),
            &options,
            opcode_plan.labels,
        )
    } else {
        collector::build_run_collector(
            &collector_context,
            requested_formats,
            &options,
            opcode_plan.labels,
        )
    }
    .map_err(PrepareRunCollectorError::Collector)?;

    Ok(PreparedRunCollector { clock, collector })
}

pub(crate) fn install_capture_metadata(
    prepared: &mut PreparedRunCollector,
    output: &SessionOutputPlan<'_>,
    pid: i32,
    capture_metadata: &CaptureMetadata,
) -> Result<(), BundleProcessMetadataError> {
    prepared.collector.set_capture_metadata(capture_metadata);
    let Some(bundle) = output.bundle else {
        return Ok(());
    };
    write_bundle_process_metadata(
        bundle.bundle_dir(),
        Path::new(output.collector_output()),
        pid,
        capture_metadata,
    )
}

pub(crate) fn merge_replay_options(
    bundle: &BundleConfig,
    hide_importlib: bool,
    gecko_skip_idle: bool,
    full_filenames: bool,
    binary_compression: bool,
) -> MergeReplayOptions {
    MergeReplayOptions {
        downsample_stride: bundle.merge_root_downsample(),
        collector: collector::ReplayOptions {
            filters: chronon_formats::collectors::FrameFilters {
                importlib: hide_importlib,
                ..Default::default()
            },
            gecko_skip_idle,
            full_filenames,
            binary_compression,
        },
    }
}

pub(crate) enum OutputFinalization {
    Written,
    Empty,
}

pub(crate) fn finish_output(
    collector: Box<dyn Collector>,
    output: &str,
    has_samples: bool,
) -> std::io::Result<OutputFinalization> {
    collector.finish(output)?;
    Ok(if has_samples {
        OutputFinalization::Written
    } else {
        OutputFinalization::Empty
    })
}

pub(crate) fn prepare_merge_bundle(bundle_dir: &Path) -> std::io::Result<()> {
    clear_live_snapshots(bundle_dir);
    reset_bundle_dir(bundle_dir)
}

fn write_bundle_process_metadata(
    bundle_dir: &Path,
    collector_output: &Path,
    pid: i32,
    capture_metadata: &CaptureMetadata,
) -> Result<(), BundleProcessMetadataError> {
    ensure_bundle_dir(bundle_dir).map_err(BundleProcessMetadataError::EnsureBundle)?;
    let metadata = ProcessMetadata {
        pid,
        display_name: capture_metadata
            .processes
            .first()
            .and_then(|process| process.name.clone()),
    };
    write_process_metadata(collector_output, &metadata)
        .map_err(BundleProcessMetadataError::WriteMetadata)
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum BundleProcessMetadataError {
    #[error("could not prepare the merge bundle directory: {0}")]
    EnsureBundle(#[source] std::io::Error),
    #[error("could not write process metadata: {0}")]
    WriteMetadata(#[source] std::io::Error),
}

pub(crate) fn assemble_merge_bundle(
    bundle_dir: &Path,
    output: &str,
) -> Result<MergeBundle, AssembleMergeBundleError> {
    let manifest = build_manifest_from_bundle(bundle_dir, Some(output))
        .map_err(AssembleMergeBundleError::BuildManifest)?;
    write_manifest(bundle_dir, &manifest).map_err(AssembleMergeBundleError::WriteManifest)?;
    Ok(MergeBundle {
        dir: bundle_dir.to_path_buf(),
        manifest,
    })
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum AssembleMergeBundleError {
    #[error("could not assemble the merge manifest: {0}")]
    BuildManifest(#[source] std::io::Error),
    #[error("could not write the merge manifest: {0}")]
    WriteManifest(#[source] std::io::Error),
}

pub(crate) fn clear_live_snapshots(bundle_dir: &Path) {
    let _ = std::fs::remove_dir_all(live_snapshot_dir(bundle_dir));
}
