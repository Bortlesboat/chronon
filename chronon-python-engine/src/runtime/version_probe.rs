//! Best-effort Python version detection for unsupported-runtime diagnostics.
//!
//! Scans the `.rodata` section of Python binaries on disk for `PY_VERSION`,
//! a null-terminated C string literal (e.g. `"3.11.15"`). Null-byte boundaries
//! prevent false positives from embedded strings like `GLIBC_2.28`.

use std::fmt;
use std::path::Path;
use std::sync::OnceLock;

#[cfg(target_os = "linux")]
use chronon_process::startup::lib_name_matches_libpython;
use chronon_process::startup::{is_python_executable_name, is_python_module};
use regex::bytes::Regex;

#[cfg(target_os = "linux")]
use goblin::elf::Elf;
#[cfg(not(target_os = "linux"))]
use object::{Object, ObjectSection, SectionKind};

#[cfg(target_os = "linux")]
use super::search::parse_proc_maps;

const MAX_VERSION_SCAN_BYTES_PER_REGION: usize = 1024 * 1024;
#[cfg(not(target_os = "linux"))]
const MAX_VERSION_SCAN_REGIONS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionSource {
    MemoryString,
    BinaryString,
    LibraryName,
    ExecutableName,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedPythonVersion {
    pub major: u32,
    pub minor: u32,
    pub patch: Option<u32>,
    pub release_flags: Option<String>,
    pub build_suffix: Option<String>,
    pub source: VersionSource,
}

impl DetectedPythonVersion {
    #[must_use]
    pub fn is_upstream_312(&self) -> bool {
        self.major == 3 && self.minor == 12
    }

    #[must_use]
    pub fn is_supported_upstream_runtime(&self) -> bool {
        self.major == 3 && self.minor >= 13
    }
}

impl fmt::Display for DetectedPythonVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)?;
        if let Some(patch) = self.patch {
            write!(f, ".{patch}")?;
        }
        if let Some(flags) = &self.release_flags {
            write!(f, "{flags}")?;
        }
        if let Some(build) = &self.build_suffix {
            write!(f, "{build}")?;
        }
        Ok(())
    }
}

#[must_use]
pub fn detect_live_python_version(pid: i32) -> Option<DetectedPythonVersion> {
    #[cfg(target_os = "linux")]
    {
        detect_live_python_version_linux(pid)
    }

    #[cfg(target_os = "macos")]
    {
        detect_live_python_version_macos(pid)
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        None
    }
}

#[must_use]
pub fn detect_python_version_from_executable(executable: &str) -> Option<DetectedPythonVersion> {
    let executable = normalize_deleted_path_for_probe(executable);
    let basename = module_basename(executable);
    if !is_python_executable_name(basename) {
        return None;
    }
    let resolved = resolve_executable_for_probe(executable)?;
    let resolved = resolved.to_string_lossy();
    detect_python_version_from_binary(resolved.as_ref())
}

#[cfg(target_os = "linux")]
fn detect_live_python_version_linux(pid: i32) -> Option<DetectedPythonVersion> {
    let maps = std::fs::read_to_string(format!("/proc/{pid}/maps")).ok()?;
    let entries = parse_proc_maps(&maps);

    // Collect unique python module binary paths, libpython first.
    let mut seen = std::collections::HashSet::new();
    let mut python_binaries: Vec<String> = Vec::new();
    for entry in &entries {
        if entry.path.starts_with('[') || entry.path.ends_with(']') {
            continue;
        }
        let path = normalize_deleted_path_for_probe(&entry.path);
        if !path_is_python_module(path) {
            continue;
        }
        let owned = path.to_string();
        if seen.insert(owned.clone()) {
            python_binaries.push(owned);
        }
    }
    python_binaries.sort_by_key(|p| {
        if lib_name_matches_libpython(module_basename(p)) {
            0u8
        } else {
            1
        }
    });

    // Scan each python binary on disk.
    for path in &python_binaries {
        if let Some(version) = detect_python_version_from_binary(path) {
            return Some(version);
        }
    }

    // Last resort: /proc/{pid}/exe
    let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    detect_python_version_from_executable(exe.to_string_lossy().as_ref())
}

