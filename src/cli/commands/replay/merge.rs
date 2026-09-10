//! Multi-source merged replay.

use std::num::NonZeroU64;
use std::path::PathBuf;

use chronon_formats::collectors::{Collector, FrameFilters};
use colored::Colorize;

use crate::cli::output::{fatal_with, symbols, write_status_line, CliDiagnostic};
use crate::cli::{OutputFormat, PythonVersion, ReplayOutputFormat};
use crate::profiler::bundle::MergeBundle;
use crate::profiler::collector;

#[cfg(test)]
use crate::profiler::replay::agreed_profiler_version;
use crate::profiler::replay::{
    build_merged_replay, BundleReplayError, MergeBundleOutcome, MergeReplayProgress, MergeSource,
    MergeWorkflowError,
};
#[cfg(test)]
use crate::profiler::replay::{
    merge_capture_metadata, replay_merged_sources as replay_merged_sources_core,
    summarize_merged_sources as summarize_merged_sources_core, MergeIdentityNamespaces,
    MergeReplaySummary, ReplayError,
};

use super::discovery::{discover_merge_sources, MergeSourceInput};
use super::progress::new_replay_progress_bar;
use super::single::finish_replay_output;
use crate::profiler::replay::MergeReplayOptions;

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
    let format = format.as_output_format();
    let format = if format.supports_merge() {
        format
    } else {
        fatal_with(
            CliDiagnostic::error("This replay format does not support `--merge`.")
                .detail(format!(
                    "`{}` merged replay currently supports only `binary`, `gecko`, `speedscope`, and `chrometrace`.",
                    format.cli_name()
                ))
                .fix("Pick `-f binary`, `-f gecko`, `-f speedscope`, or `-f chrometrace`."),
        )
    };

    let output = output.unwrap_or_else(|| format.default_filename().to_string());
    let inputs = inputs.into_iter().map(PathBuf::from).collect::<Vec<_>>();
    let sources = discover_merge_sources(MergeSourceInput::Paths(&inputs), format, opcodes)
        .unwrap_or_else(|err| fatal_with(err));
    let options = MergeReplayOptions {
        downsample_stride: merge_downsample,
        collector: collector::CollectorOptions {
            filters: FrameFilters {
                importlib: hide_importlib,
                ..Default::default()
            },
            full_filenames,
            ..Default::default()
        },
    };

    run_merged_sources(sources, format, &output, &options, "merged replay");
}

