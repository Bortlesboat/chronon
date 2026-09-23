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

pub use chronon_process::{
    is_python_executable_name, is_python_module, lib_name_matches_libpython,
};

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
    /// A script or object format that this platform does not recognize.
    Unknown,
}

#[derive(Debug, thiserror::Error)]
/// Failure while reading or parsing an executable image.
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
        chronon_process::is_permission_denied(self)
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

/// Check if an ELF/Mach-O section name is the PyRuntime section.
#[inline]
pub fn is_pyruntime_section_name(name: &str) -> bool {
    name == "PyRuntime" || name == ".PyRuntime"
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
    fn pyruntime_section_name_matches() {
        assert!(is_pyruntime_section_name("PyRuntime"));
        assert!(is_pyruntime_section_name(".PyRuntime"));
        assert!(!is_pyruntime_section_name("pyruntime"));
        assert!(!is_pyruntime_section_name(""));
    }
}
