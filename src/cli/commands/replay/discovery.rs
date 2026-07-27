//! Discover the spool files (and bundle directories) that feed merged replay.

use std::io;
use std::path::{Path, PathBuf};

use rustc_hash::FxHashSet;

use chronon_formats::collectors::binary_format::ProfileReader;

use crate::cli::collector_factory;
use crate::cli::merge_bundle::{self, read_process_metadata, MergeBundle};
use crate::cli::output::{warn_with, CliDiagnostic};
use crate::cli::{OutputFormat, PythonVersion};

use super::frame_table::build_frame_table_with_interner;
use super::merge::{mixed_python_version_diagnostic, preview_with_remainder, MergeSource};
use super::single::replay_open_diagnostic;
use super::types::IdentityGroup;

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
    let mut source_specs = Vec::new();
    let mut next_identity_group = IdentityGroup(0);
    let reject_empty_spools = matches!(input, MergeSourceInput::Paths(_));
    let path_inputs = match input {
        MergeSourceInput::Paths(inputs) => Some(inputs),
        MergeSourceInput::Bundle(bundle) => {
            source_specs.extend(load_bundle_specs(bundle, next_identity_group));
            None
        }
    };

    for raw in path_inputs.into_iter().flatten() {
        let path = PathBuf::from(raw);
        let file_type = path
            .metadata()
            .map(|metadata| metadata.file_type())
            .map_err(|error| merge_input_metadata_diagnostic(&path, &error))?;

        if file_type.is_file() {
            if merge_bundle::is_binary_profile_path(&path) {
                source_specs.push(load_source_spec(path, next_identity_group)?);
                next_identity_group.0 += 1;
                continue;
            }
            return Err(CliDiagnostic::error(
                "Chronon expected a binary profile file for merged replay.",
            )
            .detail(format!(
                "`{}` is not a `.bin` or `.chronon` profile. `--merge` only operates on Chronon's own binary spools — other profilers' outputs cannot be merged.",
                path.display()
            ))
            .fix("Pass `.bin`/`.chronon` files or a directory containing them."));
        }

        let (bundle_dirs, loose_spools) = scan_merge_inputs(&path).map_err(|err| {
            CliDiagnostic::error("Chronon couldn't inspect one of the merge input directories.")
                .cause(err.to_string())
                .fix("Check directory permissions and retry.")
        })?;
        if bundle_dirs.len() > 1 {
            return Err(CliDiagnostic::error(
                "Chronon found multiple unrelated merge bundles in one directory input.",
            )
            .detail(format!("Directory: {}", path.display()))
            .fix("Pass a narrower directory, or specify the exact `.bin` files to merge."));
        }

        if let Some(bundle_dir) = bundle_dirs.into_iter().next() {
            let bundle = MergeBundle::load(&bundle_dir).map_err(|err| {
                CliDiagnostic::error("Chronon couldn't load merge bundle metadata.")
                    .cause(err.to_string())
                    .fix("Check the bundle directory contents and retry.")
            })?;
            let bundle_specs = load_bundle_specs(&bundle, next_identity_group);
            next_identity_group.0 += 1;
            source_specs.extend(bundle_specs);
            continue;
        }

        if loose_spools.is_empty() {
            return Err(
                CliDiagnostic::error("Chronon couldn't find any binary profiles to merge in one of the input directories.")
                    .detail(format!("Directory: {}", path.display()))
                    .fix("Pass a directory containing `.bin`/`.chronon` files, or specify them explicitly."),
            );
        }

        for spool in loose_spools {
            source_specs.push(load_source_spec(spool, next_identity_group)?);
            next_identity_group.0 += 1;
        }
    }

    let mut shared_strings = FxHashSet::default();
    let mut sources = Vec::with_capacity(source_specs.len());
    let mut empty_spools = Vec::new();
    let mut binary_python_version: Option<(PathBuf, PythonVersion)> = None;
    // Opcode warnings only depend on (format, opcodes, python_version), and the
    // first two are loop-invariant — so dedupe by (major, minor) instead of
    // re-formatting the same warning string for every source.
    let mut warned_opcode_versions = FxHashSet::<(u8, u8)>::default();
    for spec in source_specs {
        let reader = ProfileReader::open(&spec.path)
            .map_err(|err| replay_open_diagnostic(&spec.path.display().to_string(), err))?;
        let python_version = reader.python_version().into();
        let sample_count = reader.sample_count();
        if sample_count > 0 && matches!(format, OutputFormat::Binary) {
            if let Some((first_path, first_version)) = &binary_python_version {
                if *first_version != python_version {
                    return Err(mixed_python_version_diagnostic(&[
                        (first_path.clone(), *first_version),
                        (spec.path.clone(), python_version),
                    ]));
                }
            } else {
                binary_python_version = Some((spec.path.clone(), python_version));
            }
        }
        let frame_table =
            build_frame_table_with_interner(&reader, &mut shared_strings).map_err(|error| {
                CliDiagnostic::error("Chronon couldn't read a merged input's frame table.")
                    .cause(error.to_string())
                    .fix("The file may be truncated or corrupted.")
            })?;
        let cursor = reader.replay_records().map_err(|err| {
            CliDiagnostic::error("Chronon couldn't open a merged replay input's sample stream.")
                .cause(err.to_string())
                .fix("Check that the file is readable and has not been replaced.")
        })?;
        let (cursor, has_records) = match cursor.prime() {
            Ok(primed) => primed,
            Err(err) => {
                return Err(CliDiagnostic::error(
                    "Chronon couldn't read one of the merged replay inputs.",
                )
                .cause(err.to_string())
                .fix("The file may be truncated or corrupted."));
            }
        };
        let opcode_plan = collector_factory::plan_opcode_labels(format, python_version, opcodes);
        if let Some(message) = opcode_plan.warning.as_deref() {
            if warned_opcode_versions.insert((python_version.major, python_version.minor)) {
                warn_with(CliDiagnostic::warning(message));
            }
        }
        let start_timestamp = reader.start_timestamp();
        let sample_interval = reader.sample_interval();
        let capture_metadata = reader.capture_metadata().cloned();
        drop(reader);
        let source = MergeSource {
            path: spec.path,
            sample_count,
            start_timestamp,
            sample_interval,
            python_version,
            frame_table,
            cursor,
            identity_group: spec.identity_group,
            process_name: spec.display_name,
            pid_fallback: spec.pid_fallback,
            opcode_labels: opcode_plan.labels,
            capture_metadata,
        };

        if has_records || source.sample_count > 0 {
            sources.push(source);
        } else {
            empty_spools.push(source.path.clone());
        }
    }

    if reject_empty_spools && sources.is_empty() && !empty_spools.is_empty() {
        return Err(empty_merge_spools_diagnostic(&empty_spools));
    }

    Ok(sources)
}

