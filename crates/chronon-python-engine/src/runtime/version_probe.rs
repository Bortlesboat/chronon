//! Best-effort Python version detection for unsupported-runtime diagnostics.
//!
//! Prefer the full `Py_GetVersion` banner in live writable mappings, including
//! BSS, where it remains available after stripping. Binary strings and file
//! names are fallbacks when the process cannot be read or is not running yet.

use std::fmt;
use std::path::Path;
use std::sync::OnceLock;

#[cfg(target_os = "linux")]
use crate::startup::lib_name_matches_libpython;
use crate::startup::{is_python_executable_name, is_python_module};
use regex::bytes::Regex;

#[cfg(target_os = "linux")]
use goblin::elf::Elf;
#[cfg(target_os = "macos")]
use object::{Object, ObjectSection, SectionKind};

#[cfg(target_os = "linux")]
use chronon_process::proc_maps::proc_maps_entries;

const MAX_VERSION_SCAN_BYTES_PER_REGION: usize = 1024 * 1024;
#[cfg(target_os = "macos")]
const MAX_VERSION_SCAN_REGIONS: usize = 8;

// Bound allocation per read and total work on large writable mappings.
const LIVE_SCAN_CHUNK_BYTES: usize = 64 * 1024;
const MAX_LIVE_SCAN_BYTES: usize = 64 * 1024 * 1024;
// CPython uses up to 300 bytes. Allow vendor text, including the boundary byte
// and terminating NUL. The same bound defines the overlap between live reads.
const MAX_VERSION_BANNER_BYTES: usize = 1024;
const MIN_VERSION_STRING_BYTES: usize = b"2.0.0\0".len();