#[cfg(target_os = "macos")]
fn detect_live_python_version_macos(pid: i32) -> Option<DetectedPythonVersion> {
    use std::ops::ControlFlow;

    let task = chronon_process::process::macos::get_task_for_pid(pid).ok()?;
    let mut fallback = None;

    // Best-effort: a region-enumeration failure just leaves no fallback
    // version; the runtime-search path produces the real diagnostic.
    let _ = chronon_process::process::macos::for_each_mapped_region(pid, &task, |region| {
        if !path_is_python_module(region.path) {
            return ControlFlow::Continue(());
        }
        if let Some(version) = detect_python_version_from_binary(region.path) {
            fallback = Some(version);
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    });

    fallback
}

fn parse_capture_u32(captures: &regex::bytes::Captures<'_>, name: &str) -> Option<u32> {
    let value = captures.name(name)?;
    std::str::from_utf8(value.as_bytes()).ok()?.parse().ok()
}

fn parse_capture_string(captures: &regex::bytes::Captures<'_>, name: &str) -> Option<String> {
    let value = captures.name(name)?;
    std::str::from_utf8(value.as_bytes())
        .ok()
        .map(str::to_string)
}

/// Strict regex requiring the full `sys.version` format with parenthetical
/// build info (e.g. `3.11.15+ (main, Oct 24 2022, ...)`). Used for on-disk
/// sections where the full string may appear in `.rodata`.
fn version_regex() -> &'static Regex {
    static VERSION_REGEX: OnceLock<Regex> = OnceLock::new();
    VERSION_REGEX.get_or_init(|| {
        Regex::new(
            r"((?P<major>2|3)\.(?P<minor>\d+)\.(?P<patch>\d{1,2}))(?P<release>(?:a|b|c|rc)\d{1,2})?(?P<build>\+)?(?: (?:experimental )?free-threading build)? (\(.{1,64}\))",
        )
        .expect("python version regex should compile")
    })
}

/// Matches null-terminated `PY_VERSION` strings like `3.11.15\0` in `.rodata`.
/// The string may start at the beginning of the scanned slice or after a null
/// byte. Those boundaries prevent false positives from longer strings like
/// `GLIBC_2.28` or `protobuf 3.21.12`.
fn rodata_version_regex() -> &'static Regex {
    static RODATA_VERSION_REGEX: OnceLock<Regex> = OnceLock::new();
    RODATA_VERSION_REGEX.get_or_init(|| {
        Regex::new(
            r"(?:^|\x00)(?P<major>2|3)\.(?P<minor>\d+)\.(?P<patch>\d{1,2})(?P<release>(?:a|b|c|rc)\d{1,2})?(?P<build>\+)?\x00",
        )
        .expect("rodata version regex should compile")
    })
}

fn version_from_captures(
    captures: &regex::bytes::Captures<'_>,
    source: VersionSource,
) -> Option<DetectedPythonVersion> {
    Some(DetectedPythonVersion {
        major: parse_capture_u32(captures, "major")?,
        minor: parse_capture_u32(captures, "minor")?,
        patch: parse_capture_u32(captures, "patch"),
        release_flags: parse_capture_string(captures, "release"),
        build_suffix: parse_capture_string(captures, "build"),
        source,
    })
}

fn scan_version_bytes(data: &[u8], source: VersionSource) -> Option<DetectedPythonVersion> {
    version_from_captures(&version_regex().captures(data)?, source)
}

fn scan_rodata_version(data: &[u8]) -> Option<DetectedPythonVersion> {
    version_from_captures(
        &rodata_version_regex().captures(data)?,
        VersionSource::BinaryString,
    )
}

fn module_basename(path: &str) -> &str {
    Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(path)
}

fn resolve_executable_for_probe(executable: &str) -> Option<std::path::PathBuf> {
    let path = Path::new(executable);
    if path.components().count() > 1 {
        return path.is_file().then(|| path.to_path_buf());
    }

    let path_var = std::env::var_os("PATH")?;
    std::env::split_paths(&path_var)
        .map(|dir| dir.join(executable))
        .find(|candidate| candidate.is_file())
}

fn path_is_python_module(path: &str) -> bool {
    is_python_module(module_basename(path))
}

