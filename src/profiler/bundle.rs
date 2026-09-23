//! Merge bundle construction, persistence, and loading.

use std::borrow::Cow;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use chronon_formats::collectors::sidecar_path;
use serde::{Deserialize, Serialize};

const BUNDLE_SUFFIX: &str = "chronon.d";
const MANIFEST_FILENAME: &str = "merge-session.json";
const PROCESS_METADATA_SUFFIX: &str = "process.meta";

/// How a profiling run participates in subprocess profile merging.
pub enum BundleConfig {
    /// Root process that owns the final merge and optional downsampling.
    MergeRoot {
        /// Directory containing one spool per profiled process.
        bundle_dir: PathBuf,
        /// Keep one out of every `stride` samples during the final merge.
        downsample_stride: Option<NonZeroUsize>,
    },
    /// Child process that writes only its own spool into an existing bundle.
    ChildSpool {
        /// Bundle directory created by the root profiler.
        bundle_dir: PathBuf,
    },
}

impl BundleConfig {
    #[must_use]
    pub fn merge_root(output: &str, downsample_stride: Option<NonZeroUsize>) -> Self {
        Self::MergeRoot {
            bundle_dir: bundle_dir_for_output(output),
            downsample_stride,
        }
    }

    #[must_use]
    pub fn child_spool(bundle_dir: PathBuf) -> Self {
        Self::ChildSpool { bundle_dir }
    }

    #[must_use]
    pub fn bundle_dir(&self) -> &Path {
        match self {
            Self::MergeRoot { bundle_dir, .. } | Self::ChildSpool { bundle_dir } => bundle_dir,
        }
    }

    #[must_use]
    pub fn is_merge_root(&self) -> bool {
        matches!(self, Self::MergeRoot { .. })
    }

    #[must_use]
    pub fn is_child_spool(&self) -> bool {
        matches!(self, Self::ChildSpool { .. })
    }

    #[must_use]
    pub fn merge_root_downsample(&self) -> Option<NonZeroUsize> {
        match self {
            Self::MergeRoot {
                downsample_stride, ..
            } => *downsample_stride,
            Self::ChildSpool { .. } => None,
        }
    }
}

#[must_use]
pub fn is_binary_profile_path(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|ext| ext.to_str()),
        Some("bin") | Some("chronon")
    )
}

#[must_use]
pub fn is_bundle_dir(path: &Path) -> bool {
    has_sidecar_suffix(path, BUNDLE_SUFFIX)
}

/// Whether the file name ends in `.<suffix>`, as produced by [`sidecar_path`].
#[must_use]
fn has_sidecar_suffix(path: &Path, suffix: &str) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix(suffix))
        .is_some_and(|stem| stem.ends_with('.'))
}