fn merge_input_metadata_diagnostic(path: &Path, error: &io::Error) -> CliDiagnostic {
    CliDiagnostic::error("Chronon couldn't inspect one of the requested merge inputs.")
        .cause(format!("{}: {error}", path.display()))
        .fix("Check that the input exists and is accessible, then retry.")
}

fn empty_merge_spools_diagnostic(paths: &[PathBuf]) -> CliDiagnostic {
    let preview = preview_with_remainder(paths, 3, |path| path.display().to_string());
    CliDiagnostic::error("Chronon found merge inputs, but every binary spool was empty.")
        .detail(format!("{} empty spool(s): {}", paths.len(), preview))
        .fix("The original profiling run did not collect any samples. Re-run the workload, or inspect why sampling produced empty spools.")
}

struct SourceSpec {
    path: PathBuf,
    identity_group: IdentityGroup,
    display_name: Option<String>,
    pid_fallback: i32,
}

fn load_bundle_specs(bundle: &MergeBundle, identity_group: IdentityGroup) -> Vec<SourceSpec> {
    bundle
        .manifest
        .processes
        .iter()
        .map(|process| SourceSpec {
            path: bundle.dir.join(&process.spool),
            identity_group,
            display_name: process.display_name.clone(),
            pid_fallback: process.pid,
        })
        .collect()
}

fn load_source_spec(
    path: PathBuf,
    identity_group: IdentityGroup,
) -> Result<SourceSpec, CliDiagnostic> {
    let metadata = read_process_metadata(&path).map_err(|err| {
        CliDiagnostic::error("Chronon couldn't read subprocess metadata for merged replay.")
            .cause(err.to_string())
            .fix("Check the spool directory and retry, or replay the `.bin` files explicitly.")
    })?;

    let pid_fallback = metadata.as_ref().map_or(0, |meta| meta.pid);
    let display_name = metadata.and_then(|meta| meta.display_name);
    Ok(SourceSpec {
        path,
        identity_group,
        display_name,
        pid_fallback,
    })
}

fn scan_merge_inputs(path: &Path) -> io::Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    fn walk(dir: &Path, bundles: &mut Vec<PathBuf>, spools: &mut Vec<PathBuf>) -> io::Result<()> {
        if merge_bundle::is_bundle_dir(dir) {
            bundles.push(dir.to_path_buf());
            return Ok(());
        }
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let file_type = entry.file_type()?;
            let entry_path = entry.path();
            if file_type.is_dir() {
                walk(&entry_path, bundles, spools)?;
            } else if file_type.is_file() && merge_bundle::is_binary_profile_path(&entry_path) {
                spools.push(entry_path);
            }
        }
        Ok(())
    }

    let mut bundles = Vec::new();
    let mut spools = Vec::new();
    walk(path, &mut bundles, &mut spools)?;
    bundles.sort();
    spools.sort();
    Ok((bundles, spools))
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::path::Path;

    use super::merge_input_metadata_diagnostic;

    #[test]
    fn merge_input_metadata_diagnostic_preserves_io_error() {
        let error = io::Error::new(io::ErrorKind::PermissionDenied, "access denied");
        let rendered = merge_input_metadata_diagnostic(Path::new("private.bin"), &error).render();

        assert!(rendered.contains("private.bin"));
        assert!(rendered.contains("access denied"));
    }
}
