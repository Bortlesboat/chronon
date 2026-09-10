//! Python executable and runtime-library name recognition.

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
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

#[inline]
fn is_supported_python_abi_tag(byte: u8) -> bool {
    matches!(byte, b'd' | b't')
}

#[inline]
fn is_python_version_with_optional_abi_suffix(value: &str) -> bool {
    let version_end = value
        .find(|character: char| !character.is_ascii_digit() && character != '.')
        .unwrap_or(value.len());
    let (version, abi_suffix) = value.split_at(version_end);

    let version_ok = if version.contains('.') {
        is_dotted_numeric(version)
    } else {
        version.len() == 1 && version.bytes().all(|byte| byte.is_ascii_digit())
    };

    version_ok && abi_suffix.bytes().all(is_supported_python_abi_tag)
}

/// Check if a basename matches `python[<version>][<abi>]`.
/// Match `python[<version>][<abi>]`, with a one-digit or dotted version.
#[inline]
#[must_use]
pub fn is_python_executable_name(basename: &str) -> bool {
    match strip_ascii_prefix(basename, "python") {
        Some(rest) => rest.is_empty() || is_python_version_with_optional_abi_suffix(rest),
        None => false,
    }
}

/// Check if a module basename identifies the Python runtime.
/// Match a supported Python executable or runtime-library basename.
#[inline]
#[must_use]
pub fn is_python_module(name: &str) -> bool {
    is_python_executable_name(name) || lib_name_matches_libpython(name)
}

/// Check if a basename matches `libpython<version>[<abi>].so[.<abi>]` or
/// `libpython<version>[<abi>].dylib`.
#[must_use]
pub fn lib_name_matches_libpython(lib: &str) -> bool {
    let Some(rest) = strip_ascii_prefix(lib, "libpython") else {
        return false;
    };

    if let Some(pos) = rest.find(".so") {
        let version = &rest[..pos];
        let tail = &rest[pos + 3..];
        if is_python_version_with_optional_abi_suffix(version)
            && (tail.is_empty() || tail.starts_with('.'))
        {
            return true;
        }
    }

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

    #[test]
    fn libpython_name_requires_a_supported_version_shape() {
        assert!(lib_name_matches_libpython("libpython3.13.so"));
        assert!(lib_name_matches_libpython("libpython3.13.so.1.0"));
        assert!(lib_name_matches_libpython("libpython3.13.dylib"));
        assert!(lib_name_matches_libpython("libpython3.14t.so"));
        assert!(lib_name_matches_libpython("libpython3.14d.so"));
        assert!(!lib_name_matches_libpython("libpython311.so"));
        assert!(!lib_name_matches_libpython("libpython311d.so"));
        assert!(!lib_name_matches_libpython("libpython_shim.so"));
        assert!(!lib_name_matches_libpython("python"));
    }

    #[test]
    fn python_executable_name_requires_a_supported_version_shape() {
        assert!(is_python_executable_name("python"));
        assert!(is_python_executable_name("Python"));
        assert!(is_python_executable_name("python3"));
        assert!(is_python_executable_name("python3.13"));
        assert!(is_python_executable_name("python3.14t"));
        assert!(!is_python_executable_name("python_wrapper"));
        assert!(!is_python_executable_name("python311d"));
        assert!(!is_python_executable_name("python3.14x"));
    }

    #[test]
    fn python_module_matches_executables_and_runtime_libraries() {
        assert!(is_python_module("libpython3.13.so"));
        assert!(is_python_module("libpython3.14t.so"));
        assert!(is_python_module("python3.13"));
        assert!(is_python_module("python"));
        assert!(!is_python_module("python311d"));
        assert!(!is_python_module("libstdc++.so"));
        assert!(!is_python_module("libboost_python3.so"));
    }
}