#[derive(Debug, PartialEq)]
/// Process identity stored beside one child spool.
pub struct ProcessMetadata {
    pub pid: i32,
    /// Name shown in merged output when available.
    pub display_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
/// One process entry in a merge manifest.
pub struct MergeManifestProcess {
    pub pid: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Spool filename relative to the bundle directory.
    pub spool: String,
}

impl MergeManifestProcess {
    fn from_metadata(meta: ProcessMetadata, spool: String) -> Self {
        Self {
            pid: meta.pid,
            display_name: meta.display_name,
            spool,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
/// Description of the process spools that form one merged profile.
pub struct MergeManifest {
    pub version: u32,
    created_at_unix_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    final_output: Option<String>,
    #[serde(default)]
    /// Valid process spool entries.
    pub processes: Vec<MergeManifestProcess>,
}

impl MergeManifest {
    pub fn new(
        final_output: Option<String>,
        processes: Vec<MergeManifestProcess>,
    ) -> io::Result<Self> {
        let created_at_unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_millis()
            .try_into()
            .map_err(io::Error::other)?;
        Ok(Self {
            version: 1,
            created_at_unix_ms,
            final_output,
            processes,
        })
    }
}

#[derive(Debug, PartialEq)]
/// Loaded bundle directory and its sanitized manifest.
pub struct MergeBundle {
    pub dir: PathBuf,
    /// Stored manifest, or one rebuilt from spool filenames.
    pub manifest: MergeManifest,
}

impl MergeBundle {
    pub fn load(dir: &Path) -> io::Result<Self> {
        let manifest = match read_manifest(dir)? {
            Some(manifest) => sanitize_manifest(manifest),
            None => build_manifest_from_bundle(dir, None)?,
        };
        Ok(Self {
            dir: dir.to_path_buf(),
            manifest,
        })
    }
}

#[must_use]
fn bundle_dir_for_output(output: &str) -> PathBuf {
    sidecar_path(Path::new(output), BUNDLE_SUFFIX)
}

#[must_use]
pub fn spool_path_for_process(bundle_dir: &Path, pid: i32) -> PathBuf {
    bundle_dir.join(format!("process.{pid}.bin"))
}

/// Scratch bundle for the current live snapshot generation.
///
/// The `.chronon.d` suffix preserves PID recovery from `process.<pid>.bin`
/// names, while the final merge ignores this nested cache.
const LIVE_SNAPSHOT_DIR_NAME: &str = "live-snapshot.chronon.d";

/// Path to a bundle's live-snapshot scratch directory.
#[must_use]
pub fn live_snapshot_dir(bundle_dir: &Path) -> PathBuf {
    bundle_dir.join(LIVE_SNAPSHOT_DIR_NAME)
}

#[must_use]
fn process_metadata_path(spool_path: &Path) -> PathBuf {
    sidecar_path(spool_path, PROCESS_METADATA_SUFFIX)
}

#[must_use]
fn manifest_path(bundle_dir: &Path) -> PathBuf {
    bundle_dir.join(MANIFEST_FILENAME)
}

pub fn ensure_bundle_dir(bundle_dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(bundle_dir)
}

/// Classification of a file name found in a bundle directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpoolName {
    /// Not shaped like `process.<pid>.<bin|chronon>`.
    NotSpool,
    /// Process spool for a positive PID.
    Spool(i32),
    /// Spool-shaped name whose PID is not a positive integer.
    Invalid,
}

#[must_use]
fn classify_spool_name(name: &str) -> SpoolName {
    let Some((pid, extension)) = name
        .strip_prefix("process.")
        .and_then(|rest| rest.rsplit_once('.'))
    else {
        return SpoolName::NotSpool;
    };
    if pid.contains('.') || !matches!(extension, "bin" | "chronon") {
        return SpoolName::NotSpool;
    }
    match pid.parse() {
        Ok(pid) if pid > 0 => SpoolName::Spool(pid),
        _ => SpoolName::Invalid,
    }
}

#[must_use]
fn is_process_metadata_path(path: &Path) -> bool {
    has_sidecar_suffix(path, PROCESS_METADATA_SUFFIX)
}

fn bundle_process_spools(bundle_dir: &Path) -> io::Result<Vec<(PathBuf, i32)>> {
    let mut spools = Vec::new();

    for entry in std::fs::read_dir(bundle_dir)? {
        let entry = entry?;
        let path = entry.path();
        let Some(file_name) = path.file_name().and_then(OsStr::to_str) else {
            continue;
        };
        match classify_spool_name(file_name) {
            SpoolName::NotSpool => {}
            SpoolName::Spool(pid) => spools.push((path, pid)),
            SpoolName::Invalid => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid process spool filename: {}", path.display()),
                ));
            }
        }
    }

    spools.sort();
    Ok(spools)
}

pub fn reset_bundle_dir(bundle_dir: &Path) -> io::Result<()> {
    ensure_bundle_dir(bundle_dir)?;

    // Remove only files owned by the bundle format. Leave unrelated files and
    // nested live-snapshot directories in place.
    for entry in std::fs::read_dir(bundle_dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }

        let is_manifest = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name == MANIFEST_FILENAME);
        if is_binary_profile_path(&path) || is_process_metadata_path(&path) || is_manifest {
            std::fs::remove_file(path)?;
        }
    }

    Ok(())
}

pub fn write_process_metadata(spool_path: &Path, metadata: &ProcessMetadata) -> io::Result<()> {
    let mut file = File::create(process_metadata_path(spool_path))?;
    writeln!(file, "pid {}", metadata.pid)?;
    if let Some(name) = metadata.display_name.as_deref() {
        writeln!(file, "name {}", sanitize_inline(name))?;
    }
    Ok(())
}

