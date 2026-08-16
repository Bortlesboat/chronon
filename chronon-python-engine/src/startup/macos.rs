//! macOS startup Python detection via Mach-O inspection.
//!
//! Checks whether a process or file on disk is a Python executable by
//! inspecting Mach-O sections for `PyRuntime` and load commands for
//! `libpython` or `Python.framework` dependencies.

use std::path::Path;

use memmap2::Mmap;

use super::{
    is_pyruntime_section_name, lib_name_matches_libpython, ExecutableClassificationError,
    ExecutableKind,
};
use chronon_process::process::macos::executable_path;

/// Classify the current executable image for a live process.
pub fn classify_process_executable(
    pid: i32,
) -> Result<ExecutableKind, ExecutableClassificationError> {
    let path = executable_path(pid)
        .map_err(
            |source| ExecutableClassificationError::ProcessExecutableInspection { pid, source },
        )?
        .ok_or(ExecutableClassificationError::ProcessExecutableUnavailable { pid })?;
    classify_executable_path(&path)
}

/// Best-effort check for loaded Python runtime images.
///
/// Enumerates the memory regions of the target process and checks whether
/// any mapped file is `libpython` or the `Python.framework` runtime.
/// This is intentionally a hint, not an authoritative readiness signal.
pub fn process_has_loaded_libpython(pid: i32) -> Result<bool, ExecutableClassificationError> {
    let task = chronon_process::process::macos::get_task_for_pid(pid)
        .map_err(|source| ExecutableClassificationError::MappedImages { pid, source })?;

    // Advisory only — if region enumeration fails (e.g. restricted task
    // port), report "not seen" and let the runtime-search path produce
    // the authoritative permission diagnostic.
    let result = chronon_process::process::macos::for_each_mapped_region(pid, &task, |region| {
        if is_python_runtime_image(region.path) {
            std::ops::ControlFlow::Break(())
        } else {
            std::ops::ControlFlow::Continue(())
        }
    })
    .map_err(|source| ExecutableClassificationError::MappedImages { pid, source })?;
    Ok(result.is_break())
}

/// Classify a file on disk as Python, native, or unknown.
pub(super) fn classify_executable_path(
    path: &Path,
) -> Result<ExecutableKind, ExecutableClassificationError> {
    let file = std::fs::File::open(path).map_err(|source| ExecutableClassificationError::Open {
        path: path.to_owned(),
        source,
    })?;
    // SAFETY: Memory-mapping a file is safe when the file is opened read-only
    // and we do not modify the backing storage while the mapping is live.
    let mmap =
        (unsafe { Mmap::map(&file) }).map_err(|source| ExecutableClassificationError::Map {
            path: path.to_owned(),
            source,
        })?;
    let object =
        goblin::Object::parse(&mmap).map_err(|source| ExecutableClassificationError::Parse {
            path: path.to_owned(),
            source,
        })?;
    match object {
        goblin::Object::Mach(goblin::mach::Mach::Binary(macho)) => Ok(classify_macho(&macho)),
        goblin::Object::Mach(goblin::mach::Mach::Fat(fat)) => {
            for index in 0..fat.narches {
                let arch =
                    fat.get(index)
                        .map_err(|source| ExecutableClassificationError::Parse {
                            path: path.to_owned(),
                            source,
                        })?;
                if matches!(arch,
                    goblin::mach::SingleArch::MachO(ref macho)
                        if classify_macho(macho) == ExecutableKind::PythonBinary
                ) {
                    return Ok(ExecutableKind::PythonBinary);
                }
            }
            Ok(ExecutableKind::NativeBinary)
        }
        _ => Ok(ExecutableKind::Unknown),
    }
}

fn classify_macho(macho: &goblin::mach::MachO) -> ExecutableKind {
    if macho_has_pyruntime_section(macho) || macho_depends_on_python_runtime(macho) {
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

fn macho_depends_on_python_runtime(macho: &goblin::mach::MachO) -> bool {
    macho.libs.iter().any(|lib| is_python_runtime_image(lib))
}

/// Return whether a mapped image path is the CPython runtime itself.
///
/// Free-threaded python.org builds use `PythonT.framework/PythonT`, while
/// regular framework builds use `Python.framework/Python`.
#[must_use]
fn is_python_runtime_path(path: &Path) -> bool {
    let Some(filename) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    if lib_name_matches_libpython(filename) {
        return true;
    }

    let framework = match filename {
        "Python" => "Python.framework",
        "PythonT" => "PythonT.framework",
        _ => return false,
    };
    path.ancestors().any(|ancestor| {
        ancestor
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name == framework)
    })
}

fn is_python_runtime_image(image: &str) -> bool {
    is_python_runtime_path(Path::new(image))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_checks_return_errors() {
        assert!(
            classify_executable_path(std::path::Path::new("/definitely/nonexistent/binary"))
                .is_err()
        );
    }

    #[test]
    fn invalid_pid_checks_return_errors() {
        assert!(classify_process_executable(-1).is_err());
        assert!(process_has_loaded_libpython(-1).is_err());
    }

    #[test]
    fn python_framework_runtime_paths_match() {
        assert!(is_python_runtime_image(
            "/Library/Frameworks/Python.framework/Versions/3.14/Python"
        ));
        assert!(is_python_runtime_image(
            "@rpath/Python.framework/Versions/3.13/Python"
        ));
        assert!(is_python_runtime_image(
            "/Library/Frameworks/PythonT.framework/Versions/3.15/PythonT"
        ));
        assert!(is_python_runtime_image("libpython3.14.dylib"));
        assert!(!is_python_runtime_image(
            "/Library/Frameworks/Other.framework/Versions/1/Other"
        ));
        assert!(!is_python_runtime_image(
            "/Library/Frameworks/Python.framework/Versions/3.14/helper"
        ));
    }
}
