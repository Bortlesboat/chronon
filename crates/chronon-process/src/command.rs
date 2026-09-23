use std::io;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// Checks that a command path, or one matching `PATH` entry, is executable.
///
/// When no candidate succeeds, a non-executable candidate takes precedence
/// over `NotFound`.
pub fn preflight_command(program: &str) -> io::Result<()> {
    if command_has_path_separator(program) {
        return preflight_command_path(Path::new(program));
    }

    let mut saw_non_executable = false;
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            match preflight_command_path(&dir.join(program)) {
                Ok(()) => return Ok(()),
                Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                    saw_non_executable = true;
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
    }

    if saw_non_executable {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "permission denied",
        ))
    } else {
        Err(io::Error::new(io::ErrorKind::NotFound, "command not found"))
    }
}

fn command_has_path_separator(program: &str) -> bool {
    Path::new(program).components().count() > 1
}

fn preflight_command_path(path: &Path) -> io::Result<()> {
    let metadata = std::fs::metadata(path)?;
    if !metadata.is_file() || !is_executable(&metadata) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "permission denied",
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn is_executable(metadata: &std::fs::Metadata) -> bool {
    metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_metadata: &std::fs::Metadata) -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::preflight_command;

    #[test]
    fn rejects_missing_path() {
        let path =
            std::env::temp_dir().join(format!("chronon-missing-command-{}", std::process::id()));

        let err = preflight_command(path.to_str().unwrap()).unwrap_err();

        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_non_executable_path() {
        use std::os::unix::fs::PermissionsExt;

        let path = std::env::temp_dir().join(format!(
            "chronon-non-executable-command-{}",
            std::process::id()
        ));
        std::fs::write(&path, b"#!/bin/sh\nexit 0\n").unwrap();
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_mode(0o644);
        std::fs::set_permissions(&path, permissions).unwrap();

        let err = preflight_command(path.to_str().unwrap()).unwrap_err();
        let _ = std::fs::remove_file(&path);

        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn accepts_executable_path() {
        let path = std::env::current_exe().unwrap();

        preflight_command(path.to_str().unwrap()).unwrap();
    }
}