pub fn read_process_metadata(spool_path: &Path) -> io::Result<Option<ProcessMetadata>> {
    let Some(contents) = read_optional_to_string(&process_metadata_path(spool_path))? else {
        return Ok(None);
    };

    let mut pid: Option<i32> = None;
    let mut display_name: Option<String> = None;
    for line in contents.lines() {
        let (key, value) = split_kv(line);
        match key {
            "pid" => pid = Some(parse_metadata_field("pid", value)?),
            "name" => display_name = Some(value.to_string()),
            _ => {}
        }
    }

    let pid = pid.ok_or_else(|| io::Error::other("process metadata missing 'pid'"))?;
    Ok(Some(ProcessMetadata { pid, display_name }))
}

pub fn write_manifest(bundle_dir: &Path, manifest: &MergeManifest) -> io::Result<()> {
    let mut writer = BufWriter::new(File::create(manifest_path(bundle_dir))?);
    // Keep all user-derived strings on one logical line before writing JSON.
    let stored = manifest.sanitized_for_storage();
    serde_json::to_writer_pretty(&mut writer, &stored)
        .map_err(|error| manifest_json_error("could not serialize merge manifest", error))?;
    writeln!(writer)?;
    writer.flush()
}

fn read_manifest(bundle_dir: &Path) -> io::Result<Option<MergeManifest>> {
    let Some(contents) = read_optional_to_string(&manifest_path(bundle_dir))? else {
        return Ok(None);
    };

    serde_json::from_str(&contents)
        .map(Some)
        .map_err(|error| manifest_json_error("invalid merge manifest JSON", error))
}

#[derive(Debug, thiserror::Error)]
#[error("{context}: {source}")]
struct ManifestJsonError {
    context: &'static str,
    #[source]
    source: serde_json::Error,
}

fn manifest_json_error(context: &'static str, source: serde_json::Error) -> io::Error {
    let kind = source.io_error_kind().unwrap_or(io::ErrorKind::InvalidData);
    io::Error::new(kind, ManifestJsonError { context, source })
}

fn split_kv(line: &str) -> (&str, &str) {
    line.split_once(' ').unwrap_or((line, ""))
}

fn read_optional_to_string(path: &Path) -> io::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(contents) => Ok(Some(contents)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

#[derive(Debug, thiserror::Error)]
#[error("invalid value for '{field}': {value:?}: {source}")]
struct MetadataFieldParseError<E> {
    field: String,
    value: String,
    #[source]
    source: E,
}

fn parse_metadata_field<T>(field: &str, value: &str) -> io::Result<T>
where
    T: std::str::FromStr,
    T::Err: std::error::Error + Send + Sync + 'static,
{
    value.parse::<T>().map_err(|source| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            MetadataFieldParseError {
                field: field.to_string(),
                value: value.to_string(),
                source,
            },
        )
    })
}

fn sanitize_inline(value: &str) -> Cow<'_, str> {
    if value.contains(['\n', '\r']) {
        Cow::Owned(value.replace(['\n', '\r'], " "))
    } else {
        Cow::Borrowed(value)
    }
}

impl MergeManifest {
    fn sanitized_for_storage(&self) -> Self {
        Self {
            version: self.version,
            created_at_unix_ms: self.created_at_unix_ms,
            final_output: self
                .final_output
                .as_deref()
                .map(|output| sanitize_inline(output).into_owned()),
            processes: self
                .processes
                .iter()
                .map(|process| MergeManifestProcess {
                    pid: process.pid,
                    display_name: process
                        .display_name
                        .as_deref()
                        .filter(|name| !name.is_empty())
                        .map(|name| sanitize_inline(name).into_owned()),
                    spool: process.spool.clone(),
                })
                .collect(),
        }
    }
}

#[must_use]
fn sanitize_manifest(mut manifest: MergeManifest) -> MergeManifest {
    // A stored spool is always a plain process filename. Ignore path-like or
    // unrelated entries before callers join them with the bundle directory.
    manifest
        .processes
        .retain(|process| matches!(classify_spool_name(&process.spool), SpoolName::Spool(_)));
    manifest
}

