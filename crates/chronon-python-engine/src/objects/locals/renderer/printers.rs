use super::{
    object_slots::read_slot_values_by_names,
    sequence::PtrSequenceCursor,
    type_object::{read_type_mro, read_type_name, type_module_has_prefix},
};
use crate::objects::graph::{ChildCursor, CursorItem};
use crate::objects::unicode::read_py_unicode_preview;
use crate::offsets::PyDebugOffsets;
use crate::preview::{Bounded, Omitted, ScalarPreview};
use chronon_process::{ProcessMemory, RemoteAddress};

const MAX_PATH_SEGMENTS: usize = 16;
const PATH_STR_SLOT: &str = "_str";
const PATH_RAW_PATHS_SLOT: &str = "_raw_paths";

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum PathFlavor {
    Posix,
    Windows,
}

pub(super) fn path_flavor_for_type<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    type_addr: RemoteAddress,
    type_name: &str,
) -> crate::Result<Option<PathFlavor>> {
    // Match the stdlib class through its MRO and `__module__`. The dotted-prefix
    // check accepts pathlib submodules but rejects packages such as pathlib2.
    let mut has_pure_path = false;
    let mut flavor = None;

    for class_addr in read_type_mro(handle, offsets, type_addr)? {
        let name = read_type_name(handle, offsets, class_addr, type_name.len().max(32))?;
        let is_pathlib_class = matches!(
            name.as_str(),
            "PurePath" | "PurePosixPath" | "PosixPath" | "PureWindowsPath" | "WindowsPath"
        ) && type_module_has_prefix(handle, offsets, class_addr, "pathlib")?;
        match name.as_str() {
            "PurePath" if is_pathlib_class => has_pure_path = true,
            "PurePosixPath" | "PosixPath" if is_pathlib_class => flavor = Some(PathFlavor::Posix),
            "PureWindowsPath" | "WindowsPath" if is_pathlib_class => {
                flavor = Some(PathFlavor::Windows)
            }
            _ => {}
        }
    }
    Ok(has_pure_path.then_some(flavor).flatten())
}

pub(super) fn render_path<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
    type_name: &str,
    flavor: PathFlavor,
    max_units: usize,
) -> crate::Result<Option<ScalarPreview>> {
    // `max_units` is the reader budget, how many source codepoints to pull. The
    // CLI's fitter reserves the `TypeName('…')` affixes at display time, so we
    // must not also reserve them here (that would double-count).

    let slots = PathSlotAddrs::read(handle, offsets, addr)?;
    let cached = read_cached_path_string(handle, offsets, slots.cached_str, max_units)?;
    let path = match cached {
        Some(path) => Some(path),
        None => read_raw_path_string(handle, offsets, slots.raw_paths, flavor, max_units)?,
    };
    let Some(mut path) = path else {
        return Ok(None);
    };
    flavor.display_path(&mut path);
    Ok(Some(ScalarPreview::ReprCall {
        type_name: type_name.to_string(),
        inner: path,
    }))
}

struct PathSlotAddrs {
    cached_str: Option<RemoteAddress>,
    raw_paths: Option<RemoteAddress>,
}

impl PathSlotAddrs {
    fn read<P: ProcessMemory>(
        handle: &P,
        offsets: &PyDebugOffsets,
        addr: RemoteAddress,
    ) -> crate::Result<Self> {
        let addrs = read_slot_values_by_names(
            handle,
            offsets,
            addr,
            &[PATH_STR_SLOT, PATH_RAW_PATHS_SLOT],
        )?;
        Ok(Self {
            cached_str: addrs.first().copied().flatten(),
            raw_paths: addrs.get(1).copied().flatten(),
        })
    }
}

fn read_cached_path_string<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    str_addr: Option<RemoteAddress>,
    max_units: usize,
) -> crate::Result<Option<Bounded<String>>> {
    let Some(str_addr) = str_addr else {
        return Ok(None);
    };
    read_py_unicode_preview(handle, offsets, str_addr, max_units)
        .map(Some)
        .or(Ok(None))
}

