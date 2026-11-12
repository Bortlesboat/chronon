//! Capture semantic pathlib data. Display syntax belongs to the formatter.

use super::{
    object_slots::read_slot_values_by_names,
    sequence::PtrSequenceCursor,
    type_object::{is_unicode, read_type_mro, read_type_name, type_module_has_prefix, TypeInfo},
};
use crate::objects::capture::{CaptureBudget, ChildAddresses, ChildReader};
use crate::objects::unicode::read_py_unicode_preview;
use crate::offsets::{PyDebugOffsets, PY_TPFLAGS_LIST_SUBCLASS};
pub(super) use crate::preview::PathType;
use crate::preview::{CapturedPart, PythonString, SimpleValue};
use chronon_process::{ProcessMemory, RemoteAddress};

pub(super) fn path_flavor_for_type<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    type_addr: RemoteAddress,
    budget: &CaptureBudget,
) -> crate::Result<Option<PathType>> {
    let mut has_pure_path = false;
    let mut flavor = None;
    for class_addr in read_type_mro(handle, offsets, type_addr, budget)?.value {
        let name = read_type_name(handle, offsets, class_addr, 32, budget)?;
        if name.omitted.is_some() {
            continue;
        }
        let name = name.value.as_slice();
        if !matches!(
            name,
            b"PurePath" | b"PurePosixPath" | b"PosixPath" | b"PureWindowsPath" | b"WindowsPath"
        ) || !type_module_has_prefix(handle, offsets, class_addr, "pathlib", budget)?
        {
            continue;
        }
        match name {
            b"PurePath" => has_pure_path = true,
            b"PurePosixPath" | b"PosixPath" => flavor = Some(PathType::Posix),
            b"PureWindowsPath" | b"WindowsPath" => flavor = Some(PathType::Windows),
            _ => {}
        }
    }
    Ok(has_pure_path.then_some(flavor).flatten())
}

pub(super) fn read_path<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
    type_name: &CapturedPart<Vec<u8>>,
    flavor: PathType,
    max_units: usize,
    budget: &CaptureBudget,
) -> crate::Result<Option<SimpleValue>> {
    let slots = read_slot_values_by_names(handle, offsets, addr, &["_str", "_raw_paths"], budget)?;
    let cached = slots.value[0];
    let path = if let Some(cached) = cached {
        if !is_unicode(handle, offsets, cached)? {
            return Ok(None);
        }
        read_py_unicode_preview(handle, offsets, cached, max_units, budget)?
    } else {
        let Some(raw_paths) = slots.value[1] else {
            return Ok(None);
        };
        if slots.omitted.is_some() {
            return Ok(None);
        }
        if !TypeInfo::read(handle, offsets, raw_paths)?
            .is_some_and(|info| info.flags & PY_TPFLAGS_LIST_SUBCLASS != 0)
        {
            return Ok(None);
        }
        let mut cursor = PtrSequenceCursor::list(handle, offsets, raw_paths)?;
        let count = cursor.len();
        let bytes = count
            .checked_mul(std::mem::size_of::<PythonString>())
            .ok_or_else(|| crate::Error::InvalidData("path segment storage overflow".into()))?;
        if !budget.reserve_storage(bytes) {
            return Err(crate::Error::InvalidData(
                "path segment storage budget exhausted".into(),
            ));
        }
        let mut parts = Vec::with_capacity(count);
        while let Some(item) = cursor.next(handle, budget)? {
            let ChildAddresses::Value(part) = item else {
                return Ok(None);
            };
            if !is_unicode(handle, offsets, part)? {
                return Ok(None);
            }
            let part = read_py_unicode_preview(handle, offsets, part, usize::MAX, budget)?;
            if part.omitted.is_some() {
                return Ok(None);
            }
            parts.push(part.value);
        }
        // A missing segment could reset the entire path. No partial join is valid.
        if parts.len() != count
            || <PtrSequenceCursor as ChildReader<P>>::completion(&cursor).is_some()
        {
            return Ok(None);
        }
        normalize_paths(flavor, &parts, offsets.minor_version(), budget)?.into_prefix(max_units)
    };
    if !budget.reserve_storage(type_name.value.len()) {
        return Err(crate::Error::InvalidData(
            "path type label storage budget exhausted".into(),
        ));
    }
    Ok(Some(SimpleValue::Path {
        type_name: type_name.clone(),
        flavor,
        path,
    }))
}

fn slash(point: u32) -> bool {
    point == u32::from('/') || point == u32::from('\\')
}

