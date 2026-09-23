//! Linux symbolization policy and debug-file discovery.

use super::{
    build_native_symbol, ElfSymbolScope, PlatformBackend, ResolvedImage, SymbolizationBackend,
    SymbolizerWrapper, SymbolsRc,
};
use crate::{ModuleImageBase, SourceLocation};
use object::Object;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use wholesym::{LookupAddress, SymbolManagerConfig};

const DEFAULT_DEBUG_DIR: &str = "/usr/lib/debug";

/// Debug roots baked in at build time.
///
/// Setting `CHRONON_DEFAULT_DEBUG_DIRS` while compiling replaces this list.
/// Cargo records the `option_env!` read, so changing it rebuilds this crate.
const BUILD_DEBUG_DIRS: &str = match option_env!("CHRONON_DEFAULT_DEBUG_DIRS") {
    Some(dirs) => dirs,
    None => "/usr/lib/debug",
};

/// Return the first configured set of debug roots.
///
/// Runtime configuration replaces the build-time value. Duplicate roots keep
/// first position.
pub fn debug_directories_from_environment() -> Vec<PathBuf> {
    let dirs = std::env::var_os("CHRONON_DEBUG_DIRS")
        .filter(|dirs| !dirs.is_empty())
        .unwrap_or_else(|| BUILD_DEBUG_DIRS.into());

    let dirs: Vec<PathBuf> = std::env::split_paths(&dirs)
        .filter(|path| !path.as_os_str().is_empty())
        .collect();
    let mut unique = Vec::with_capacity(dirs.len());
    for dir in dirs {
        if !unique.contains(&dir) {
            unique.push(dir);
        }
    }

    if !unique.is_empty() {
        tracing::trace!(name: "Local debug dirs", target: "chronon_native_engine::symbols", "Using {} local debug directories", unique.len());
    }
    unique
}

/// Finds a matching `.build-id/<xx>/<rest>.debug` file.
pub(super) fn find_linux_debug_file_for_build_id(
    build_id: &[u8],
    search_dirs: &[PathBuf],
) -> Option<PathBuf> {
    let encoded = wholesym::ElfBuildId::from_bytes(build_id).to_string();
    let expected_relative_path = build_id_relative_path(&encoded, "debug")?;

    tracing::trace!(name: "Debug file search", target: "chronon_native_engine::symbols",
        "Looking up build-id {} in {} local directories",
        encoded,
        search_dirs.len()
    );

    for base_dir in search_dirs {
        let path = base_dir.join(&expected_relative_path);
        tracing::trace!(name: "Local debug path", target: "chronon_native_engine::symbols", "Trying local debug path: {}", path.display());

        if read_linux_build_id(&path).as_deref() == Some(build_id) {
            tracing::trace!(name: "Local debug found", target: "chronon_native_engine::symbols", "Found local debug file: {}", path.display());
            return Some(path);
        }
    }
    tracing::trace!(name: "Local debug not found", target: "chronon_native_engine::symbols", "No local debug file found for build-id {}", encoded);
    None
}

pub(super) fn build_id_relative_path(build_id: &str, extension: &str) -> Option<PathBuf> {
    if build_id.len() <= 2 {
        return None;
    }
    let (dir_part, file_part) = build_id.split_at(2);
    Some(
        PathBuf::from(".build-id")
            .join(dir_part)
            .join(format!("{file_part}.{extension}")),
    )
}

/// Select the debuginfod cache root from Chronon, XDG, or home settings.
///
/// If none is usable, the temporary path is suffixed with the owner of
/// `/proc/self`, or with the process ID if that lookup fails.
pub fn debuginfod_cache_directory() -> PathBuf {
    // Prefer the Chronon override, then absolute XDG and home locations. The
    // fallback suffix separates temporary caches owned by different users.
    if let Some(path) =
        std::env::var_os("CHRONON_DEBUGINFOD_CACHE_DIR").filter(|path| !path.is_empty())
    {
        return PathBuf::from(path);
    }
    if let Some(path) =
        std::env::var_os("XDG_CACHE_HOME").filter(|path| Path::new(path).is_absolute())
    {
        return PathBuf::from(path).join("chronon").join("debuginfod");
    }
    if let Some(path) = std::env::var_os("HOME").filter(|path| Path::new(path).is_absolute()) {
        return PathBuf::from(path)
            .join(".cache")
            .join("chronon")
            .join("debuginfod");
    }
    use std::os::unix::fs::MetadataExt;
    let owner = std::fs::metadata("/proc/self")
        .map(|metadata| metadata.uid())
        .unwrap_or_else(|_| std::process::id());
    std::env::temp_dir().join(format!("chronon-debuginfod-{owner}"))
}

pub(super) fn build_symbol_manager_config(debug_dirs: &[PathBuf]) -> SymbolManagerConfig {
    let mut config = SymbolManagerConfig::new();

    for dir in debug_dirs {
        config = config.extra_symbol_directory(dir.clone());
    }
    if std::env::var_os("DEBUGINFOD_URLS").is_some() {
        let cache_dir = debuginfod_cache_directory();
        config = config
            .use_debuginfod(true)
            .debuginfod_cache_dir_if_not_installed(cache_dir);
    }

    config
}