fn read_raw_path_string<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    raw_paths_addr: Option<RemoteAddress>,
    flavor: PathFlavor,
    max_units: usize,
) -> crate::Result<Option<Bounded<String>>> {
    // Read CPython's cached path segments directly. This does not call `repr`
    // or execute Python code. Unreadable segments are skipped.
    let Some(raw_paths_addr) = raw_paths_addr else {
        return Ok(None);
    };

    let mut cursor = PtrSequenceCursor::list(handle, offsets, raw_paths_addr)?;
    let len = cursor.len().min(MAX_PATH_SEGMENTS);
    let mut raw_paths = Vec::with_capacity(len);
    for _ in 0..len {
        let Some(item) = cursor.next(handle)? else {
            break;
        };
        let CursorItem::Value(path_addr) = item else {
            continue;
        };
        let Ok(raw_path) = read_py_unicode_preview(handle, offsets, path_addr, max_units) else {
            continue;
        };
        raw_paths.push(raw_path);
    }

    if raw_paths.is_empty() {
        return Ok(None);
    }
    Ok(Some(join_raw_paths(flavor, &raw_paths)))
}

/// Combine the segments' omission into the joined path's. Reassembling drops any
/// per-segment count, so any omitted segment yields a bare `Unknown`.
fn joined_omission(raw_paths: &[Bounded<String>]) -> Omitted {
    if raw_paths.iter().any(|raw| raw.omitted.is_some()) {
        Omitted::Unknown
    } else {
        Omitted::None
    }
}

fn join_raw_paths(flavor: PathFlavor, raw_paths: &[Bounded<String>]) -> Bounded<String> {
    // A later absolute segment resets the accumulated path, as pathlib does.
    if flavor == PathFlavor::Windows {
        return join_windows_raw_paths(raw_paths);
    }

    let separator = flavor.separator();
    let mut out = String::new();

    for raw in raw_paths.iter().filter(|raw| !raw.as_str().is_empty()) {
        let raw_str = raw.as_str();
        if is_absolute_path(raw_str, separator) {
            out.clear();
            out.push_str(raw_str);
            continue;
        }
        if out.is_empty() || out == "." {
            out.push_str(raw_str);
            continue;
        }
        if should_insert_separator(&out, separator) {
            out.push(separator);
        }
        out.push_str(raw_str);
    }

    let value = if out.is_empty() { ".".to_string() } else { out };
    Bounded::partial(value, joined_omission(raw_paths))
}

fn join_windows_raw_paths(raw_paths: &[Bounded<String>]) -> Bounded<String> {
    // A rooted segment keeps the current drive. A drive-relative segment does
    // not become absolute.
    let mut out = String::new();

    for raw in raw_paths.iter().filter(|raw| !raw.as_str().is_empty()) {
        let raw_str = raw.as_str();
        if is_windows_absolute(raw_str) {
            out.clear();
            out.push_str(raw_str);
            continue;
        }
        if is_windows_rooted(raw_str) {
            let drive = windows_drive(&out).unwrap_or("").to_string();
            out.clear();
            out.push_str(&drive);
            out.push_str(raw_str);
            continue;
        }
        if out.is_empty() || out == "." {
            out.push_str(raw_str);
            continue;
        }
        if should_insert_separator(&out, '\\') {
            out.push('\\');
        }
        out.push_str(raw_str);
    }

    let value = if out.is_empty() { ".".to_string() } else { out };
    Bounded::partial(value, joined_omission(raw_paths))
}

impl PathFlavor {
    fn separator(self) -> char {
        match self {
            Self::Posix => '/',
            Self::Windows => '\\',
        }
    }

    fn display_path(self, path: &mut Bounded<String>) {
        if self == Self::Windows {
            path.value = path.value.replace('\\', "/");
        }
    }
}