pub fn build_manifest_from_bundle(
    bundle_dir: &Path,
    final_output: Option<&str>,
) -> io::Result<MergeManifest> {
    let mut processes = Vec::new();
    for (spool, spool_pid) in bundle_process_spools(bundle_dir)? {
        let metadata = read_process_metadata(&spool)?;
        let Some(file_name) = spool.file_name().and_then(OsStr::to_str) else {
            continue;
        };
        let spool_name = file_name.to_string();
        let process = match metadata {
            Some(meta) => MergeManifestProcess::from_metadata(meta, spool_name),
            None => MergeManifestProcess {
                pid: spool_pid,
                display_name: None,
                spool: spool_name,
            },
        };
        processes.push(process);
    }

    MergeManifest::new(final_output.map(ToOwned::to_owned), processes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn process_metadata_roundtrip() {
        let dir = TempDir::new().expect("tempdir");
        let spool = dir.path().join("process.123.bin");
        std::fs::write(&spool, b"").expect("write spool");

        let expected = ProcessMetadata {
            pid: 123,
            display_name: Some("python3.14".to_string()),
        };
        write_process_metadata(&spool, &expected).expect("write metadata");

        let actual = read_process_metadata(&spool)
            .expect("read metadata")
            .expect("metadata present");
        assert_eq!(actual, expected);
    }

    #[test]
    fn process_metadata_roundtrip_without_display_name() {
        let dir = TempDir::new().expect("tempdir");
        let spool = dir.path().join("process.7.bin");
        std::fs::write(&spool, b"").expect("write spool");

        let expected = ProcessMetadata {
            pid: 7,
            display_name: None,
        };
        write_process_metadata(&spool, &expected).expect("write metadata");

        let actual = read_process_metadata(&spool)
            .expect("read metadata")
            .expect("metadata present");
        assert_eq!(actual, expected);
    }

    #[test]
    fn manifest_roundtrip() {
        let dir = TempDir::new().expect("tempdir");
        let bundle_dir = dir.path().join("profile.json.chronon.d");
        std::fs::create_dir_all(&bundle_dir).expect("create bundle");

        let expected = MergeManifest {
            version: 1,
            created_at_unix_ms: 1_745_318_400_000,
            final_output: Some("/tmp/output with spaces.json".to_string()),
            processes: vec![
                MergeManifestProcess {
                    pid: 123,
                    display_name: Some("python3.14".to_string()),
                    spool: "process.123.bin".to_string(),
                },
                MergeManifestProcess {
                    pid: 456,
                    display_name: None,
                    spool: "process.456.bin".to_string(),
                },
            ],
        };
        write_manifest(&bundle_dir, &expected).expect("write manifest");

        let encoded = std::fs::read_to_string(manifest_path(&bundle_dir)).expect("read JSON");
        let json: serde_json::Value = serde_json::from_str(&encoded).expect("valid JSON manifest");
        assert_eq!(json["version"], 1);
        assert_eq!(json["processes"].as_array().map(Vec::len), Some(2));

        let actual = MergeBundle::load(&bundle_dir).expect("load bundle");
        assert_eq!(actual.dir, bundle_dir);
        assert_eq!(actual.manifest, expected);
    }

    #[test]
    fn manifest_roundtrip_without_final_output() {
        let dir = TempDir::new().expect("tempdir");
        let bundle_dir = dir.path().join("profile.json.chronon.d");
        std::fs::create_dir_all(&bundle_dir).expect("create bundle");

        let expected = MergeManifest {
            version: 1,
            created_at_unix_ms: 42,
            final_output: None,
            processes: vec![MergeManifestProcess {
                pid: 9,
                display_name: None,
                spool: "process.9.bin".to_string(),
            }],
        };
        write_manifest(&bundle_dir, &expected).expect("write manifest");

        let actual = read_manifest(&bundle_dir)
            .expect("read manifest")
            .expect("manifest present");
        assert_eq!(actual, expected);
    }

    #[test]
    fn manifest_sanitizes_newlines_in_strings() {
        let dir = TempDir::new().expect("tempdir");
        let bundle_dir = dir.path().join("profile.json.chronon.d");
        std::fs::create_dir_all(&bundle_dir).expect("create bundle");

        let manifest = MergeManifest {
            version: 1,
            created_at_unix_ms: 1,
            final_output: Some("a\nb".to_string()),
            processes: vec![MergeManifestProcess {
                pid: 1,
                display_name: Some("name\nwith\rnewlines".to_string()),
                spool: "process.1.bin".to_string(),
            }],
        };
        write_manifest(&bundle_dir, &manifest).expect("write manifest");

        let actual = read_manifest(&bundle_dir)
            .expect("read manifest")
            .expect("manifest present");
        assert_eq!(actual.final_output.as_deref(), Some("a b"));
        assert_eq!(
            actual.processes[0].display_name.as_deref(),
            Some("name with newlines"),
        );
    }

    #[test]
    fn malformed_manifest_reports_json_context() {
        let dir = TempDir::new().expect("tempdir");
        std::fs::write(manifest_path(dir.path()), r#"{"version": 1,"#)
            .expect("write malformed manifest");

        let error = read_manifest(dir.path()).expect_err("malformed manifest should fail");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(
            error.to_string().contains("invalid merge manifest JSON"),
            "{error}"
        );
    }

    #[test]
    fn manifest_requires_version_and_creation_time() {
        let dir = TempDir::new().expect("tempdir");
        std::fs::write(manifest_path(dir.path()), r#"{"processes": []}"#)
            .expect("write incomplete manifest");

        let error = read_manifest(dir.path()).expect_err("incomplete manifest should fail");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(
            error.to_string().contains("missing field `version`"),
            "{error}"
        );
    }

    #[test]
    fn build_manifest_from_bundle_ignores_snapshot_spools() {
        let dir = TempDir::new().expect("tempdir");
        let bundle_dir = dir.path().join("profile.gecko.json.chronon.d");
        std::fs::create_dir_all(&bundle_dir).expect("create bundle");

        let spool = bundle_dir.join("process.123.bin");
        let snapshot = bundle_dir.join("process.123.001.bin");
        std::fs::write(&spool, b"spool").expect("write spool");
        std::fs::write(&snapshot, b"snapshot").expect("write snapshot");

        let manifest = build_manifest_from_bundle(&bundle_dir, None).expect("build manifest");
        assert_eq!(manifest.processes.len(), 1);
        assert_eq!(manifest.processes[0].pid, 123);
        assert_eq!(manifest.processes[0].spool, "process.123.bin");
    }

    #[test]
    fn classify_spool_name_cases() {
        for (name, expected) in [
            ("process.1.bin", SpoolName::Spool(1)),
            ("process.42.chronon", SpoolName::Spool(42)),
            ("process.+7.bin", SpoolName::Spool(7)),
            ("process.0.bin", SpoolName::Invalid),
            ("process.-3.bin", SpoolName::Invalid),
            ("process..bin", SpoolName::Invalid),
            ("process.abc.chronon", SpoolName::Invalid),
            ("process.99999999999.bin", SpoolName::Invalid),
            ("process.1.001.bin", SpoolName::NotSpool),
            ("process.1.bin.process.meta", SpoolName::NotSpool),
            ("process.1.json", SpoolName::NotSpool),
            ("process.1.bin.", SpoolName::NotSpool),
            ("process.1", SpoolName::NotSpool),
            ("process", SpoolName::NotSpool),
            ("Process.1.bin", SpoolName::NotSpool),
            ("merge-session.json", SpoolName::NotSpool),
            ("../process.1.bin", SpoolName::NotSpool),
        ] {
            assert_eq!(classify_spool_name(name), expected, "{name}");
        }
    }

    #[test]
    fn sidecar_suffix_requires_separator() {
        assert!(is_bundle_dir(Path::new("/x/out.json.chronon.d")));
        assert!(is_bundle_dir(Path::new(".chronon.d")));
        assert!(!is_bundle_dir(Path::new("/x/chronon.d")));
        assert!(!is_bundle_dir(Path::new("/x/outchronon.d")));
        assert!(is_process_metadata_path(Path::new(
            "process.1.bin.process.meta"
        )));
        assert!(!is_process_metadata_path(Path::new("process.meta")));
        assert!(!is_process_metadata_path(Path::new("xprocess.meta")));
    }

    #[test]
    fn build_manifest_from_bundle_rejects_invalid_process_pid() {
        let dir = TempDir::new().expect("tempdir");
        std::fs::write(dir.path().join("process.invalid.bin"), b"").expect("write spool");

        let error = build_manifest_from_bundle(dir.path(), None)
            .expect_err("invalid process spool PID should fail");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }
}
