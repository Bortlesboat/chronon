//! Discover the spool files (and bundle directories) that feed merged replay.

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};

use rustc_hash::{FxHashMap, FxHashSet};

use chronon_formats::collectors::binary_format::ProfileReader;

use crate::cli::collector_factory;
use crate::cli::merge_bundle::{self, read_process_metadata, MergeManifestProcess};
use crate::cli::output::{warn_with, CliDiagnostic};
use crate::cli::OutputFormat;

use super::frame_table::build_frame_table_with_interner;
use super::merge::{
    load_or_build_manifest, next_owned_record, preview_with_remainder, MergeSource,
};
use super::single::replay_open_diagnostic;
use super::types::{IdentityGroup, ProcessRank};

pub(super) fn discover_merge_sources(
    inputs: &[String],
    format: OutputFormat,
    opcodes: bool,
) -> Result<Vec<MergeSource>, CliDiagnostic> {
    let mut source_specs = Vec::new();
    let mut next_rank = ProcessRank(0);
    let mut next_identity_group = IdentityGroup(0);

    for raw in inputs {
        let path = PathBuf::from(raw);
        let file_type = path.metadata().map(|m| m.file_type()).map_err(|_| {
            CliDiagnostic::error("Chronon couldn't find one of the requested merge inputs.")
                .detail(format!("Missing path: {}", path.display()))
                .fix("Check the input path and retry.")
        })?;

        if file_type.is_file() {
            if merge_bundle::is_binary_profile_path(&path) {
                source_specs.push(load_source_spec(
                    path,
                    None,
                    next_rank,
                    next_identity_group,
                )?);
                next_rank.0 += 1;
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

        let bundle_dirs = find_bundle_dirs(&path).map_err(|err| {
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
            let bundle_specs = load_bundle_specs(&bundle_dir, next_rank, next_identity_group)?;
            next_rank.0 += bundle_specs.len();
            next_identity_group.0 += 1;
            source_specs.extend(bundle_specs);
            continue;
        }

        let loose_spools = find_binary_spools_recursive(&path).map_err(|err| {
            CliDiagnostic::error("Chronon couldn't scan one of the merge input directories.")
                .cause(err.to_string())
                .fix("Check directory permissions and retry.")
        })?;
        if loose_spools.is_empty() {
            return Err(
                CliDiagnostic::error("Chronon couldn't find any binary profiles to merge in one of the input directories.")
                    .detail(format!("Directory: {}", path.display()))
                    .fix("Pass a directory containing `.bin`/`.chronon` files, or specify them explicitly."),
            );
        }

        for spool in loose_spools {
            source_specs.push(load_source_spec(
                spool,
                None,
                next_rank,
                next_identity_group,
            )?);
            next_rank.0 += 1;
            next_identity_group.0 += 1;
        }
    }

    let mut shared_strings = FxHashMap::default();
    let mut sources = Vec::with_capacity(source_specs.len());
    let mut empty_spools = Vec::new();
    // Opcode warnings only depend on (format, opcodes, python_version), and the
    // first two are loop-invariant — so dedupe by (major, minor) instead of
    // re-formatting the same warning string for every source.
    let mut warned_opcode_versions = FxHashSet::<(u8, u8)>::default();
    for spec in source_specs {
        let reader = ProfileReader::open(&spec.path)
            .map_err(|err| replay_open_diagnostic(&spec.path.display().to_string(), err))?;
        let frame_table = build_frame_table_with_interner(&reader, &mut shared_strings);
        let mut cursor = reader.replay_records();
        let next_record = next_owned_record(&mut cursor).map_err(|err| {
            CliDiagnostic::error("Chronon couldn't read one of the merged replay inputs.")
                .cause(err)
                .fix("The file may be truncated or corrupted.")
        })?;
        let python_version = reader.python_version().into();
        let opcode_plan = collector_factory::plan_opcode_labels(format, python_version, opcodes);
        if let Some(message) = opcode_plan.warning.as_deref() {
            if warned_opcode_versions.insert((python_version.major, python_version.minor)) {
                warn_with(CliDiagnostic::warning(message));
            }
        }
        let sample_count = reader.sample_count();
        let start_timestamp = reader.start_timestamp();
        let sample_interval = reader.sample_interval();
        drop(reader);
        let source = MergeSource {
            path: spec.path,
            sample_count,
            start_timestamp,
            sample_interval,
            frame_table,
            cursor,
            next_record,
            cached_frame_list: None,
            process_rank: spec.process_rank,
            identity_group: spec.identity_group,
            process_name: spec.display_name,
            pid_fallback: spec.pid_fallback,
            opcode_labels: opcode_plan.labels,
        };

        if source.next_record.is_some() || source.sample_count > 0 {
            sources.push(source);
        } else {
            empty_spools.push(source.path.clone());
        }
    }

    if sources.is_empty() && !empty_spools.is_empty() {
        return Err(empty_merge_spools_diagnostic(&empty_spools));
    }

    Ok(sources)
}

fn empty_merge_spools_diagnostic(paths: &[PathBuf]) -> CliDiagnostic {
    let preview = preview_with_remainder(paths, 3, |path| path.display().to_string());
    CliDiagnostic::error("Chronon found merge inputs, but every binary spool was empty.")
        .detail(format!("{} empty spool(s): {}", paths.len(), preview))
        .fix("The original profiling run did not collect any samples. Re-run the workload, or inspect why sampling produced empty spools.")
}

struct SourceSpec {
    path: PathBuf,
    process_rank: ProcessRank,
    identity_group: IdentityGroup,
    display_name: Option<String>,
    pid_fallback: i32,
}

fn load_bundle_specs(
    bundle_dir: &Path,
    start_rank: ProcessRank,
    identity_group: IdentityGroup,
) -> Result<Vec<SourceSpec>, CliDiagnostic> {
    let manifest = load_or_build_manifest(bundle_dir)?;

    manifest
        .processes
        .into_iter()
        .enumerate()
        .map(|(idx, process)| {
            load_source_spec(
                bundle_dir.join(&process.spool),
                Some(process),
                ProcessRank(start_rank.0 + idx),
                identity_group,
            )
        })
        .collect()
}

fn load_source_spec(
    path: PathBuf,
    process: Option<MergeManifestProcess>,
    process_rank: ProcessRank,
    identity_group: IdentityGroup,
) -> Result<SourceSpec, CliDiagnostic> {
    let metadata = match process {
        Some(process) => Some(process),
        None => read_process_metadata(&path)
            .map_err(|err| {
                CliDiagnostic::error("Chronon couldn't read subprocess metadata for merged replay.")
                    .cause(err.to_string())
                    .fix("Check the spool directory and retry, or replay the `.bin` files explicitly.")
            })?
            .map(|meta| {
                let spool = path
                    .file_name()
                    .and_then(OsStr::to_str)
                    .unwrap_or_default()
                    .to_owned();
                MergeManifestProcess::from_metadata(meta, spool)
            }),
    };

    let pid_fallback = metadata.as_ref().map_or(0, |meta| meta.pid);
    let display_name = metadata.and_then(|meta| meta.display_name);
    Ok(SourceSpec {
        path,
        process_rank,
        identity_group,
        display_name,
        pid_fallback,
    })
}

fn find_bundle_dirs(path: &Path) -> io::Result<Vec<PathBuf>> {
    if merge_bundle::is_bundle_dir(path) {
        return Ok(vec![path.to_path_buf()]);
    }

    let mut bundles = Vec::new();
    scan_dirs(path, &mut |dir| {
        if merge_bundle::is_bundle_dir(dir) {
            bundles.push(dir.to_path_buf());
        }
        Ok(())
    })?;
    bundles.sort();
    Ok(bundles)
}

fn find_binary_spools_recursive(path: &Path) -> io::Result<Vec<PathBuf>> {
    fn walk(dir: &Path, spools: &mut Vec<PathBuf>) -> io::Result<()> {
        if merge_bundle::is_bundle_dir(dir) {
            return Ok(());
        }
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let file_type = entry.file_type()?;
            let entry_path = entry.path();
            if file_type.is_dir() {
                walk(&entry_path, spools)?;
            } else if file_type.is_file() && merge_bundle::is_binary_profile_path(&entry_path) {
                spools.push(entry_path);
            }
        }
        Ok(())
    }

    let mut spools = Vec::new();
    walk(path, &mut spools)?;
    spools.sort();
    Ok(spools)
}

fn scan_dirs(path: &Path, f: &mut impl FnMut(&Path) -> io::Result<()>) -> io::Result<()> {
    f(path)?;
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            scan_dirs(&entry.path(), f)?;
        }
    }
    Ok(())
}
