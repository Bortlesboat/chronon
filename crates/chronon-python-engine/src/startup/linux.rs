//! Linux startup Python detection via ELF inspection.
//!
//! Checks whether a process or file on disk is a Python executable by
//! inspecting ELF section headers for `PyRuntime` and DT_NEEDED entries
//! for `libpython`.

use std::path::Path;

use memmap2::Mmap;

use super::{
    is_pyruntime_section_name, lib_name_matches_libpython, ExecutableClassificationError,
    ExecutableKind,
};
use chronon_process::proc_maps::{proc_maps_entries_iter, ProcMapEntry};

/// Classify the current executable image for a live process.
pub fn classify_process_executable(
    pid: i32,
) -> Result<ExecutableKind, ExecutableClassificationError> {
    let path = format!("/proc/{pid}/exe");
    classify_executable_path(Path::new(&path)).map_err(|error| match error {
        ExecutableClassificationError::Open { source, .. } => {
            ExecutableClassificationError::ProcessExecutable { pid, source }
        }
        error => error,
    })
}

/// Best-effort check for a loaded `libpython` mapping in `/proc/{pid}/maps`.
pub fn process_has_loaded_libpython(pid: i32) -> Result<bool, ExecutableClassificationError> {
    let maps = std::fs::read_to_string(format!("/proc/{pid}/maps"))
        .map_err(|source| ExecutableClassificationError::ProcessMappings { pid, source })?;
    for entry in proc_maps_entries_iter(&maps) {
        let entry =
            entry.map_err(
                |source| ExecutableClassificationError::ProcessMappingsParse { pid, source },
            )?;
        if map_has_loaded_libpython(&entry) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Open a file, memory-map it, parse it as ELF, and pass it to a callback.
///
/// # Errors
/// Returns an error if the file cannot be opened, mapped, or parsed.
fn with_parsed_elf<T>(
    path: &Path,
    f: impl FnOnce(&goblin::elf::Elf<'_>) -> T,
) -> Result<T, ExecutableClassificationError> {
    let file = std::fs::File::open(path).map_err(|source| ExecutableClassificationError::Open {
        path: path.to_owned(),
        source,
    })?;
    // SAFETY: `file` is valid for the mapping call. This assumes that the
    // executable is not modified in place while the read-only map is alive.
    let mmap =
        unsafe { Mmap::map(&file) }.map_err(|source| ExecutableClassificationError::Map {
            path: path.to_owned(),
            source,
        })?;
    let elf =
        goblin::elf::Elf::parse(&mmap).map_err(|source| ExecutableClassificationError::Parse {
            path: path.to_owned(),
            source,
        })?;
    Ok(f(&elf))
}

/// Classify a file on disk as Python, native, or unknown.
pub(super) fn classify_executable_path(
    path: &Path,
) -> Result<ExecutableKind, ExecutableClassificationError> {
    with_parsed_elf(path, |elf| {
        if elf_has_pyruntime_section(elf) || elf_depends_on_libpython(elf) {
            ExecutableKind::PythonBinary
        } else {
            ExecutableKind::NativeBinary
        }
    })
}

/// Check if the ELF has a `PyRuntime` or `.PyRuntime` section.
fn elf_has_pyruntime_section(elf: &goblin::elf::Elf<'_>) -> bool {
    elf.section_headers.iter().any(|s| {
        elf.shdr_strtab
            .get_at(s.sh_name)
            .is_some_and(is_pyruntime_section_name)
    })
}

/// Check if the ELF depends on libpython (via DT_NEEDED).
fn elf_depends_on_libpython(elf: &goblin::elf::Elf<'_>) -> bool {
    elf.libraries
        .iter()
        .any(|lib| lib_name_matches_libpython(lib))
}

fn map_has_loaded_libpython(entry: &ProcMapEntry) -> bool {
    entry
        .path()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .is_some_and(lib_name_matches_libpython)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_matching_uses_basename_for_deleted_mapping() {
        let Ok(maps) = chronon_process::proc_maps::proc_maps_entries(
            "7f8a8f5b2000-7f8a8f7f5000 r-xp 00000000 08:02 123456 /usr/lib/libpython3.13.so (deleted)\n\
             7f8a8f7f5000-7f8a8f8f5000 rw-p 00000000 00:00 0\n",
        ) else {
            panic!("valid process mappings were rejected");
        };
        assert!(map_has_loaded_libpython(&maps[0]));
        assert!(!map_has_loaded_libpython(&maps[1]));
    }

    #[test]
    fn missing_file_checks_return_errors() {
        let path = std::path::Path::new("/definitely/nonexistent/binary");
        assert!(classify_executable_path(path).is_err());
    }

    #[test]
    fn invalid_pid_checks_return_errors() {
        assert!(classify_process_executable(-1)
            .unwrap_err()
            .is_process_snapshot_unavailable());
        assert!(process_has_loaded_libpython(-1).is_err());
    }
}
