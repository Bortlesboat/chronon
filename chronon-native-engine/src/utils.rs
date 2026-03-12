//! Shared native helpers.

pub use chronon_process::startup::is_python_module;

/// Extract a filename from a path, falling back to the full path.
#[inline]
#[must_use]
pub fn path_to_name(path: &std::path::Path) -> String {
    path.file_name().map_or_else(
        || path.to_string_lossy().to_string(),
        |s| s.to_string_lossy().to_string(),
    )
}
