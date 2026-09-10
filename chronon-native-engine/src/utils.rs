//! Shared native helpers.
//! Native module-name extraction.

#[cfg(target_os = "linux")]
pub(crate) use chronon_process::is_python_module;

/// Extract a filename from a path, falling back to the full path.
#[inline]
#[must_use]
pub(crate) fn path_to_name(path: &std::path::Path) -> String {
    path.file_name().map_or_else(
        || path.to_string_lossy().to_string(),
        |s| s.to_string_lossy().to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_to_name_uses_the_basename_or_original_path() {
        assert_eq!(
            path_to_name(std::path::Path::new("/usr/lib/libpython.so")),
            "libpython.so"
        );
        assert_eq!(path_to_name(std::path::Path::new("/")), "/");
    }
}