fn should_insert_separator(path: &str, separator: char) -> bool {
    !(path.ends_with(separator)
        || (separator == '\\' && path.len() == 2 && path.as_bytes()[1] == b':'))
}

fn is_absolute_path(path: &str, separator: char) -> bool {
    path.starts_with(separator)
        || (separator == '\\' && (is_windows_rooted(path) || is_windows_absolute(path)))
}

fn is_windows_absolute(path: &str) -> bool {
    path.starts_with("\\\\")
        || path.starts_with("//")
        || (path.len() >= 3
            && path.as_bytes()[1] == b':'
            && matches!(path.as_bytes()[2], b'\\' | b'/'))
}

fn is_windows_rooted(path: &str) -> bool {
    (path.starts_with('\\') || path.starts_with('/'))
        && !path.starts_with("\\\\")
        && !path.starts_with("//")
}

fn windows_drive(path: &str) -> Option<&str> {
    (path.len() >= 2 && path.as_bytes()[1] == b':').then_some(&path[..2])
}

#[cfg(test)]
mod tests {
    use super::{join_raw_paths, PathFlavor};
    use crate::preview::Bounded;

    fn segs(parts: &[&str]) -> Vec<Bounded<String>> {
        parts
            .iter()
            .map(|p| Bounded::complete((*p).to_string()))
            .collect()
    }

    fn displayed(flavor: PathFlavor, path: &str) -> String {
        let mut p = Bounded::complete(path.to_string());
        flavor.display_path(&mut p);
        p.value
    }

    #[test]
    fn joins_posix_raw_paths() {
        // WHEN
        let relative = join_raw_paths(PathFlavor::Posix, &segs(&["/tmp", "thing"]));
        let reset = join_raw_paths(PathFlavor::Posix, &segs(&["/tmp", "/reset"]));
        let empty = join_raw_paths(PathFlavor::Posix, &segs(&[""]));

        // THEN
        assert_eq!(relative.value, "/tmp/thing");
        assert_eq!(reset.value, "/reset");
        assert_eq!(empty.value, ".");
    }

    #[test]
    fn joins_windows_raw_paths() {
        // WHEN
        let drive = join_raw_paths(PathFlavor::Windows, &segs(&["C:\\", "tmp", "thing"]));
        let other_drive = join_raw_paths(PathFlavor::Windows, &segs(&["C:\\tmp", "D:\\reset"]));
        let unc = join_raw_paths(
            PathFlavor::Windows,
            &segs(&["\\\\server\\share", "file.txt"]),
        );
        let drive_relative = join_raw_paths(PathFlavor::Windows, &segs(&["C:", "relative.txt"]));
        let rooted_forward = join_raw_paths(PathFlavor::Windows, &segs(&["C:/tmp", "/reset"]));
        let rooted_back = join_raw_paths(PathFlavor::Windows, &segs(&["C:\\tmp", "\\reset"]));

        // THEN
        assert_eq!(drive.value, "C:\\tmp\\thing");
        assert_eq!(other_drive.value, "D:\\reset");
        assert_eq!(unc.value, "\\\\server\\share\\file.txt");
        assert_eq!(drive_relative.value, "C:relative.txt");
        assert_eq!(rooted_forward.value, "C:/reset");
        assert_eq!(rooted_back.value, "C:\\reset");
    }

    #[test]
    fn displays_windows_paths_as_posix() {
        // WHEN / THEN
        assert_eq!(
            displayed(PathFlavor::Windows, "C:\\tmp\\thing"),
            "C:/tmp/thing"
        );
        assert_eq!(
            displayed(PathFlavor::Windows, "\\\\server\\share\\file.txt"),
            "//server/share/file.txt"
        );
        assert_eq!(
            displayed(PathFlavor::Windows, "C:relative.txt"),
            "C:relative.txt"
        );
    }
}
