//! Discovery and preparation of inputs for merged replay.

use std::io;
use std::path::{Path, PathBuf};

use rustc_hash::FxHashSet;

use chronon_formats::collectors::binary_format::{Error as BinaryProfileError, ProfileReader};

use crate::profiler::bundle::{self as merge_bundle, read_process_metadata, MergeBundle};
use crate::profiler::collector::{self, OutputFormat};
use crate::profiler::PythonVersion;

use super::{FrameTableBuilder, IdentityGroup, MergeSource};

/// Explicit profile paths or one already loaded capture bundle.
pub(crate) enum MergeSourceInput<'a> {
    Paths(&'a [PathBuf]),
    Bundle(&'a MergeBundle),
}

#[derive(Debug, thiserror::Error)]
/// Failure while locating and opening merged replay sources.
pub(crate) enum MergeDiscoveryError {
    #[error("could not inspect merge input {}", path.display())]
    InputMetadata {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("merge input is not a Chronon binary profile: {}", path.display())]
    NotBinaryProfile { path: PathBuf },
    #[error("could not scan merge input directory {}", path.display())]
    ScanDirectory {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("multiple unrelated merge bundles were found in {}", path.display())]
    MultipleBundles { path: PathBuf },
    #[error("could not load merge bundle {}", path.display())]
    LoadBundle {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("no binary profiles were found in {}", path.display())]
    NoBinaryProfiles { path: PathBuf },
    #[error("could not read subprocess metadata for {}", path.display())]
    ProcessMetadata {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("could not open replay input {}", path.display())]
    OpenProfile {
        path: PathBuf,
        #[source]
        source: BinaryProfileError,
    },
    #[error("binary merge inputs use different Python versions")]
    MixedPythonVersions(Vec<(PathBuf, PythonVersion)>),
    #[error("could not read the frame table from {}", path.display())]
    FrameTable {
        path: PathBuf,
        #[source]
        source: BinaryProfileError,
    },
    #[error("could not open the sample stream from {}", path.display())]
    OpenSamples {
        path: PathBuf,
        #[source]
        source: BinaryProfileError,
    },
    #[error("could not read samples from {}", path.display())]
    ReadSamples {
        path: PathBuf,
        #[source]
        source: BinaryProfileError,
    },
    #[error("every discovered merge spool was empty")]
    AllSpoolsEmpty(Vec<PathBuf>),
}

/// Discover input spools and prepare their frame tables and replay cursors.
pub(crate) fn discover_merge_sources(
    input: MergeSourceInput<'_>,
    format: OutputFormat,
    opcodes: bool,
    on_warning: &mut impl FnMut(&str),
) -> Result<Vec<MergeSource>, MergeDiscoveryError> {
    let mut source_specs = Vec::new();
    let mut next_identity_group = IdentityGroup(0);
    // An empty process spool is valid inside a bundle. Explicit path replay
    // treats an all-empty selection as a user error.
    let reject_empty_spools = matches!(input, MergeSourceInput::Paths(_));
    let path_inputs = match input {
        MergeSourceInput::Paths(inputs) => Some(inputs),
        MergeSourceInput::Bundle(bundle) => {
            source_specs.extend(load_bundle_specs(bundle, next_identity_group));
            None
        }
    };

    for path in path_inputs.into_iter().flatten() {
        let file_type = path
            .metadata()
            .map(|metadata| metadata.file_type())
            .map_err(|source| MergeDiscoveryError::InputMetadata {
                path: path.clone(),
                source,
            })?;

        if file_type.is_file() {
            if merge_bundle::is_binary_profile_path(path) {
                source_specs.push(load_source_spec(path.clone(), next_identity_group)?);
                next_identity_group.0 += 1;
                continue;
            }
            return Err(MergeDiscoveryError::NotBinaryProfile { path: path.clone() });
        }

        let (bundle_dirs, loose_spools) =
            scan_merge_inputs(path).map_err(|source| MergeDiscoveryError::ScanDirectory {
                path: path.clone(),
                source,
            })?;
        if bundle_dirs.len() > 1 {
            return Err(MergeDiscoveryError::MultipleBundles { path: path.clone() });
        }

        if let Some(bundle_dir) = bundle_dirs.into_iter().next() {
            let bundle = MergeBundle::load(&bundle_dir).map_err(|source| {
                MergeDiscoveryError::LoadBundle {
                    path: bundle_dir,
                    source,
                }
            })?;
            // Spools in one bundle already share a process-ID namespace.
            source_specs.extend(load_bundle_specs(&bundle, next_identity_group));
            next_identity_group.0 += 1;
            continue;
        }

        if loose_spools.is_empty() {
            return Err(MergeDiscoveryError::NoBinaryProfiles { path: path.clone() });
        }

        for spool in loose_spools {
            source_specs.push(load_source_spec(spool, next_identity_group)?);
            next_identity_group.0 += 1;
        }
    }

    prepare_sources(
        source_specs,
        format,
        opcodes,
        reject_empty_spools,
        on_warning,
    )
}

/// Open discovered spools and unify their frame tables and metadata checks.
fn prepare_sources(
    source_specs: Vec<SourceSpec>,
    format: OutputFormat,
    opcodes: bool,
    reject_empty_spools: bool,
    on_warning: &mut impl FnMut(&str),
) -> Result<Vec<MergeSource>, MergeDiscoveryError> {
    let mut frame_tables = FrameTableBuilder::default();
    let mut sources = Vec::with_capacity(source_specs.len());
    let mut empty_spools = Vec::new();
    let mut binary_python_version: Option<(PathBuf, PythonVersion)> = None;
    let mut warned_opcode_versions = FxHashSet::<(u8, u8)>::default();

    for spec in source_specs {
        let reader =
            ProfileReader::open(&spec.path).map_err(|source| MergeDiscoveryError::OpenProfile {
                path: spec.path.clone(),
                source,
            })?;
        let python_version = reader.python_version().into();
        let sample_count = reader.sample_count();
        if sample_count > 0 && format == OutputFormat::Binary {
            if let Some((first_path, first_version)) = &binary_python_version {
                if *first_version != python_version {
                    return Err(MergeDiscoveryError::MixedPythonVersions(vec![
                        (first_path.clone(), *first_version),
                        (spec.path, python_version),
                    ]));
                }
            } else {
                binary_python_version = Some((spec.path.clone(), python_version));
            }
        }
        let frame_table =
            frame_tables
                .build(&reader)
                .map_err(|source| MergeDiscoveryError::FrameTable {
                    path: spec.path.clone(),
                    source,
                })?;
        let cursor =
            reader
                .replay_records()
                .map_err(|source| MergeDiscoveryError::OpenSamples {
                    path: spec.path.clone(),
                    source,
                })?;
        // Prime before dropping the reader because the cursor owns the file
        // handle and must also distinguish an empty stream from bad input.
        let (cursor, has_records) =
            cursor
                .prime()
                .map_err(|source| MergeDiscoveryError::ReadSamples {
                    path: spec.path.clone(),
                    source,
                })?;
        let opcode_plan = collector::plan_opcode_labels(format, python_version, opcodes);
        if let Some(message) = opcode_plan.warning.as_deref() {
            if warned_opcode_versions.insert((python_version.major, python_version.minor)) {
                on_warning(message);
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
        return Err(MergeDiscoveryError::AllSpoolsEmpty(empty_spools));
    }

    Ok(sources)
}

/// A replay input after path discovery but before its profile is opened.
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
) -> Result<SourceSpec, MergeDiscoveryError> {
    let metadata =
        read_process_metadata(&path).map_err(|source| MergeDiscoveryError::ProcessMetadata {
            path: path.clone(),
            source,
        })?;
    Ok(SourceSpec {
        pid_fallback: metadata.as_ref().map_or(0, |value| value.pid),
        display_name: metadata.and_then(|value| value.display_name),
        path,
        identity_group,
    })
}

/// Find bundle roots and loose profiles without descending into a bundle.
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
