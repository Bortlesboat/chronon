//! Startup-time executable classification and Python runtime naming helpers.
//!
//! These helpers are shared by the platform-specific startup probes: they
//! classify target executables as Python/native/unknown and recognize the
//! canonical `python` / `libpython` image names used during runtime discovery.
//!
#[cfg(target_os = "linux")]
pub mod linux;

#[cfg(target_os = "macos")]
pub mod macos;

/// Resolve an executable name directly or through `PATH`.
pub fn resolve_executable(name: &str) -> Option<std::path::PathBuf> {
    let path = std::path::Path::new(name);
    if path.components().count() > 1 {
        return path.is_file().then(|| path.to_path_buf());
    }

    let search_path = std::env::var_os("PATH")?;
    std::env::split_paths(&search_path)
        .map(|directory| directory.join(name))
        .find(|candidate| candidate.is_file())
}

/// Classify an executable using the current platform's binary format.
#[cfg(target_os = "linux")]
pub fn classify_executable_path(
    path: &std::path::Path,
) -> Result<ExecutableKind, ExecutableClassificationError> {
    linux::classify_executable_path(path)
}

/// Classify an executable using the current platform's binary format.
#[cfg(target_os = "macos")]
pub fn classify_executable_path(
    path: &std::path::Path,
) -> Result<ExecutableKind, ExecutableClassificationError> {
    macos::classify_executable_path(path)
}

/// Classification of an executable file or a live process image.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ExecutableKind {
    /// A Python executable or binary linked against `libpython`.
    PythonBinary,
    /// A parseable native executable that is definitively not Python.
    NativeBinary,
    /// The target could not be classified (script, missing file, parse failure, etc.).
    Unknown,
}