fn normalize_deleted_path_for_probe(path: &str) -> &str {
    path.strip_suffix(" (deleted)").unwrap_or(path)
}

#[cfg(target_os = "linux")]
fn detect_python_version_from_binary(path: &str) -> Option<DetectedPythonVersion> {
    let file = std::fs::File::open(path).ok()?;
    let data = unsafe { memmap2::Mmap::map(&file) }.ok()?;
    let elf = Elf::parse(&data).ok()?;

    // Find .rodata section
    let section = elf.section_headers.iter().find(|s| {
        elf.shdr_strtab
            .get_at(s.sh_name)
            .is_some_and(|name| name == ".rodata")
    })?;

    let start = usize::try_from(section.sh_offset).ok()?;
    let size = usize::try_from(section.sh_size).ok()?;
    let end = start.checked_add(size)?.min(data.len());
    if start >= end {
        return None;
    }
    let rodata = &data[start..end.min(start + MAX_VERSION_SCAN_BYTES_PER_REGION)];

    // Try strict regex first (full sys.version with build info).
    if let Some(version) = scan_version_bytes(rodata, VersionSource::BinaryString) {
        return Some(version);
    }

    // Fall back to null-terminated PY_VERSION string.
    scan_rodata_version(rodata)
}

#[cfg(not(target_os = "linux"))]
fn detect_python_version_from_binary(path: &str) -> Option<DetectedPythonVersion> {
    let file = std::fs::File::open(path).ok()?;
    let data = unsafe { memmap2::Mmap::map(&file) }.ok()?;
    let object = object::File::parse(&*data).ok()?;

    // Collect (priority, offset, len) tuples to scan sections in priority order
    // without copying data — the mmap provides a stable backing buffer.
    let mut sections: Vec<(u8, usize, usize)> = Vec::new();

    for section in object.sections() {
        if section.size() == 0
            || section.address() == 0
            || matches!(section.kind(), SectionKind::UninitializedData)
        {
            continue;
        }

        let Some((offset, size)) = section.file_range() else {
            continue;
        };
        let (Some(offset), Some(size)) = (usize::try_from(offset).ok(), usize::try_from(size).ok())
        else {
            continue;
        };
        let size = size.min(MAX_VERSION_SCAN_BYTES_PER_REGION);
        if size == 0 || offset.saturating_add(size) > data.len() {
            continue;
        }

        sections.push((binary_probe_priority(section.kind()), offset, size));
    }

    sections.sort_by_key(|(priority, _, _)| *priority);

    for (_, offset, size) in sections.iter().take(MAX_VERSION_SCAN_REGIONS) {
        let bytes = &data[*offset..*offset + *size];
        if let Some(version) = scan_version_bytes(bytes, VersionSource::BinaryString) {
            return Some(version);
        }
        if let Some(version) = scan_rodata_version(bytes) {
            return Some(version);
        }
    }

    None
}

#[cfg(not(target_os = "linux"))]
fn binary_probe_priority(kind: SectionKind) -> u8 {
    match kind {
        SectionKind::ReadOnlyString | SectionKind::OtherString => 0,
        SectionKind::ReadOnlyData => 1,
        SectionKind::Data => 2,
        SectionKind::Text => 3,
        _ => 4,
    }
}

#[cfg(test)]
fn parse_version_from_module_name(name: &str) -> Option<DetectedPythonVersion> {
    if let Some(version) = parse_version_after_prefix(name, "libpython", VersionSource::LibraryName)
    {
        return Some(version);
    }
    parse_version_after_prefix(name, "python", VersionSource::ExecutableName)
}

