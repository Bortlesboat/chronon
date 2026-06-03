use super::{
    list::ListCursor,
    object_slots::read_slot_values_by_names,
    type_object::{read_type_mro, read_type_name, type_module_has_prefix},
};
use crate::objects::graph::ChildCursor;
use crate::objects::locals::utils::escape_and_single_quote_string;
use crate::objects::reading::read_py_str;
use crate::objects::text::cap_to_chars;
use crate::offsets::PyDebugOffsets;
use chronon_process::{ProcessMemory, RemoteAddress};

const MAX_PATH_SEGMENTS: usize = 16;
const PATH_STR_SLOT: &str = "_str";
const PATH_RAW_PATHS_SLOT: &str = "_raw_paths";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ScalarPrinter {
    Path(PathFlavor),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PathFlavor {
    Posix,
    Windows,
}

pub(super) fn scalar_printer_for_type<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    type_addr: RemoteAddress,
    type_name: &str,
) -> chronon_process::Result<Option<ScalarPrinter>> {
    if let Some(flavor) = path_flavor_for_type(handle, offsets, type_addr, type_name)? {
        return Ok(Some(ScalarPrinter::Path(flavor)));
    }
    Ok(None)
}

impl ScalarPrinter {
    pub(super) fn render<P: ProcessMemory>(
        self,
        handle: &P,
        offsets: &PyDebugOffsets,
        addr: RemoteAddress,
        type_name: &str,
        max_chars: usize,
    ) -> chronon_process::Result<Option<String>> {
        match self {
            Self::Path(flavor) => render_path(handle, offsets, addr, type_name, flavor, max_chars),
        }
    }
}

fn path_flavor_for_type<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    type_addr: RemoteAddress,
    type_name: &str,
) -> chronon_process::Result<Option<PathFlavor>> {
    let mut has_pure_path = false;
    let mut flavor = None;

    for class_addr in read_type_mro(handle, offsets, type_addr)? {
        let name = read_type_name(handle, offsets, class_addr, type_name.len().max(32))
            .unwrap_or_default();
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

fn render_path<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
    type_name: &str,
    flavor: PathFlavor,
    max_chars: usize,
) -> chronon_process::Result<Option<String>> {
    let string_budget = max_chars.saturating_sub(type_name.len() + 3).max(8);
    let slots = PathSlotAddrs::read(handle, offsets, addr)?;
    let Some(path) = read_cached_path_string(handle, offsets, slots.cached_str, string_budget)?
        .or_else(|| {
            read_raw_path_string(handle, offsets, slots.raw_paths, flavor, string_budget)
                .ok()
                .flatten()
        })
    else {
        return Ok(None);
    };
    let path = flavor.display_path(&path);

    Ok(Some(cap_to_chars(
        format!("{}({})", type_name, escape_and_single_quote_string(&path)),
        max_chars,
    )))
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
    ) -> chronon_process::Result<Self> {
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
    max_chars: usize,
) -> chronon_process::Result<Option<String>> {
    let Some(str_addr) = str_addr else {
        return Ok(None);
    };
    read_py_str(handle, offsets, str_addr, max_chars as isize)
        .map(Some)
        .or(Ok(None))
}

fn read_raw_path_string<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    raw_paths_addr: Option<RemoteAddress>,
    flavor: PathFlavor,
    max_chars: usize,
) -> chronon_process::Result<Option<String>> {
    let Some(raw_paths_addr) = raw_paths_addr else {
        return Ok(None);
    };

    let mut cursor = ListCursor::new(handle, offsets, raw_paths_addr)?;
    let len = cursor.len().min(MAX_PATH_SEGMENTS);
    let mut raw_paths = Vec::with_capacity(len);
    for _ in 0..len {
        let Some(item) = cursor.next(handle)? else {
            break;
        };
        let Ok(raw_path) = read_py_str(handle, offsets, item.first, max_chars as isize) else {
            continue;
        };
        raw_paths.push(raw_path);
    }

    if raw_paths.is_empty() {
        return Ok(None);
    }
    Ok(Some(join_raw_paths(flavor, &raw_paths)))
}