#[derive(Debug, thiserror::Error)]
pub enum ExecutableClassificationError {
    #[error("failed to read executable path for process {pid}")]
    #[cfg(target_os = "linux")]
    ProcessExecutable {
        pid: i32,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to read process mappings for process {pid}")]
    #[cfg(target_os = "linux")]
    ProcessMappings {
        pid: i32,
        #[source]
        source: std::io::Error,
    },
    #[cfg(target_os = "linux")]
    #[error("failed to parse process mappings for process {pid}")]
    ProcessMappingsParse {
        pid: i32,
        #[source]
        source: chronon_process::proc_maps::ProcMapsParseError,
    },
    #[error("failed to open executable {path}")]
    Open {
        path: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to map executable {path}")]
    Map {
        path: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse executable {path}")]
    Parse {
        path: std::path::PathBuf,
        #[source]
        source: goblin::error::Error,
    },
    #[error("executable path for process {pid} is unavailable")]
    #[cfg(target_os = "macos")]
    ProcessExecutableUnavailable { pid: i32 },
    #[error("failed to inspect executable path for process {pid}")]
    #[cfg(target_os = "macos")]
    ProcessExecutableInspection {
        pid: i32,
        #[source]
        source: chronon_process::Error,
    },
    #[error("failed to inspect mapped images for process {pid}")]
    #[cfg(target_os = "macos")]
    MappedImages {
        pid: i32,
        #[source]
        source: chronon_process::Error,
    },
}

impl ExecutableClassificationError {
    /// Whether executable inspection failed because the operating system denied access.
    #[must_use]
    pub fn is_permission_denied(&self) -> bool {
        match self {
            #[cfg(target_os = "linux")]
            Self::ProcessExecutable { source, .. } | Self::ProcessMappings { source, .. } => {
                source.kind() == std::io::ErrorKind::PermissionDenied
            }
            Self::Open { source, .. } | Self::Map { source, .. } => {
                source.kind() == std::io::ErrorKind::PermissionDenied
            }
            #[cfg(target_os = "macos")]
            Self::ProcessExecutableInspection { source, .. }
            | Self::MappedImages { source, .. } => source.is_permission_denied(),
            _ => false,
        }
    }

    /// Whether process inspection lost a race with `exec` or process exit.
    ///
    /// Callers iterating a process-tree snapshot should discard the affected
    /// candidate and rescan. Stable errors such as permission denial and
    /// malformed executable data deliberately return `false`.
    #[must_use]
    pub fn is_process_snapshot_unavailable(&self) -> bool {
        #[cfg(target_os = "linux")]
        fn io_target_unavailable(error: &std::io::Error) -> bool {
            error.kind() == std::io::ErrorKind::NotFound
                || error.raw_os_error() == Some(libc::ESRCH)
        }

        match self {
            #[cfg(target_os = "linux")]
            Self::ProcessExecutable { source, .. } | Self::ProcessMappings { source, .. } => {
                io_target_unavailable(source)
            }
            #[cfg(target_os = "macos")]
            Self::ProcessExecutableUnavailable { .. } => true,
            #[cfg(target_os = "macos")]
            Self::ProcessExecutableInspection { source, .. }
            | Self::MappedImages { source, .. } => source.is_process_gone(),
            _ => false,
        }
    }
}

impl ExecutableKind {
    #[must_use]
    pub const fn is_python_binary(self) -> bool {
        matches!(self, Self::PythonBinary)
    }
}

#[inline]
fn strip_ascii_prefix<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    let head = value.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        value.get(prefix.len()..)
    } else {
        None
    }
}

#[inline]
fn is_dotted_numeric(value: &str) -> bool {
    !value.is_empty()
        && value
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

#[inline]
fn is_supported_python_abi_tag(b: u8) -> bool {
    matches!(b, b'd' | b't')
}

#[inline]
fn is_python_version_with_optional_abi_suffix(value: &str) -> bool {
    let version_end = value
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(value.len());
    let (version, abi_suffix) = value.split_at(version_end);

    let version_ok = if version.contains('.') {
        is_dotted_numeric(version)
    } else {
        version.len() == 1 && version.bytes().all(|b| b.is_ascii_digit())
    };

    version_ok && abi_suffix.bytes().all(is_supported_python_abi_tag)
}

/// Check if an ELF/Mach-O section name is the PyRuntime section.
#[inline]
pub fn is_pyruntime_section_name(name: &str) -> bool {
    name == "PyRuntime" || name == ".PyRuntime"
}

/// Check if a basename matches `python[<version>][<abi>]` (case-insensitive prefix).
///
/// Supports ABI suffixes used by Python builds such as free-threaded (`t`) and
/// debug (`d`), for example `python3.14t`. Executable basenames use the usual
/// `python3` / `python3.14` shape; compressed forms like `python311d` are not
/// treated as runtime executables.
#[inline]
pub fn is_python_executable_name(basename: &str) -> bool {
    match strip_ascii_prefix(basename, "python") {
        Some(rest) => rest.is_empty() || is_python_version_with_optional_abi_suffix(rest),
        None => false,
    }
}

/// Check if a module basename is a Python runtime module (the `python` binary
/// or `libpythonX.Y.so`), as opposed to extension modules and third-party libs.
#[inline]
#[must_use]
pub fn is_python_module(name: &str) -> bool {
    is_python_executable_name(name) || lib_name_matches_libpython(name)
}

/// Check if a basename matches `libpython<version>[<abi>].so[.<abi>]` or
/// `libpython<version>[<abi>].dylib`.
///
/// Validates the version component uses standard executable/library version
/// shapes (`3`, `3.14`, `3.14t`) to avoid false positives like
/// `libpython_embedder.so` and compressed forms such as `libpython311.so`.
pub fn lib_name_matches_libpython(lib: &str) -> bool {
    let Some(rest) = strip_ascii_prefix(lib, "libpython") else {
        return false;
    };

    // Find the extension by scanning for ".so" or ".dylib" (ASCII-only,
    // no case variation) directly — avoids allocating a lowered copy.

    // libpython<version>.so or libpython<version>.so.<abi>
    if let Some(pos) = rest.find(".so") {
        let version = &rest[..pos];
        let tail = &rest[pos + 3..];
        if is_python_version_with_optional_abi_suffix(version)
            && (tail.is_empty() || tail.starts_with('.'))
        {
            return true;
        }
    }

    // libpython<version>.dylib
    if let Some(pos) = rest.find(".dylib") {
        let version = &rest[..pos];
        let tail = &rest[pos + ".dylib".len()..];
        if is_python_version_with_optional_abi_suffix(version) && tail.is_empty() {
            return true;
        }
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn executable_classification_distinguishes_permission_errors() {
        let error = |code| ExecutableClassificationError::ProcessMappings {
            pid: 123,
            source: std::io::Error::from_raw_os_error(code),
        };

        assert!(error(libc::EACCES).is_permission_denied());
        assert!(error(libc::EPERM).is_permission_denied());
        assert!(!error(libc::ENOENT).is_permission_denied());
    }

    #[test]
    fn libpython_match_validates_version() {
        assert!(lib_name_matches_libpython("libpython3.13.so"));
        assert!(lib_name_matches_libpython("libpython3.13.so.1.0"));
        assert!(lib_name_matches_libpython("libpython3.13.dylib"));
        assert!(lib_name_matches_libpython("libpython3.14.dylib"));
        assert!(lib_name_matches_libpython("libpython3.14t.so"));
        assert!(lib_name_matches_libpython("libpython3.14t.so.1.0"));
        assert!(lib_name_matches_libpython("libpython3.14d.so"));
        assert!(!lib_name_matches_libpython("libpython311.so"));
        assert!(!lib_name_matches_libpython("libpython311d.so"));
        assert!(!lib_name_matches_libpython("libpython_shim.so"));
        assert!(!lib_name_matches_libpython("libpython_bridge.dylib"));
        assert!(!lib_name_matches_libpython("mylibpython_shim.so"));
        assert!(!lib_name_matches_libpython("mylibpython_bridge.dylib"));
        assert!(!lib_name_matches_libpython("python"));
        assert!(!lib_name_matches_libpython("python.framework"));
    }

    #[test]
    fn pyruntime_section_name_matches() {
        assert!(is_pyruntime_section_name("PyRuntime"));
        assert!(is_pyruntime_section_name(".PyRuntime"));
        assert!(!is_pyruntime_section_name("pyruntime"));
        assert!(!is_pyruntime_section_name(""));
    }

    #[test]
    fn python_executable_name_matches() {
        assert!(is_python_executable_name("python"));
        assert!(is_python_executable_name("Python"));
        assert!(is_python_executable_name("python3"));
        assert!(is_python_executable_name("python3.13"));
        assert!(is_python_executable_name("python3.14t"));
        assert!(is_python_executable_name("python3.14d"));
        assert!(!is_python_executable_name("python_wrapper"));
        assert!(!is_python_executable_name("mypython"));
        assert!(!is_python_executable_name("python311d"));
        assert!(!is_python_executable_name("python314t"));
        assert!(!is_python_executable_name("python3.14x"));
    }

    #[test]
    fn is_python_module_matches() {
        assert!(is_python_module("libpython3.13.so"));
        assert!(is_python_module("libpython3.13.so.1.0"));
        assert!(is_python_module("libpython3.14t.so"));
        assert!(is_python_module("python3"));
        assert!(is_python_module("python3.13"));
        assert!(is_python_module("python3.14t"));
        assert!(is_python_module("python"));
        assert!(!is_python_module("python311d"));
        assert!(!is_python_module("libstdc++.so"));
        assert!(!is_python_module("libc.so.6"));
        assert!(!is_python_module("libboost_python3.so"));
    }
}
