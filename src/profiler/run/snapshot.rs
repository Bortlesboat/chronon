//! Snapshot publication for direct collectors and live merge bundles.

use std::path::{Path, PathBuf};

use super::sampling::SamplingCollector;
use chronon_formats::collectors::Collector;

use crate::profiler::collector::OutputFormat;
use crate::profiler::replay::{
    prepare_bundle_replay, BundleReplayError, MergeReplayOptions, MergeReplayProgress,
};

/// Write a direct snapshot and return its final path when a file was produced.
pub(crate) fn write_direct_snapshot(
    collector: &mut SamplingCollector,
    output: &mut String,
) -> std::io::Result<Option<String>> {
    collector.snapshot(output)?;
    if !Path::new(output).exists() {
        return Ok(None);
    }
    Ok(Some(
        std::fs::canonicalize(&*output)
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|_| std::mem::take(output)),
    ))
}

/// Atomically replace a live spool so a merge never reads a partial file.
pub(crate) fn write_spool_atomic(
    collector: &mut SamplingCollector,
    spool: &Path,
) -> std::io::Result<()> {
    let tmp = spool.with_extension("part");
    collector.snapshot(&tmp.to_string_lossy())?;
    if tmp.exists() {
        std::fs::rename(&tmp, spool)?;
    }
    Ok(())
}

/// Replays atomic per-process spools into one user-facing snapshot.
pub(crate) struct MergeSnapshotter {
    snap_dir: PathBuf,
    output: String,
    format: OutputFormat,
    opcodes: bool,
    options: MergeReplayOptions,
}

impl MergeSnapshotter {
    pub(crate) fn new(
        snap_dir: PathBuf,
        output: String,
        format: OutputFormat,
        opcodes: bool,
        options: MergeReplayOptions,
    ) -> Self {
        Self {
            snap_dir,
            output,
            format,
            opcodes,
            options,
        }
    }

    /// Drop stale spools before the current generation starts.
    pub(crate) fn begin(&self) {
        let _ = std::fs::remove_dir_all(&self.snap_dir);
        let _ = std::fs::create_dir_all(&self.snap_dir);
    }

    /// Replay the current spool generation into an unfinished collector.
    pub(crate) fn prepare<P: MergeReplayProgress>(
        &self,
        sequence: u32,
        on_warning: &mut impl FnMut(&str),
        progress: &mut P,
    ) -> Result<PreparedMergedSnapshot, BundleReplayError> {
        let output = chronon_formats::output::snapshot_filename(&self.output, sequence);
        let collector = prepare_bundle_replay(
            &self.snap_dir,
            self.format,
            &output,
            self.opcodes,
            &self.options,
            on_warning,
            progress,
        )?;
        Ok(PreparedMergedSnapshot { output, collector })
    }
}

/// Snapshot output whose collector still needs finalization.
pub(crate) struct PreparedMergedSnapshot {
    output: String,
    collector: Box<dyn Collector>,
}

impl PreparedMergedSnapshot {
    pub(crate) fn finish(self) -> std::io::Result<String> {
        self.collector.finish()?;
        Ok(self.output)
    }
}
