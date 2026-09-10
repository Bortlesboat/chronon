use std::num::NonZeroU64;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chronon_formats::collectors::{CaptureMetadata, Collector};

use crate::profiler::bundle::{
    build_manifest_from_bundle, ensure_bundle_dir, live_snapshot_dir, reset_bundle_dir,
    spool_path_for_process, write_manifest, write_process_metadata, BundleConfig, MergeBundle,
    ProcessMetadata,
};
use crate::profiler::collector::{OutputFormat, OwnedRunCollectorRequest, RunCollectorOptions};
use crate::profiler::replay::MergeReplayOptions;
use crate::profiler::run::native_pipeline::{NativePipeline, NativePipelineError};
use crate::profiler::run::sampling::SamplingCollector;
use crate::profiler::run::snapshot::MergeSnapshotter;
use crate::profiler::unwinder::{InitUnwinder, InitializedAnyUnwinder};

const MICROS_PER_SECOND: u64 = 1_000_000;

/// Sampling clock plus the interval written into profile metadata.
pub(crate) struct SessionClock {
    pub(crate) sample_clock: chronon::timing::SampleClock,
    pub(crate) sample_interval_us: Option<NonZeroU64>,
}

#[derive(Debug, thiserror::Error)]
/// Failure while anchoring a session clock to Unix time.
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
            sample_clock: chronon::timing::SampleClock {
                started_at,
                start_timestamp_us,
            },
            sample_interval_us,
        })
    }
}

/// Maps requested outputs to either final files or merge-bundle spools.
pub(crate) struct SessionOutputPlan<'a> {
    collector_output: String,
    bundle: Option<&'a BundleConfig>,
    formats: &'a [OutputFormat],
}