#[cfg(test)]
fn parse_version_after_prefix(
    name: &str,
    prefix: &str,
    source: VersionSource,
) -> Option<DetectedPythonVersion> {
    let lowered = name.to_ascii_lowercase();
    let rest = lowered.strip_prefix(prefix)?;
    let major_end = rest.find(|c: char| !c.is_ascii_digit())?;
    let major = rest.get(..major_end)?.parse().ok()?;

    let rest = rest.get(major_end..)?;
    let rest = rest.strip_prefix('.')?;
    let minor_end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    let minor = rest.get(..minor_end)?.parse().ok()?;

    Some(DetectedPythonVersion {
        major,
        minor,
        patch: None,
        release_flags: None,
        build_suffix: None,
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_py_spy_style_version_strings() {
        let version = scan_version_bytes(
            b"Python 3.10.0rc1 (tags/v3.10.0rc1, Aug 28 2021, 18:25:40)",
            VersionSource::MemoryString,
        )
        .expect("version should be detected");

        assert_eq!(version.major, 3);
        assert_eq!(version.minor, 10);
        assert_eq!(version.patch, Some(0));
        assert_eq!(version.release_flags.as_deref(), Some("rc1"));
    }

    #[test]
    fn scans_pystack_free_threading_version_strings() {
        let version = scan_version_bytes(
            b"3.13.0+ experimental free-threading build (Python)",
            VersionSource::MemoryString,
        )
        .expect("version should be detected");

        assert_eq!(version.major, 3);
        assert_eq!(version.minor, 13);
        assert_eq!(version.patch, Some(0));
        assert_eq!(version.build_suffix.as_deref(), Some("+"));
    }

    #[test]
    fn scans_full_sys_version_in_binary_data() {
        let data = b"\x00stuff\x0003.11.15+ (main, Oct 24 2022, 18:26:48) [GCC 12.2.0]\x00more";
        let version = scan_version_bytes(data, VersionSource::BinaryString)
            .expect("full sys.version string should be detected");

        assert_eq!(version.major, 3);
        assert_eq!(version.minor, 11);
        assert_eq!(version.patch, Some(15));
        assert_eq!(version.build_suffix.as_deref(), Some("+"));
        assert_eq!(version.source, VersionSource::BinaryString);
    }

    #[test]
    fn rejects_bare_version_without_parenthetical() {
        let result = scan_version_bytes(b"\x0003.11.15+\x00", VersionSource::BinaryString);
        assert!(result.is_none());
    }

    #[test]
    fn parses_libpython_module_names() {
        let version = parse_version_from_module_name("libpython3.11.so.1.0")
            .expect("version should be parsed");

        assert_eq!(version.major, 3);
        assert_eq!(version.minor, 11);
        assert_eq!(version.source, VersionSource::LibraryName);
    }

    #[test]
    fn parses_python_executable_names() {
        let version =
            parse_version_from_module_name("python3.14t").expect("version should be parsed");

        assert_eq!(version.major, 3);
        assert_eq!(version.minor, 14);
        assert_eq!(version.source, VersionSource::ExecutableName);
    }

    #[test]
    fn ignores_unversioned_python_names() {
        assert!(parse_version_from_module_name("python").is_none());
        assert!(parse_version_from_module_name("libpython.so").is_none());
    }

    #[test]
    fn rodata_matches_null_terminated_py_version() {
        let data = b"\0stuff\0\x003.11.15\0more\0";
        let version = scan_rodata_version(data).expect("should match null-terminated version");
        assert_eq!(version.major, 3);
        assert_eq!(version.minor, 11);
        assert_eq!(version.patch, Some(15));
        assert_eq!(version.source, VersionSource::BinaryString);
    }

    #[test]
    fn rodata_matches_prerelease_version() {
        let data = b"\0\x003.13.0a2\0";
        let version = scan_rodata_version(data).expect("should match prerelease");
        assert_eq!(version.major, 3);
        assert_eq!(version.minor, 13);
        assert_eq!(version.patch, Some(0));
        assert_eq!(version.release_flags.as_deref(), Some("a2"));
    }

    #[test]
    fn rodata_matches_dev_build_version() {
        let data = b"\0\x003.14.0+\0";
        let version = scan_rodata_version(data).expect("should match dev build");
        assert_eq!(version.build_suffix.as_deref(), Some("+"));
    }

    #[test]
    fn rodata_rejects_non_null_terminated_versions() {
        // GLIBC_2.28 — not null-terminated at the version boundaries
        assert!(scan_rodata_version(b"GLIBC_2.28\0").is_none());
        // protobuf 3.21.12 — embedded in longer string
        assert!(scan_rodata_version(b"protobuf 3.21.12\0").is_none());
        // Part of a longer version-like string
        assert!(scan_rodata_version(b"\0libfoo-3.2.1-beta\0").is_none());
    }
}