/// Version text recovered from a Python executable image.
#[derive(PartialEq, Eq)]
pub struct DetectedPythonVersion {
    /// Major version component.
    pub major: u32,
    /// Minor version component.
    pub minor: u32,
    /// Patch component, when the source string contains one.
    pub patch: Option<u32>,
    /// Release suffix such as an alpha or release-candidate tag.
    pub release_flags: Option<String>,
    /// Build metadata appended to the version text.
    pub build_suffix: Option<String>,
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
/// Detect a Python version from executable mappings in a live process.
///
/// Returns `None` when no bounded scan yields a valid version string.
pub fn detect_live_python_version(pid: i32) -> Option<DetectedPythonVersion> {
    #[cfg(target_os = "linux")]
    {
        detect_live_python_version_linux(pid)
    }

    #[cfg(target_os = "macos")]
    {
        detect_live_python_version_macos(pid)
    }
}

#[must_use]
/// Detect a Python version from a Python executable on disk.
///
/// The probe checks bounded binary sections, then falls back to the file name.
pub fn detect_python_version_from_executable(executable: &str) -> Option<DetectedPythonVersion> {
    let executable = normalize_deleted_path_for_probe(executable);
    let basename = module_basename(executable);
    if !is_python_executable_name(basename) {
        return None;
    }
    let resolved = crate::startup::resolve_executable(executable)?;
    let resolved = resolved.to_string_lossy();
    detect_python_version_from_binary(resolved.as_ref())
        .or_else(|| parse_version_from_module_name(module_basename(&resolved)))
}

#[cfg(target_os = "linux")]
fn detect_live_python_version_linux(pid: i32) -> Option<DetectedPythonVersion> {
    let maps = std::fs::read_to_string(format!("/proc/{pid}/maps")).ok()?;
    let entries = proc_maps_entries(&maps).ok()?;
    let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    let mut ranges = Vec::new();
    let mut previous_image_end = None;
    // Collect unique python module binary paths, libpython first.
    let mut seen = std::collections::HashSet::new();
    let mut python_binaries = Vec::new();
    for entry in &entries {
        let python_image = entry
            .path()
            .is_some_and(|path| path == exe || path.to_str().is_some_and(path_is_python_module));
        // Large BSS sections extend into an adjacent anonymous mapping.
        let bss_tail = entry.path().is_none()
            && !entry.is_special()
            && previous_image_end == Some(entry.address_range.start);
        if (python_image || bss_tail)
            && entry.permissions.is_readable()
            && entry.permissions.is_writable()
        {
            ranges.push(entry.address_range.clone());
        }
        previous_image_end = python_image.then_some(entry.address_range.end);
        let Some(path) = entry.path().and_then(Path::to_str) else {
            continue;
        };
        if !path_is_python_module(path) {
            continue;
        }
        if seen.insert(path) {
            if let Ok(file) = chronon_process::proc_maps::open_mapped_file(
                pid,
                Path::new(path),
                entry.address_range.start as u64..entry.address_range.end as u64,
                (entry.device, entry.inode),
            ) {
                python_binaries.push((path, file));
            }
        }
    }
    python_binaries.sort_by_key(|(path, _)| !lib_name_matches_libpython(module_basename(path)));

    if let Ok(process) = chronon_process::process::attach(chronon_process::Pid::from_raw(pid)) {
        if let Some(version) = scan_live_version(&process, &ranges) {
            return Some(version);
        }
    }

    // Scan each python binary on disk.
    for (_, file) in &python_binaries {
        use std::os::fd::AsRawFd;
        if let Some(version) =
            detect_python_version_from_binary(&format!("/proc/self/fd/{}", file.as_raw_fd()))
        {
            return Some(version);
        }
    }

    // Last resort: /proc/{pid}/exe
    let exe = format!("/proc/{pid}/exe");
    let name = std::fs::read_link(&exe).ok()?;
    let name = name.to_string_lossy();
    let basename = module_basename(normalize_deleted_path_for_probe(&name));
    if !is_python_executable_name(basename) {
        return None;
    }
    detect_python_version_from_binary(&exe).or_else(|| parse_version_from_module_name(basename))
}

#[cfg(target_os = "macos")]
fn detect_live_python_version_macos(pid: i32) -> Option<DetectedPythonVersion> {
    use std::ops::ControlFlow;

    let process = chronon_process::process::attach(chronon_process::Pid::from_raw(pid)).ok()?;
    let task = process.task_port();
    let executable = chronon_process::process::macos::executable_path(pid)
        .ok()
        .flatten();
    let mut binaries = Vec::new();
    let mut ranges = Vec::new();

    // Best-effort: a region-enumeration failure just leaves no fallback
    // version; the runtime-search path produces the real diagnostic.
    let _ = chronon_process::process::macos::for_each_mapped_region(pid, task, |region| {
        if !path_is_python_module(region.path)
            && executable.as_deref() != Some(Path::new(region.path))
        {
            return ControlFlow::Continue(());
        }
        if !binaries.iter().any(|path| path == region.path) {
            binaries.push(region.path.to_owned());
        }
        if region.is_readable() && region.is_writable() {
            let start = region.address as usize;
            if let Some(end) = start.checked_add(region.size as usize) {
                ranges.push(start..end);
            }
        }
        ControlFlow::<()>::Continue(())
    });

    scan_live_version(&process, &ranges).or_else(|| {
        binaries
            .iter()
            .find_map(|path| detect_python_version_from_binary(path))
    })
}

fn scan_live_version(
    process: &impl chronon_process::ProcessMemory,
    ranges: &[std::ops::Range<usize>],
) -> Option<DetectedPythonVersion> {
    let mut remaining_bytes = MAX_LIVE_SCAN_BYTES;
    let mut ranges = ranges.iter().cloned().peekable();
    while let Some(mut range) = ranges.next() {
        while let Some(next) = ranges.next_if(|next| next.start == range.end) {
            range.end = next.end;
        }
        let mut address = range.start;
        while address < range.end && remaining_bytes > 0 {
            let len = LIVE_SCAN_CHUNK_BYTES
                .min(range.end - address)
                .min(remaining_bytes);
            remaining_bytes -= len;
            if let Ok(bytes) =
                process.read_memory(chronon_process::RemoteAddress::new(address), len)
            {
                // Later reads may start inside text. Retain the first boundary
                // accepted by version_regex, including a nonzero CPython flag.
                let start = if address == range.start {
                    0
                } else {
                    bytes
                        .iter()
                        .position(|byte| byte.is_ascii_control() || !byte.is_ascii())
                        .unwrap_or(bytes.len())
                };
                if let Some(version) = scan_version_bytes(&bytes[start..]) {
                    return Some(version);
                }
            }
            if len <= MAX_VERSION_BANNER_BYTES || address + len == range.end {
                break;
            }
            address += len - MAX_VERSION_BANNER_BYTES;
        }
    }
    None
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

/// Require a complete banner, including compiler context, to avoid matching
/// unrelated library versions. The buffer can follow a nonzero initialization
/// flag; older CPython builds put a newline before `[GCC`.
fn version_regex() -> Option<&'static Regex> {
    static VERSION_REGEX: OnceLock<Option<Regex>> = OnceLock::new();
    VERSION_REGEX
        .get_or_init(|| {
            Regex::new(concat!(
                r"(?-u)(?:^|[\x00-\x1f\x7f-\xff])(?:Python )?(?P<major>[23])\.(?P<minor>0|[1-9][0-9]*)\.",
                r"(?P<patch>0|[1-9][0-9]*)(?P<release>(?:a|b|rc|c)[0-9]+)?",
                r"(?P<build>\+[A-Za-z0-9._-]*)? (?:\|[^|\x00\r\n]+\| )?",
                r"(?:(?:experimental )?free-threading build )?",
                r"\([^\x00\r\n]+\)[ \t\r\n]+\[[^\x00\r\n]+\]\x00"
            ))
            .ok()
        })
        .as_ref()
}

/// Matches null-terminated `PY_VERSION` strings like `3.11.15\0` in `.rodata`.
/// The string may start at the beginning of the scanned slice or after a null
/// byte. Those boundaries prevent false positives from longer strings like
/// `GLIBC_2.28` or `protobuf 3.21.12`.
fn rodata_version_regex() -> Option<&'static Regex> {
    static RODATA_VERSION_REGEX: OnceLock<Option<Regex>> = OnceLock::new();
    RODATA_VERSION_REGEX
        .get_or_init(|| {
            Regex::new(
                r"(?:^|\x00)(?P<major>2|3)\.(?P<minor>\d+)\.(?P<patch>\d{1,2})(?P<release>(?:a|b|c|rc)\d{1,2})?(?P<build>\+(?:[A-Za-z0-9._-]+)?)?\x00",
            )
            .ok()
        })
        .as_ref()
}