fn join_raw_paths(flavor: PathFlavor, raw_paths: &[String]) -> String {
    if flavor == PathFlavor::Windows {
        return join_windows_raw_paths(raw_paths);
    }

    let separator = flavor.separator();
    let mut out = String::new();

    for raw in raw_paths.iter().filter(|raw| !raw.is_empty()) {
        if is_absolute_path(raw, separator) {
            out.clear();
            out.push_str(raw);
            continue;
        }
        if out.is_empty() || out == "." {
            out.push_str(raw);
            continue;
        }
        if should_insert_separator(&out, separator) {
            out.push(separator);
        }
        out.push_str(raw);
    }

    if out.is_empty() {
        ".".to_string()
    } else {
        out
    }
}

fn join_windows_raw_paths(raw_paths: &[String]) -> String {
    let mut out = String::new();

    for raw in raw_paths.iter().filter(|raw| !raw.is_empty()) {
        if is_windows_absolute(raw) {
            out.clear();
            out.push_str(raw);
            continue;
        }
        if is_windows_rooted(raw) {
            let drive = windows_drive(&out).unwrap_or("").to_string();
            out.clear();
            out.push_str(&drive);
            out.push_str(raw);
            continue;
        }
        if out.is_empty() || out == "." {
            out.push_str(raw);
            continue;
        }
        if should_insert_separator(&out, '\\') {
            out.push('\\');
        }
        out.push_str(raw);
    }

    if out.is_empty() {
        ".".to_string()
    } else {
        out
    }
}

impl PathFlavor {
    fn separator(self) -> char {
        match self {
            Self::Posix => '/',
            Self::Windows => '\\',
        }
    }

    fn display_path(self, path: &str) -> String {
        match self {
            Self::Posix => path.to_string(),
            Self::Windows => path.replace('\\', "/"),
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

    #[test]
    fn joins_posix_raw_paths() {
        // GIVEN
        let relative_segments = ["/tmp".to_string(), "thing".to_string()];
        let reset_segments = ["/tmp".to_string(), "/reset".to_string()];
        let empty_segments = ["".to_string()];

        // WHEN
        let relative = join_raw_paths(PathFlavor::Posix, &relative_segments);
        let reset = join_raw_paths(PathFlavor::Posix, &reset_segments);
        let empty = join_raw_paths(PathFlavor::Posix, &empty_segments);

        // THEN
        assert_eq!(relative, "/tmp/thing");
        assert_eq!(reset, "/reset");
        assert_eq!(empty, ".");
    }

    #[test]
    fn joins_windows_raw_paths() {
        // GIVEN
        let drive_segments = ["C:\\".to_string(), "tmp".to_string(), "thing".to_string()];
        let other_drive_segments = ["C:\\tmp".to_string(), "D:\\reset".to_string()];
        let unc_segments = ["\\\\server\\share".to_string(), "file.txt".to_string()];
        let drive_relative_segments = ["C:".to_string(), "relative.txt".to_string()];
        let rooted_forward_segments = ["C:/tmp".to_string(), "/reset".to_string()];
        let rooted_back_segments = ["C:\\tmp".to_string(), "\\reset".to_string()];

        // WHEN
        let drive = join_raw_paths(PathFlavor::Windows, &drive_segments);
        let other_drive = join_raw_paths(PathFlavor::Windows, &other_drive_segments);
        let unc = join_raw_paths(PathFlavor::Windows, &unc_segments);
        let drive_relative = join_raw_paths(PathFlavor::Windows, &drive_relative_segments);
        let rooted_forward = join_raw_paths(PathFlavor::Windows, &rooted_forward_segments);
        let rooted_back = join_raw_paths(PathFlavor::Windows, &rooted_back_segments);

        // THEN
        assert_eq!(drive, "C:\\tmp\\thing");
        assert_eq!(other_drive, "D:\\reset");
        assert_eq!(unc, "\\\\server\\share\\file.txt");
        assert_eq!(drive_relative, "C:relative.txt");
        assert_eq!(rooted_forward, "C:/reset");
        assert_eq!(rooted_back, "C:\\reset");
    }

    #[test]
    fn displays_windows_paths_as_posix() {
        // GIVEN
        let drive_path = "C:\\tmp\\thing";
        let unc_path = "\\\\server\\share\\file.txt";
        let drive_relative_path = "C:relative.txt";

        // WHEN
        let drive = PathFlavor::Windows.display_path(drive_path);
        let unc = PathFlavor::Windows.display_path(unc_path);
        let drive_relative = PathFlavor::Windows.display_path(drive_relative_path);

        // THEN
        assert_eq!(drive, "C:/tmp/thing");
        assert_eq!(unc, "//server/share/file.txt");
        assert_eq!(drive_relative, "C:relative.txt");
    }
}