impl<'a> SessionOutputPlan<'a> {
    pub(crate) fn new(
        pid: i32,
        output: &str,
        bundle: Option<&'a BundleConfig>,
        requested_formats: &'a [OutputFormat],
    ) -> Self {
        let merge_root_bundle_dir = bundle
            .filter(|bundle| bundle.is_merge_root())
            .map(BundleConfig::bundle_dir);
        // The merge root records one binary spool per process. Child sessions
        // inherit the bundle directory but keep their requested output rules.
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
            formats: if merge_root_bundle_dir.is_some() {
                &[OutputFormat::Binary]
            } else {
                requested_formats
            },
        }
    }

    pub(crate) fn collector_output(&self) -> &str {
        &self.collector_output
    }

    pub(crate) fn merge_root_bundle_dir(&self) -> Option<&'a Path> {
        self.bundle
            .filter(|bundle| bundle.is_merge_root())
            .map(BundleConfig::bundle_dir)
    }

    pub(crate) fn formats(&self) -> &[OutputFormat] {
        self.formats
    }

    pub(crate) fn snapshot_spool(&self, pid: i32) -> Option<std::path::PathBuf> {
        self.bundle
            .map(|bundle| spool_path_for_process(&live_snapshot_dir(bundle.bundle_dir()), pid))
    }

    pub(crate) fn merge_snapshotter(
        &self,
        output: &str,
        settings: impl FnOnce(&BundleConfig) -> (OutputFormat, bool, MergeReplayOptions),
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

/// Collector setup held until capture metadata and native setup are ready.
pub(crate) struct PreparedRunCollector {
    clock: SessionClock,
    collector: PreparedCollector,
}

/// Inline collector or deferred worker inputs that are not yet thread-bound.
enum PreparedCollector {
    Inline(Box<dyn Collector>),
    Deferred(
        Box<(
            OwnedRunCollectorRequest,
            chronon_unwind::DeferredNativeSetup,
        )>,
    ),
}

impl PreparedRunCollector {
    pub(crate) fn start(
        self,
        _pid: i32,
        _sample_interval: Option<Duration>,
        capture_metadata: &CaptureMetadata,
        weighted_deferred: bool,
        on_warning: impl FnOnce(String),
    ) -> Result<(SessionClock, SamplingCollector), NativePipelineError> {
        let collector = match self.collector {
            PreparedCollector::Inline(mut collector) => {
                collector.set_capture_metadata(capture_metadata);
                SamplingCollector::Inline {
                    collector,
                    #[cfg(target_os = "linux")]
                    deferred: crate::profiler::run::DeferredSamples::new(
                        _pid,
                        _sample_interval
                            .and_then(|interval| u64::try_from(interval.as_micros()).ok()),
                        weighted_deferred,
                    ),
                }
            }
            PreparedCollector::Deferred(prepared) => {
                let (request, setup) = *prepared;
                let (pipeline, warning) = NativePipeline::start(
                    request,
                    setup,
                    capture_metadata.clone(),
                    weighted_deferred,
                )?;
                if let Some(warning) = warning {
                    on_warning(warning);
                }
                SamplingCollector::Deferred(pipeline)
            }
        };
        Ok((self.clock, collector))
    }
}

#[derive(Debug, thiserror::Error)]
/// Failure while preparing the session clock or output collector.
pub(crate) enum PrepareRunCollectorError {
    #[error(transparent)]
    Clock(#[from] SessionClockError),
    #[error("could not determine the target Python version: {0}")]
    PythonVersion(#[source] chronon::Error),
    #[error("could not create the requested output collector: {0}")]
    Collector(#[source] std::io::Error),
}

/// Prepare output before sampling, deferring thread-bound native setup if needed.
pub(crate) fn prepare_run_collector(
    pid: i32,
    output: &SessionOutputPlan<'_>,
    samples_per_second: Option<NonZeroU64>,
    unwinder: &InitializedAnyUnwinder,
    options: impl FnOnce() -> RunCollectorOptions,
    opcodes: bool,
    on_warning: &mut impl FnMut(&str),
) -> Result<PreparedRunCollector, PrepareRunCollectorError> {
    let clock = SessionClock::start(samples_per_second)?;
    let python_version = unwinder
        .python_version()
        .map_err(PrepareRunCollectorError::PythonVersion)?;
    let options = options();

    let request = OwnedRunCollectorRequest {
        pid,
        output: output.collector_output().to_owned(),
        formats: output.formats().to_vec(),
        python_version,
        start_timestamp_us: clock.sample_clock.start_timestamp_us,
        sample_interval_us: clock.sample_interval_us,
        options,
        opcodes,
    };
    let collector = if let Some(setup) = unwinder.deferred_native_setup() {
        PreparedCollector::Deferred(Box::new((request, setup)))
    } else {
        let (collector, warning) = request
            .build()
            .map_err(PrepareRunCollectorError::Collector)?;
        if let Some(message) = warning.as_deref() {
            on_warning(message);
        }
        PreparedCollector::Inline(collector)
    };

    Ok(PreparedRunCollector { clock, collector })
}

pub(crate) fn install_capture_metadata(
    output: &SessionOutputPlan<'_>,
    pid: i32,
    capture_metadata: &CaptureMetadata,
) -> Result<(), BundleProcessMetadataError> {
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
/// Failure while writing per-process metadata beside a bundle spool.
pub(crate) enum BundleProcessMetadataError {
    #[error("could not prepare the merge bundle directory: {0}")]
    EnsureBundle(#[source] std::io::Error),
    #[error("could not write process metadata: {0}")]
    WriteMetadata(#[source] std::io::Error),
}

/// Build and publish the manifest after all process spools are complete.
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
/// Failure while building or publishing a merge-bundle manifest.
pub(crate) enum AssembleMergeBundleError {
    #[error("could not assemble the merge manifest: {0}")]
    BuildManifest(#[source] std::io::Error),
    #[error("could not write the merge manifest: {0}")]
    WriteManifest(#[source] std::io::Error),
}

pub(crate) fn clear_live_snapshots(bundle_dir: &Path) {
    let _ = std::fs::remove_dir_all(live_snapshot_dir(bundle_dir));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_merge_roots_replace_requested_outputs_with_binary_spools() {
        let formats = [OutputFormat::Gecko, OutputFormat::Pyroscope];
        let root = BundleConfig::merge_root("profile.json", None);
        let child = BundleConfig::child_spool(root.bundle_dir().to_path_buf());
        for (bundle, expected_output, expected_formats) in [
            (None, "profile.json", formats.as_slice()),
            (Some(&child), "profile.json", formats.as_slice()),
            (
                Some(&root),
                "profile.json.chronon.d/process.42.bin",
                [OutputFormat::Binary].as_slice(),
            ),
        ] {
            let plan = SessionOutputPlan::new(42, "profile.json", bundle, &formats);
            assert_eq!(plan.collector_output(), expected_output);
            assert_eq!(plan.formats(), expected_formats);
        }
    }
}