fn version_from_captures(captures: &regex::bytes::Captures<'_>) -> Option<DetectedPythonVersion> {
    Some(DetectedPythonVersion {
        major: parse_capture_u32(captures, "major")?,
        minor: parse_capture_u32(captures, "minor")?,
        patch: Some(parse_capture_u32(captures, "patch")?),
        release_flags: parse_capture_string(captures, "release"),
        build_suffix: parse_capture_string(captures, "build"),
    })
}

fn scan_version_bytes(data: &[u8]) -> Option<DetectedPythonVersion> {
    let regex = version_regex()?;
    data.split_inclusive(|byte| *byte == 0)
        .filter(|string| string.len() >= MIN_VERSION_STRING_BYTES)
        .filter_map(|string| regex.captures(string))
        .filter(|captures| captures[0].len() <= MAX_VERSION_BANNER_BYTES)
        .find_map(|captures| version_from_captures(&captures))
}

fn scan_rodata_version(data: &[u8]) -> Option<DetectedPythonVersion> {
    let regex = rodata_version_regex()?;
    let mut found = None;
    for string in data
        .split_inclusive(|byte| *byte == 0)
        .filter(|string| string.len() >= MIN_VERSION_STRING_BYTES)
    {
        let Some(version) = regex
            .captures(string)
            .and_then(|captures| version_from_captures(&captures))
        else {
            continue;
        };
        // Bundled libraries can contribute their own bare version strings.
        if found.as_ref().is_some_and(|previous| previous != &version) {
            return None;
        }
        found = Some(version);
    }
    found
}