/// CPython ntpath.splitroot semantics, retaining original code points.
fn windows_root(path: &[u32]) -> (&[u32], &[u32], &[u32]) {
    let empty = &path[..0];
    if path.first().is_some_and(|point| slash(*point)) {
        if path.get(1).is_some_and(|point| slash(*point)) {
            let unc = [92, 92, 63, 92, 85, 78, 67, 92];
            let extended_unc = path.len() >= unc.len()
                && path[..unc.len()].iter().zip(unc).all(|(&point, expected)| {
                    if expected == 92 {
                        slash(point)
                    } else {
                        point == expected
                            || ((65..=90).contains(&expected) && point == expected + 32)
                    }
                });
            let start = if extended_unc { 8 } else { 2 };
            let Some(first) = path[start..]
                .iter()
                .position(|point| slash(*point))
                .map(|index| index + start)
            else {
                return (path, empty, empty);
            };
            let Some(second) = path[first + 1..]
                .iter()
                .position(|point| slash(*point))
                .map(|index| index + first + 1)
            else {
                return (path, empty, empty);
            };
            (
                &path[..second],
                &path[second..second + 1],
                &path[second + 1..],
            )
        } else {
            (empty, &path[..1], &path[1..])
        }
    } else if path.get(1) == Some(&u32::from(':')) {
        if path.get(2).is_some_and(|point| slash(*point)) {
            (&path[..2], &path[2..3], &path[3..])
        } else {
            (&path[..2], empty, &path[2..])
        }
    } else {
        (empty, empty, path)
    }
}

// str::to_lowercase handles contextual sigma; char::to_lowercase does not.
// Surrogates are uncased boundaries in Python, so scalar runs can be lowered
// separately while retaining every surrogate unchanged.
fn lowercase_drive(path: &[u32], budget: &CaptureBudget) -> crate::Result<Vec<u32>> {
    let bytes = path
        .len()
        .checked_mul(64)
        .ok_or_else(|| crate::Error::InvalidData("path comparison size overflow".into()))?;
    if !budget.reserve_storage(bytes) || !budget.charge_work(bytes) {
        return Err(crate::Error::InvalidData(
            "path comparison budget exhausted".into(),
        ));
    }
    let mut lowered = Vec::with_capacity(path.len().saturating_mul(3));
    for run in path.split_inclusive(|point| char::from_u32(*point).is_none()) {
        let scalar_len = run.len()
            - usize::from(
                run.last()
                    .is_some_and(|point| char::from_u32(*point).is_none()),
            );
        let text: String = run[..scalar_len]
            .iter()
            .map(|point| char::from_u32(*point).unwrap())
            .collect();
        lowered.extend(text.to_lowercase().chars().map(u32::from));
        lowered.extend_from_slice(&run[scalar_len..]);
    }
    Ok(lowered)
}

fn same_drive(
    left: &[u32],
    right: &[u32],
    python_minor: u32,
    budget: &CaptureBudget,
) -> crate::Result<bool> {
    if left == right {
        return Ok(true);
    }
    let ascii_lower = |point: &u32| {
        if (65..=90).contains(point) {
            *point + 32
        } else {
            *point
        }
    };
    if left
        .iter()
        .map(ascii_lower)
        .eq(right.iter().map(ascii_lower))
    {
        return Ok(true);
    }
    if left.iter().chain(right).all(|point| *point < 128) {
        return Ok(false);
    }
    // Case mappings change between Python releases. A host Unicode table
    // cannot establish equality for a target that uses another table.
    let target_unicode = match python_minor {
        12 => (15, 0, 0),
        13 => (15, 1, 0),
        14 => (16, 0, 0),
        15 => (17, 0, 0),
        _ => {
            return Err(crate::Error::InvalidData(
                "unknown target Unicode case table".into(),
            ));
        }
    };
    if target_unicode != char::UNICODE_VERSION {
        return Err(crate::Error::InvalidData(
            "target Unicode case table differs from the path decoder".into(),
        ));
    }
    Ok(lowercase_drive(left, budget)? == lowercase_drive(right, budget)?)
}

fn windows_join(
    parts: &[PythonString],
    capacity: usize,
    python_minor: u32,
    budget: &CaptureBudget,
) -> crate::Result<Vec<u32>> {
    let mut drive = Vec::with_capacity(capacity);
    let mut root = Vec::with_capacity(1);
    let mut tail = Vec::with_capacity(capacity);
    for (index, part) in parts.iter().enumerate() {
        let (next_drive, next_root, next_tail) = windows_root(part.codepoints());
        if index == 0
            || !next_root.is_empty()
            || (!next_drive.is_empty() && !same_drive(next_drive, &drive, python_minor, budget)?)
        {
            if index == 0 || !next_drive.is_empty() || drive.is_empty() {
                drive.clear();
                drive.extend_from_slice(next_drive);
            }
            root.clear();
            root.extend_from_slice(next_root);
            tail.clear();
            tail.extend_from_slice(next_tail);
            continue;
        }
        if !next_drive.is_empty() {
            drive.clear();
            drive.extend_from_slice(next_drive);
        }
        if tail.last().is_some_and(|point| !slash(*point)) {
            tail.push(92);
        }
        tail.extend_from_slice(next_tail);
    }
    let mut joined = Vec::with_capacity(capacity);
    joined.extend_from_slice(&drive);
    if !tail.is_empty()
        && root.is_empty()
        && drive
            .last()
            .is_some_and(|point| !slash(*point) && *point != 58)
    {
        joined.push(92);
    }
    joined.extend_from_slice(&root);
    joined.extend_from_slice(&tail);
    Ok(joined)
}