pub(in crate::cli) fn run_merge_from_bundle(
    bundle: &MergeBundle,
    format: OutputFormat,
    output: &str,
    opcodes: bool,
    options: &MergeReplayOptions,
) -> MergeBundleOutcome {
    let sources = discover_merge_sources(MergeSourceInput::Bundle(bundle), format, opcodes)
        .unwrap_or_else(|err| fatal_with(err));
    if sources.is_empty() {
        return MergeBundleOutcome::Empty;
    }

    write_status_line(format_args!(
        "{} Merging subprocess spools from {}...",
        symbols::BULLET.blue(),
        bundle.dir.display().to_string().cyan().bold()
    ));
    run_merged_sources(sources, format, output, options, "merged subprocess replay");
    MergeBundleOutcome::Written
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

pub(in crate::cli) fn bundle_replay_diagnostic(error: &BundleReplayError) -> CliDiagnostic {
    match error {
        BundleReplayError::Load(error) => {
            CliDiagnostic::error("Chronon couldn't load the live merge bundle.")
                .cause(error.to_string())
                .fix("Check the bundle metadata and spool files, then retry the snapshot.")
        }
        BundleReplayError::Discovery(error) => super::discovery::discovery_error_diagnostic(error),
        BundleReplayError::Workflow(error) => merge_workflow_diagnostic(error),
    }
}

/// Adapts merged replay progress to the CLI progress bar.
pub(in crate::cli) struct CliMergeProgress(pub(in crate::cli) Option<indicatif::ProgressBar>);

impl CliMergeProgress {
    pub(in crate::cli) fn finish(self) {
        if let Some(progress) = self.0 {
            progress.finish_and_clear();
        }
    }
}

impl MergeReplayProgress for CliMergeProgress {
    fn begin(&mut self, total_samples: u64) {
        self.0 = Some(new_replay_progress_bar(total_samples));
    }

    fn advance(&mut self, count: u64) {
        if let Some(progress) = self.0.as_ref() {
            progress.inc(count);
        }
    }
}

/// Shared collector setup and spool replay for fatal CLI replay and live snapshots.
fn merge_replay_core(
    sources: &mut [MergeSource],
    format: OutputFormat,
    output: &str,
    options: &MergeReplayOptions,
) -> Result<Box<dyn Collector>, CliDiagnostic> {
    let mut progress = CliMergeProgress(None);
    let result = build_merged_replay(sources, format, output, options, &mut progress)
        .map_err(|error| merge_workflow_diagnostic(&error))?;
    progress.finish();
    Ok(result)
}

#[cfg(test)]
pub(super) fn replay_merged_sources(
    sources: &mut [MergeSource],
    collector: &mut dyn Collector,
    options: &MergeReplayOptions,
    total_samples: u64,
    identity_namespaces: &mut MergeIdentityNamespaces,
) -> Result<(), ReplayError> {
    let progress = new_replay_progress_bar(total_samples);
    let mut advance_progress = |count| progress.inc(count);
    let result = replay_merged_sources_core(
        sources,
        collector,
        options.downsample_stride,
        &mut advance_progress,
        identity_namespaces,
    );
    progress.finish_and_clear();
    result
}

#[cfg(test)]
fn summarize_merged_sources(
    sources: &[MergeSource],
    format: OutputFormat,
) -> Result<MergeReplaySummary, CliDiagnostic> {
    summarize_merged_sources_core(sources, format)
        .map_err(|error| merge_workflow_diagnostic(&error))
}

pub(in crate::cli) fn merge_workflow_diagnostic(error: &MergeWorkflowError) -> CliDiagnostic {
    match error {
        MergeWorkflowError::NoSources => CliDiagnostic::error(
            "Chronon couldn't find any replayable binary inputs to merge.",
        )
        .detail("`--merge` only operates on Chronon's own binary spools (`.bin` / `.chronon`); other profilers' outputs (gecko, speedscope, cpuprofile) cannot be merged.")
        .fix("Pass one or more `.bin`/`.chronon` files, or a directory containing them. If you used a shell glob, double-check that it actually matched any files."),
        MergeWorkflowError::Output(error) => replay_output_diagnostic(error),
        MergeWorkflowError::MixedSampleIntervals(examples) =>
            mixed_sample_interval_diagnostic(examples),
        MergeWorkflowError::MixedPythonVersions(examples) =>
            mixed_python_version_diagnostic(examples),
        MergeWorkflowError::Collector(source) => CliDiagnostic::error(
            "Chronon couldn't create the requested replay output collector.",
        )
        .cause(source.to_string())
        .fix("Check the requested format and output path, then retry."),
        MergeWorkflowError::Replay(source) => CliDiagnostic::error(
            "Chronon couldn't replay the merged profile into the requested output format.",
        )
        .cause(source.to_string())
        .fix("The input profiles may be truncated, corrupted, or incompatible with the selected output format."),
    }
}

pub(super) fn replay_output_diagnostic(
    error: &crate::profiler::replay::ReplayOutputError,
) -> CliDiagnostic {
    match error {
        crate::profiler::replay::ReplayOutputError::OutputIdentity { path, source } => {
            CliDiagnostic::error("Chronon couldn't inspect a replay path.")
                .cause(format!("{}: {source}", path.display()))
                .fix("Check that the path is accessible, then retry.")
        }
        crate::profiler::replay::ReplayOutputError::WouldOverwriteInput { output, input } => {
            CliDiagnostic::error("Chronon won't overwrite a replay input.")
                .detail(format!(
                    "The output path `{}` refers to the input profile `{}`.",
                    output.display(),
                    input.display()
                ))
                .fix("Choose a different output with `--output` (`-o`).")
        }
    }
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
#[path = "merge_tests.rs"]
mod tests;
