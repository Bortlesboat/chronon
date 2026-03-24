//! Linux startup Python detection via ELF inspection.
//!
//! Checks whether a process or file on disk is a Python executable by
//! inspecting ELF section headers for `PyRuntime` and DT_NEEDED entries
//! for `libpython`.

use std::path::Path;

use memmap2::Mmap;

use super::{is_pyruntime_section_name, lib_name_matches_libpython, ExecutableKind};

/// Check whether the process with the given PID is a Python executable.
///
/// Reads `/proc/{pid}/exe` and inspects the ELF for a `PyRuntime` section
/// or a `libpython` DT_NEEDED dependency.
#[must_use]
pub fn is_python_executable(pid: i32) -> bool {
    classify_process_executable(pid).is_python_binary()
}

/// Classify the current executable image for a live process.
#[must_use]
pub fn classify_process_executable(pid: i32) -> ExecutableKind {
    let Ok(path) = std::fs::read_link(format!("/proc/{pid}/exe")) else {
        return ExecutableKind::Unknown;
    };
    classify_executable_path(path.as_path())
}

/// Best-effort check for a loaded `libpython` mapping in `/proc/{pid}/maps`.
#[must_use]
pub fn process_has_loaded_libpython(pid: i32) -> bool {
    let Ok(maps) = std::fs::read_to_string(format!("/proc/{pid}/maps")) else {
        return false;
    };
    maps.lines().any(maps_line_has_loaded_libpython)
}

/// Open a file, memory-map it, parse as ELF, and pass to a callback.
///
/// Returns `None` if any step fails (missing file, invalid ELF, etc.).
fn with_parsed_elf<T>(path: &Path, f: impl FnOnce(&goblin::elf::Elf<'_>) -> T) -> Option<T> {
    let file = std::fs::File::open(path).ok()?;
    // SAFETY: Memory-mapping a file is safe when the file is opened read-only
    // and we do not modify the backing storage while the mapping is live.
    let mmap = unsafe { Mmap::map(&file) }.ok()?;
    let elf = goblin::elf::Elf::parse(&mmap).ok()?;
    Some(f(&elf))
}

/// Check whether a file on disk is a Python binary.
///
/// Inspects the ELF for a `PyRuntime` section or a `libpython` dependency.
#[must_use]
pub fn file_is_python_binary(path: &Path) -> bool {
    classify_executable_path(path).is_python_binary()
}

/// Classify a file on disk as Python, native, or unknown.
#[must_use]
pub fn classify_executable_path(path: &Path) -> ExecutableKind {
    with_parsed_elf(path, |elf| {
        if elf_has_pyruntime_section(elf) || elf_depends_on_libpython(elf) {
            ExecutableKind::PythonBinary
        } else {
            ExecutableKind::NativeBinary
        }
    })
    .unwrap_or(ExecutableKind::Unknown)
}

/// Check whether a file on disk exposes any of `target_symbols`.
#[must_use]
pub fn file_has_any_target_symbols(path: &Path, target_symbols: &[&str]) -> bool {
    with_parsed_elf(path, |elf| elf_has_any_symbol_names(elf, target_symbols)).unwrap_or(false)
}

fn elf_has_any_symbol_names(elf: &goblin::elf::Elf<'_>, target_symbols: &[&str]) -> bool {
    target_symbols
        .iter()
        .any(|&target| elf_has_symbol_name(elf, target))
}

fn elf_has_symbol_name(elf: &goblin::elf::Elf<'_>, target: &str) -> bool {
    elf.dynsyms.iter().any(|s| {
        elf.dynstrtab
            .get_at(s.st_name)
            .is_some_and(|name| name == target)
    }) || elf.syms.iter().any(|s| {
        elf.strtab
            .get_at(s.st_name)
            .is_some_and(|name| name == target)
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

fn maps_line_has_loaded_libpython(line: &str) -> bool {
    // /proc/<pid>/maps columns are:
    // address perms offset dev inode pathname...
    // If "(deleted)" is present, it's an extra token after pathname.
    let Some(path) = line.split_whitespace().nth(5) else {
        return false;
    };
    path.rsplit('/')
        .next()
        .is_some_and(lib_name_matches_libpython)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_line_matching_uses_basename_and_ignores_deleted_suffix() {
        let mapped =
            "7f8a8f5b2000-7f8a8f7f5000 r-xp 00000000 08:02 123456 /usr/lib/libpython3.13.so";
        let deleted = "7f8a8f5b2000-7f8a8f7f5000 r-xp 00000000 08:02 123456 /usr/lib/libpython3.13.so (deleted)";
        let anon = "7f8a8f5b2000-7f8a8f7f5000 rw-p 00000000 00:00 0";

        assert!(maps_line_has_loaded_libpython(mapped));
        assert!(maps_line_has_loaded_libpython(deleted));
        assert!(!maps_line_has_loaded_libpython(anon));
    }

    #[test]
    fn missing_file_checks_return_false() {
        assert!(!file_is_python_binary(std::path::Path::new(
            "/definitely/nonexistent/binary"
        )));
        assert!(!file_has_any_target_symbols(
            std::path::Path::new("/definitely/nonexistent/binary"),
            &["PyRuntime"],
        ));
    }

    #[test]
    fn invalid_pid_checks_return_false() {
        assert!(!is_python_executable(-1));
        assert!(!process_has_loaded_libpython(-1));
    }
}