fn module_basename(path: &str) -> &str {
    Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(path)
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
    // SAFETY: `file` is valid for the mapping call. This assumes that the
    // executable is not modified in place while the read-only map is alive.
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
    if let Some(version) = scan_version_bytes(rodata) {
        return Some(version);
    }

    // Fall back to null-terminated PY_VERSION string.
    scan_rodata_version(rodata)
}

#[cfg(target_os = "macos")]
fn detect_python_version_from_binary(path: &str) -> Option<DetectedPythonVersion> {
    let file = std::fs::File::open(path).ok()?;
    // SAFETY: `file` is valid for the mapping call. This assumes that the
    // executable is not modified in place while the read-only map is alive.
    let data = unsafe { memmap2::Mmap::map(&file) }.ok()?;
    let object = object::File::parse(&*data).ok()?;

    // Collect (priority, offset, len) tuples to scan sections in priority order
    // without copying data, the mmap provides a stable backing buffer.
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
        if let Some(version) = scan_version_bytes(bytes) {
            return Some(version);
        }
        if let Some(version) = scan_rodata_version(bytes) {
            return Some(version);
        }
    }

    None
}

#[cfg(target_os = "macos")]
fn binary_probe_priority(kind: SectionKind) -> u8 {
    match kind {
        SectionKind::ReadOnlyString | SectionKind::OtherString => 0,
        SectionKind::ReadOnlyData => 1,
        SectionKind::Data => 2,
        SectionKind::Text => 3,
        _ => 4,
    }
}

fn parse_version_from_module_name(name: &str) -> Option<DetectedPythonVersion> {
    if let Some(version) = parse_version_after_prefix(name, "libpython") {
        return Some(version);
    }
    parse_version_after_prefix(name, "python")
}