fn with_elf_object<T>(path: &Path, read: impl FnOnce(&object::File<'_>) -> Option<T>) -> Option<T> {
    let file = std::fs::File::open(path).ok()?;
    // SAFETY: the object is parsed and used only while the read-only map is
    // alive. The caller treats the file as immutable for this operation.
    let mmap = unsafe { memmap2::MmapOptions::new().map(&file) }.ok()?;
    let object = object::File::parse(&mmap[..]).ok()?;
    read(&object)
}

pub(super) fn paths_refer_to_same_file(left: &Path, right: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;

    let Ok(left) = std::fs::metadata(left) else {
        return false;
    };
    let Ok(right) = std::fs::metadata(right) else {
        return false;
    };
    left.dev() == right.dev() && left.ino() == right.ino()
}

pub(super) fn find_linux_debug_file(path: &Path, debug_dirs: &[PathBuf]) -> Option<PathBuf> {
    let build_id = read_linux_build_id(path)?;
    find_linux_debug_file_for_build_id(&build_id, debug_dirs)
}

pub(super) fn read_linux_build_id(path: &Path) -> Option<Rc<[u8]>> {
    with_elf_object(path, |object| {
        object.build_id().ok().flatten().map(Rc::from)
    })
}

pub(super) struct GnuDebugLinkFile {
    pub(super) path: PathBuf,
    pub(super) has_build_id: bool,
}

pub(super) fn gnu_debuglink_file(path: &Path, image_path: &Path) -> Option<GnuDebugLinkFile> {
    use std::os::unix::ffi::OsStrExt;

    let (name, expected_crc) = with_elf_object(image_path, |object| {
        object
            .gnu_debuglink()
            .ok()
            .flatten()
            .map(|(name, crc)| (name.to_vec(), crc))
    })?;
    let name = std::ffi::OsStr::from_bytes(&name);
    if Path::new(name).file_name() != Some(name) {
        return None;
    }
    let parent = path.parent()?;
    let system = parent
        .strip_prefix("/")
        .ok()
        .map(|parent| Path::new(DEFAULT_DEBUG_DIR).join(parent).join(name));
    [parent.join(name), parent.join(".debug").join(name)]
        .into_iter()
        .chain(system)
        .find_map(|candidate| {
            let file = std::fs::File::open(&candidate).ok()?;
            // SAFETY: CRC and object metadata are read before the map drops.
            // This operation assumes the candidate is not modified meanwhile.
            let mmap = unsafe { memmap2::MmapOptions::new().map(&file) }.ok()?;
            if crc32fast::hash(&mmap) != expected_crc {
                return None;
            }
            let has_build_id = object::File::parse(&mmap[..])
                .ok()
                .and_then(|object| object.build_id().ok().flatten())
                .is_some();
            Some(GnuDebugLinkFile {
                path: candidate,
                has_build_id,
            })
        })
}

/// AVMA of a module's ELF header. The header lives at file offset 0,
/// covered by the first PT_LOAD whose `p_vaddr` equals `image_base.svma`,
/// so the runtime address of that SVMA (`image_base.avma`) IS the header
/// AVMA. Holds for both PIE (`svma == 0`) and non-PIE (`svma == p_vaddr`).
pub(super) fn recovery_header_avma(image_base: ModuleImageBase) -> u64 {
    image_base.avma
}

impl SymbolizationBackend for PlatformBackend {
    const EXECUTABLE_ONLY: bool = true;
    const CACHE_MISSING_IMAGE_BASE: bool = false;

    fn resolve(symbolizer: &mut SymbolizerWrapper, image: &ResolvedImage) -> SymbolsRc {
        let mode = symbolizer.symbolization_mode;
        if let Some(scope) = ElfSymbolScope::for_direct_mode(mode) {
            return symbolizer
                .lookup_function_symbol(image, scope)
                .map(|name| {
                    build_native_symbol(
                        name,
                        SourceLocation::default(),
                        &image.module_name,
                        image.module_offset,
                        image.is_python_runtime,
                    )
                    .into()
                })
                .unwrap_or_default();
        }

        // Full mode prefers GSYM, then Wholesym or recovered memory symbols.
        // A final function-table lookup still names frames without line data.
        if let Some(symbols) = symbolizer.symbolize_with_gsym(image) {
            if !symbols.is_empty() {
                return symbols;
            }
        }

        symbolizer.ensure_memory_symbol_map(image);
        let mut symbols = symbolizer
            .symbolize_with_wholesym(image, LookupAddress::Svma(image.svma))
            .unwrap_or_default();

        if symbols.is_empty() {
            if let Some(name) = symbolizer.lookup_function_symbol(image, ElfSymbolScope::All) {
                symbols.push(build_native_symbol(
                    name,
                    SourceLocation::default(),
                    &image.module_name,
                    image.module_offset,
                    image.is_python_runtime,
                ));
            }
        }
        symbols.into()
    }
}
