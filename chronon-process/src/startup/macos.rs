//! macOS startup Python detection via Mach-O inspection.
//!
//! Checks whether a process or file on disk is a Python executable by
//! inspecting Mach-O sections for `PyRuntime` and load commands for
//! `libpython` dependencies.

use std::path::Path;

use memmap2::Mmap;

use super::{is_pyruntime_section_name, lib_name_matches_libpython, ExecutableKind};
use crate::process::macos::executable_path;

/// Check whether the process with the given PID is a Python executable.
///
/// Uses `proc_pidpath` to resolve the executable path, then inspects the
/// Mach-O for a `PyRuntime` section or a `libpython` dependency.
#[must_use]
pub fn is_python_executable(pid: i32) -> bool {
    classify_process_executable(pid).is_python_binary()
}

/// Classify the current executable image for a live process.
#[must_use]
pub fn classify_process_executable(pid: i32) -> ExecutableKind {
    let Some(path) = executable_path(pid) else {
        return ExecutableKind::Unknown;
    };
    classify_executable_path(&path)
}

/// Best-effort check for loaded `libpython` images.
///
/// Enumerates the memory regions of the target process and checks whether
/// any mapped file has a basename starting with `libpython`.
/// This is intentionally a hint, not an authoritative readiness signal.
#[must_use]
pub fn process_has_loaded_libpython(pid: i32) -> bool {
    let task = match crate::process::macos::get_task_for_pid(pid) {
        Ok(task) => task,
        Err(e) => {
            tracing::debug!(
                "task_for_pid failed for pid {} ({}); cannot check loaded libs",
                pid,
                e
            );
            return false;
        }
    };

    // Advisory only — if region enumeration fails (e.g. restricted task
    // port), report "not seen" and let the runtime-search path produce
    // the authoritative permission diagnostic.
    crate::process::macos::for_each_mapped_region(pid, &task, |region| {
        if lib_name_matches_libpython(region.filename()) {
            std::ops::ControlFlow::Break(())
        } else {
            std::ops::ControlFlow::Continue(())
        }
    })
    .is_ok_and(|flow| flow.is_break())
}

/// Check whether a file on disk is a Python binary.
///
/// Inspects the Mach-O for a `PyRuntime` section or a `libpython` dependency.
#[must_use]
pub fn file_is_python_binary(path: &Path) -> bool {
    classify_executable_path(path).is_python_binary()
}

/// Classify a file on disk as Python, native, or unknown.
#[must_use]
pub fn classify_executable_path(path: &Path) -> ExecutableKind {
    let Ok(file) = std::fs::File::open(path) else {
        return ExecutableKind::Unknown;
    };
    // SAFETY: Memory-mapping a file is safe when the file is opened read-only
    // and we do not modify the backing storage while the mapping is live.
    let Ok(mmap) = (unsafe { Mmap::map(&file) }) else {
        return ExecutableKind::Unknown;
    };
    let Ok(object) = goblin::Object::parse(&mmap) else {
        return ExecutableKind::Unknown;
    };
    match object {
        goblin::Object::Mach(goblin::mach::Mach::Binary(macho)) => classify_macho(&macho),
        goblin::Object::Mach(goblin::mach::Mach::Fat(fat)) => {
            if (0..fat.narches).any(|i| {
                fat.get(i).is_ok_and(|arch| {
                    matches!(arch,
                        goblin::mach::SingleArch::MachO(ref macho)
                            if classify_macho(macho) == ExecutableKind::PythonBinary
                    )
                })
            }) {
                ExecutableKind::PythonBinary
            } else {
                ExecutableKind::NativeBinary
            }
        }
        _ => ExecutableKind::Unknown,
    }
}

fn classify_macho(macho: &goblin::mach::MachO) -> ExecutableKind {
    if macho_has_pyruntime_section(macho) || macho_depends_on_libpython(macho) {
        ExecutableKind::PythonBinary
    } else {
        ExecutableKind::NativeBinary
    }
}

fn macho_has_pyruntime_section(macho: &goblin::mach::MachO) -> bool {
    macho.segments.iter().any(|segment| {
        segment.sections().is_ok_and(|sections| {
            sections.iter().any(|(section, _)| {
                let name = std::str::from_utf8(&section.sectname)
                    .unwrap_or("")
                    .trim_end_matches('\0');
                is_pyruntime_section_name(name)
            })
        })
    })
}

fn macho_depends_on_libpython(macho: &goblin::mach::MachO) -> bool {
    macho.libs.iter().any(|lib| {
        let filename = lib.rsplit('/').next().unwrap_or(lib);
        lib_name_matches_libpython(filename)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_checks_return_false() {
        assert!(!file_is_python_binary(std::path::Path::new(
            "/definitely/nonexistent/binary"
        )));
    }

    #[test]
    fn invalid_pid_checks_return_false() {
        assert!(!is_python_executable(-1));
        assert!(!process_has_loaded_libpython(-1));
    }
}