fn parse_version_after_prefix(name: &str, prefix: &str) -> Option<DetectedPythonVersion> {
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
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(target_os = "linux")]
    fn native_executable_versions_are_not_python_versions() {
        std::hint::black_box(b"\x002.53.0\x00");
        let executable = std::env::current_exe().unwrap();
        assert!(detect_python_version_from_binary(executable.to_str().unwrap()).is_some());
        assert!(detect_live_python_version(std::process::id() as i32).is_none());
    }

    #[test]
    fn accepts_legacy_banners_and_rejects_partial_matches() {
        for (banner, expected) in [
            ("2.7.18 (main) \n[GCC 9.3]\0", "2.7.18"),
            ("\x013.12.7 (main) [Clang 18.1.8 ]\0", "3.12.7"),
            ("3.6.15 (main) \n[GCC 10.2]\0", "3.6.15"),
            (
                "3.6.3 |Anaconda custom (64-bit)| (main) [GCC 7.2]\0",
                "3.6.3",
            ),
        ] {
            assert_eq!(
                scan_version_bytes(banner.as_bytes()).unwrap().to_string(),
                expected
            );
        }
        for bytes in [
            &b"03.6.15 (main) [GCC 10]\0"[..],
            b"library 3.6.15 (main) [GCC 10]\0",
            b"3.6.15 (unrelated package)\0",
            b"3.6.15 (main) [GCC 10]",
            b"3.6.15 (main) [GCC 10]trailing\0",
            b"3.6.4294967296 (main) [GCC 10]\0",
        ] {
            assert!(scan_version_bytes(bytes).is_none(), "{bytes:?}");
        }
        let mut oversized = format!(
            "3.6.15 ({}) [GCC 10]\0",
            "x".repeat(MAX_VERSION_BANNER_BYTES)
        );
        assert!(scan_version_bytes(oversized.as_bytes()).is_none());
        oversized.push_str("2.7.18 (main) [GCC 10]\0");
        assert_eq!(
            scan_version_bytes(oversized.as_bytes())
                .unwrap()
                .to_string(),
            "2.7.18"
        );
    }

    #[test]
    fn scans_live_banners_across_chunks_and_adjacent_mappings() {
        let process = chronon_test_support::MockProcess::new(0);
        let base = 0x1000;
        let boundary = LIVE_SCAN_CHUNK_BYTES;
        let banner = b"\x013.6.15 (main) \n[GCC 10.2]\0";
        let offset = boundary - banner.len() / 2;
        for padding in [0, b'x'] {
            let mut bytes = vec![padding; 2 * boundary];
            bytes[offset..offset + banner.len()].copy_from_slice(banner);
            process.set_memory(base, &bytes);
            let ranges = [base..base + boundary, base + boundary..base + bytes.len()];
            assert_eq!(
                scan_live_version(&process, &ranges).unwrap().to_string(),
                "3.6.15"
            );
        }
    }

    #[test]
    fn scans_py_spy_style_version_strings() {
        let version = scan_version_bytes(
            b"Python 3.10.0rc1 (tags/v3.10.0rc1, Aug 28 2021, 18:25:40) [GCC 10]\0",
        )
        .expect("version should be detected");

        assert_eq!(version.major, 3);
        assert_eq!(version.minor, 10);
        assert_eq!(version.patch, Some(0));
        assert_eq!(version.release_flags.as_deref(), Some("rc1"));
    }

    #[test]
    fn scans_pystack_free_threading_version_strings() {
        let version =
            scan_version_bytes(b"3.13.0+ experimental free-threading build (Python) [Clang 16]\0")
                .expect("version should be detected");

        assert_eq!(version.major, 3);
        assert_eq!(version.minor, 13);
        assert_eq!(version.patch, Some(0));
        assert_eq!(version.build_suffix.as_deref(), Some("+"));
    }

    #[test]
    fn scans_full_sys_version_in_binary_data() {
        let data = b"\x00stuff\x003.11.15+ (main, Oct 24 2022, 18:26:48) [GCC 12.2.0]\x00more";
        let version = scan_version_bytes(data).expect("full sys.version string should be detected");

        assert_eq!(version.major, 3);
        assert_eq!(version.minor, 11);
        assert_eq!(version.patch, Some(15));
        assert_eq!(version.build_suffix.as_deref(), Some("+"));
    }

    #[test]
    fn rejects_bare_version_without_parenthetical() {
        let result = scan_version_bytes(b"\x0003.11.15+\x00");
        assert!(result.is_none());
    }

    #[test]
    fn rodata_matches_null_terminated_py_version() {
        let data = b"\0stuff\0\x003.11.15\0more\0";
        let version = scan_rodata_version(data).expect("should match null-terminated version");
        assert_eq!(version.major, 3);
        assert_eq!(version.minor, 11);
        assert_eq!(version.patch, Some(15));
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
    fn matches_named_dev_build_suffix() {
        let data = b"\0\x003.15.0b3+dev\0";
        let version = scan_rodata_version(data).expect("should match named dev build");
        assert_eq!(version.major, 3);
        assert_eq!(version.minor, 15);
        assert_eq!(version.patch, Some(0));
        assert_eq!(version.release_flags.as_deref(), Some("b3"));
        assert_eq!(version.build_suffix.as_deref(), Some("+dev"));
    }

    #[test]
    fn rodata_rejects_non_null_terminated_versions() {
        assert!(scan_rodata_version(b"3.5.9\x003.14.8\0").is_none());
        // GLIBC_2.28 is not null-terminated at the version boundaries.
        assert!(scan_rodata_version(b"GLIBC_2.28\0").is_none());
        // protobuf 3.21.12 is embedded in a longer string.
        assert!(scan_rodata_version(b"protobuf 3.21.12\0").is_none());
        // Part of a longer version-like string
        assert!(scan_rodata_version(b"\0libfoo-3.2.1-beta\0").is_none());
    }
}