fn normalize_paths(
    flavor: PathType,
    parts: &[PythonString],
    python_minor: u32,
    budget: &CaptureBudget,
) -> crate::Result<PythonString> {
    let units = parts
        .iter()
        .try_fold(parts.len() + 2, |sum, part| sum.checked_add(part.len()))
        .ok_or_else(|| crate::Error::InvalidData("path normalization size overflow".into()))?;
    // Precharge all temporary buffers and the result. None grows past units.
    let storage = units
        .checked_mul(8 * std::mem::size_of::<u32>())
        .and_then(|bytes| bytes.checked_add(PythonString::allocation_bytes(0)))
        .ok_or_else(|| crate::Error::InvalidData("path normalization storage overflow".into()))?;
    if !budget.reserve_storage(storage) || !budget.charge_work(units.saturating_mul(8)) {
        return Err(crate::Error::InvalidData(
            "path normalization budget exhausted".into(),
        ));
    }
    let mut joined = if flavor == PathType::Windows {
        windows_join(parts, units, python_minor, budget)?
    } else {
        let mut joined = Vec::with_capacity(units);
        for part in parts {
            let points = part.codepoints();
            if points.first() == Some(&47) {
                joined.clear();
            } else if joined.last().is_some_and(|point| *point != 47) {
                joined.push(47);
            }
            joined.extend_from_slice(points);
        }
        joined
    };
    let separator = if flavor == PathType::Windows { 92 } else { 47 };
    if flavor == PathType::Windows {
        for point in &mut joined {
            if *point == 47 {
                *point = 92;
            }
        }
    }
    let mut output = Vec::with_capacity(units);
    let mut drive_prefix_len = 0;
    let remainder = if flavor == PathType::Windows {
        let (drive, root, tail) = windows_root(&joined);
        drive_prefix_len = drive.len();
        output.extend_from_slice(drive);
        output.extend_from_slice(root);
        if root.is_empty() && drive.first() == Some(&92) && drive.last() != Some(&92) {
            let chunk_count = drive.split(|point| *point == 92).count();
            let device = drive.split(|point| *point == 92).nth(2).unwrap_or_default();
            if (chunk_count == 4
                && !device.is_empty()
                && device != [63]
                && device != [46]
                && device != [63, 46])
                || chunk_count == 6
            {
                output.push(92);
            }
        }
        tail
    } else {
        let root_len = if joined.starts_with(&[47, 47]) && joined.get(2) != Some(&47) {
            2
        } else {
            usize::from(joined.first() == Some(&47))
        };
        output.extend_from_slice(&joined[..root_len]);
        &joined[root_len..]
    };
    for part in remainder
        .split(|point| *point == separator)
        .filter(|part| !part.is_empty() && *part != [46])
    {
        if output.last().is_some_and(|point| {
            *point != separator
                && !(flavor == PathType::Windows
                    && *point == 58
                    && output.len() == drive_prefix_len)
        }) {
            output.push(separator);
        }
        output.extend_from_slice(part);
    }
    if output.is_empty() {
        output.push(46);
    }
    Ok(PythonString::from_codepoints(output).unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects::capture::CaptureLimits;

    fn host_python_minor() -> Option<u32> {
        match char::UNICODE_VERSION {
            (15, 0, 0) => Some(12),
            (15, 1, 0) => Some(13),
            (16, 0, 0) => Some(14),
            (17, 0, 0) => Some(15),
            _ => None,
        }
    }

    fn normalized(flavor: PathType, parts: &[&str]) -> String {
        let budget = CaptureBudget::new(CaptureLimits {
            work: 1 << 20,
            storage: 1 << 20,
            occurrences: 32,
        });
        let parts: Vec<_> = parts.iter().map(|part| PythonString::from(*part)).collect();
        normalize_paths(flavor, &parts, 15, &budget)
            .unwrap()
            .to_utf8()
            .unwrap()
    }

    #[test]
    fn posix_normalization_preserves_pathlib_semantics() {
        for (parts, expected) in [
            (vec![".", "a"], "a"),
            (vec!["a", ".", "b"], "a/b"),
            (vec!["a//b///c/"], "a/b/c"),
            (vec!["a", "/reset", "b"], "/reset/b"),
            (vec!["//server///share"], "//server/share"),
            (vec!["///server/share"], "/server/share"),
            (vec!["a", "..", "b"], "a/../b"),
            (vec!["", ""], "."),
        ] {
            assert_eq!(normalized(PathType::Posix, &parts), expected, "{parts:?}");
        }
    }

    #[test]
    fn windows_normalization_handles_roots_drives_and_unc() {
        for (parts, expected) in [
            (vec!["C:/a", "D:b"], "D:b"),
            (vec!["C:/a", "c:b"], "c:\\a\\b"),
            (vec!["C:/a", "\\root"], "C:\\root"),
            (vec![".", "a"], "a"),
            (vec!["C:", "a", ".", "b"], "C:a\\b"),
            (vec!["C:/a//b///"], "C:\\a\\b"),
            (vec!["//server/share"], "\\\\server\\share\\"),
            (vec!["///", "a"], "\\\\\\a"),
            (vec!["//?./share"], "\\\\?.\\share"),
            (vec!["//server/share", "file"], "\\\\server\\share\\file"),
            (vec!["//?/UNC/server/share"], "\\\\?\\UNC\\server\\share\\"),
            (vec!["C:foo:", "bar"], "C:foo:\\bar"),
            (vec!["//server", "foo"], "\\\\server\\foo\\"),
            (vec!["//./C:", "foo"], "\\\\.\\C:foo"),
            (vec!["C:/foo", "c:"], "c:\\foo"),
            (vec!["C:/foo", "c:/"], "c:\\"),
            (
                vec!["//_/UNC/server/share", "foo"],
                "\\\\_\\UNC\\server\\share\\foo",
            ),
            (vec!["", ""], "."),
        ] {
            assert_eq!(normalized(PathType::Windows, &parts), expected, "{parts:?}");
        }
    }

    #[test]
    fn unicode_drive_normalization_respects_host_table_compatibility() {
        for (parts, expected) in [
            (["//ΟΣ/share/a", "//Ος/share"], "\\\\Ος\\share\\a"),
            (["K:/a", "K:b"], "K:\\a\\b"),
        ] {
            let budget = CaptureBudget::new(CaptureLimits {
                work: 1 << 20,
                storage: 1 << 20,
                occurrences: 32,
            });
            let parts = parts.map(PythonString::from);
            let matching_minor = host_python_minor();
            let result = normalize_paths(
                PathType::Windows,
                &parts,
                matching_minor.unwrap_or(15),
                &budget,
            );
            if matching_minor.is_some() {
                assert_eq!(result.unwrap().to_utf8().unwrap(), expected);
            } else {
                assert!(
                    result.is_err(),
                    "the host has no compatible Python case table"
                );
            }
        }
    }

    #[test]
    fn more_than_sixteen_raw_segments_remain_complete() {
        let parts: Vec<_> = (0..20).map(|index| format!("p{index:02}")).collect();
        let refs: Vec<_> = parts.iter().map(String::as_str).collect();
        assert_eq!(normalized(PathType::Posix, &refs), parts.join("/"));
    }

    #[test]
    fn normalization_preserves_surrogates_as_codepoints() {
        let budget = CaptureBudget::new(CaptureLimits {
            work: 1000,
            storage: 1000,
            occurrences: 4,
        });
        let parts = [
            PythonString::from("."),
            PythonString::from_codepoints(vec![0xd800, 47, 97]).unwrap(),
        ];
        assert_eq!(
            normalize_paths(PathType::Posix, &parts, 15, &budget)
                .unwrap()
                .codepoints(),
            &[0xd800, 47, 97]
        );
    }
    #[test]
    fn unicode_drive_comparison_requires_the_targets_case_table() {
        let budget = CaptureBudget::new(CaptureLimits {
            work: 100_000,
            storage: 100_000,
            occurrences: 4,
        });
        let parts = [
            PythonString::from("//\u{1c89}/share/a"),
            PythonString::from("//\u{1c8a}/share"),
        ];
        for minor in [13, 14, 15] {
            let result = normalize_paths(PathType::Windows, &parts, minor, &budget);
            if Some(minor) == host_python_minor() {
                assert!(result.is_ok());
            } else {
                assert!(
                    result.is_err(),
                    "Python {minor} uses a different case table"
                );
            }
        }
        let drive = PythonString::from("//Σ/share");
        assert!(same_drive(drive.codepoints(), drive.codepoints(), 13, &budget).unwrap());
    }
}
