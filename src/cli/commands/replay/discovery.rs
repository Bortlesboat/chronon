//! CLI adaptation for merged-replay input discovery.

use std::path::PathBuf;

use crate::cli::output::{warn_with, CliDiagnostic};
use crate::cli::OutputFormat;
use crate::profiler::bundle::MergeBundle;
use crate::profiler::replay::{
    self as profiler_replay, MergeDiscoveryError, MergeSource,
    MergeSourceInput as ProfilerMergeSourceInput,
};

use super::merge::{mixed_python_version_diagnostic, preview_with_remainder};
use super::single::replay_open_diagnostic;

#[derive(Clone, Copy)]
pub(super) enum MergeSourceInput<'a> {
    Paths(&'a [String]),
    Bundle(&'a MergeBundle),
}

pub(super) fn discover_merge_sources(
    input: MergeSourceInput<'_>,
    format: OutputFormat,
    opcodes: bool,
) -> Result<Vec<MergeSource>, CliDiagnostic> {
    let paths;
    let input = match input {
        MergeSourceInput::Paths(raw) => {
            paths = raw.iter().map(PathBuf::from).collect::<Vec<_>>();
            ProfilerMergeSourceInput::Paths(&paths)
        }
        MergeSourceInput::Bundle(bundle) => ProfilerMergeSourceInput::Bundle(bundle),
    };
    profiler_replay::discover_merge_sources(input, format.into(), opcodes, &mut |warning| {
        warn_with(CliDiagnostic::warning(warning));
    })
    .map_err(|error| discovery_error_diagnostic(&error))
}

pub(super) fn discovery_error_diagnostic(error: &MergeDiscoveryError) -> CliDiagnostic {
    match error {
        MergeDiscoveryError::InputMetadata { path, source } => {
            CliDiagnostic::error("Chronon couldn't inspect one of the requested merge inputs.")
                .cause(format!("{}: {source}", path.display()))
                .fix("Check that the input exists and is accessible, then retry.")
        }
        MergeDiscoveryError::NotBinaryProfile { path } => CliDiagnostic::error(
            "Chronon expected a binary profile file for merged replay.",
        )
        .detail(format!(
            "`{}` is not a `.bin` or `.chronon` profile. `--merge` only operates on Chronon's own binary spools — other profilers' outputs cannot be merged.",
            path.display()
        ))
        .fix("Pass `.bin`/`.chronon` files or a directory containing them."),
        MergeDiscoveryError::ScanDirectory { source, .. } => CliDiagnostic::error(
            "Chronon couldn't inspect one of the merge input directories.",
        )
        .cause(source.to_string())
        .fix("Check directory permissions and retry."),
        MergeDiscoveryError::MultipleBundles { path } => CliDiagnostic::error(
            "Chronon found multiple unrelated merge bundles in one directory input.",
        )
        .detail(format!("Directory: {}", path.display()))
        .fix("Pass a narrower directory, or specify the exact `.bin` files to merge."),
        MergeDiscoveryError::LoadBundle { source, .. } => {
            CliDiagnostic::error("Chronon couldn't load merge bundle metadata.")
                .cause(source.to_string())
                .fix("Check the bundle directory contents and retry.")
        }
        MergeDiscoveryError::NoBinaryProfiles { path } => CliDiagnostic::error(
            "Chronon couldn't find any binary profiles to merge in one of the input directories.",
        )
        .detail(format!("Directory: {}", path.display()))
        .fix("Pass a directory containing `.bin`/`.chronon` files, or specify them explicitly."),
        MergeDiscoveryError::ProcessMetadata { source, .. } => CliDiagnostic::error(
            "Chronon couldn't read subprocess metadata for merged replay.",
        )
        .cause(source.to_string())
        .fix("Check the spool directory and retry, or replay the `.bin` files explicitly."),
        MergeDiscoveryError::OpenProfile { path, source } => {
            replay_open_diagnostic(&path.display().to_string(), source)
        }
        MergeDiscoveryError::MixedPythonVersions(examples) => {
            mixed_python_version_diagnostic(examples)
        }
        MergeDiscoveryError::FrameTable { source, .. } => {
            CliDiagnostic::error("Chronon couldn't read a merged input's frame table.")
                .cause(source.to_string())
                .fix("The file may be truncated or corrupted.")
        }
        MergeDiscoveryError::OpenSamples { source, .. } => CliDiagnostic::error(
            "Chronon couldn't open a merged replay input's sample stream.",
        )
        .cause(source.to_string())
        .fix("Check that the file is readable and has not been replaced."),
        MergeDiscoveryError::ReadSamples { source, .. } => {
            CliDiagnostic::error("Chronon couldn't read one of the merged replay inputs.")
                .cause(source.to_string())
                .fix("The file may be truncated or corrupted.")
        }
        MergeDiscoveryError::AllSpoolsEmpty(paths) => {
            let preview = preview_with_remainder(paths, 3, |path| path.display().to_string());
            CliDiagnostic::error(
                "Chronon found merge inputs, but every binary spool was empty.",
            )
            .detail(format!("{} empty spool(s): {}", paths.len(), preview))
            .fix("The original profiling run did not collect any samples. Re-run the workload, or inspect why sampling produced empty spools.")
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::path::PathBuf;

    use super::{discovery_error_diagnostic, MergeDiscoveryError};

    #[test]
    fn merge_input_metadata_diagnostic_preserves_io_error() {
        let error = io::Error::new(io::ErrorKind::PermissionDenied, "access denied");
        let error = MergeDiscoveryError::InputMetadata {
            path: PathBuf::from("private.bin"),
            source: error,
        };
        let diagnostic = discovery_error_diagnostic(&error);
        let rendered = diagnostic.render();

        assert!(rendered.contains("private.bin"));
        assert!(rendered.contains("access denied"));
    }
}
