//! Linux debug-file discovery and symbol-manager configuration.

use super::{
    build_native_symbol, ElfSymbolScope, PlatformBackend, ResolvedImage, SymbolizationBackend,
    SymbolizerWrapper,
};
use crate::{ModuleImageBase, NativeSymbol, SourceLocation};
use object::Object;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use wholesym::{LookupAddress, SymbolManagerConfig};

/// Standard system debug directory on Linux.
#[cfg(target_os = "linux")]
const DEFAULT_DEBUG_DIR: &str = "/usr/lib/debug";

/// Parse debug directories from environment.
/// Priority: `CHRONON_DEBUG_DIRS` (runtime) > `CHRONON_DEFAULT_DEBUG_DIRS` (build-time) > /usr/lib/debug
#[cfg(target_os = "linux")]
pub(super) fn parse_debug_dirs() -> Vec<PathBuf> {
    let dirs = std::env::var_os("CHRONON_DEBUG_DIRS")
        .or_else(|| option_env!("CHRONON_DEFAULT_DEBUG_DIRS").map(std::ffi::OsString::from));

    let dirs: Vec<PathBuf> = match dirs {
        Some(paths) if !paths.is_empty() => std::env::split_paths(&paths)
            .filter(|path| !path.as_os_str().is_empty())
            .collect(),
        _ => vec![PathBuf::from(DEFAULT_DEBUG_DIR)],
    };

    if !dirs.is_empty() {
        tracing::trace!(name: "Local debug dirs", target: "chronon_native_engine::symbols", "Using {} local debug directories", dirs.len());
    }
    dirs
}

/// Look up a debug file in local .build-id directories.
///
/// Returns a concrete debug file path if one of the configured roots contains
/// a `.build-id/<xx>/<rest>.debug` entry for the build ID.
#[cfg(target_os = "linux")]
pub(super) fn find_linux_debug_file_for_build_id(
    build_id: &[u8],
    search_dirs: &[PathBuf],
) -> Option<PathBuf> {
    let encoded = wholesym::ElfBuildId::from_bytes(build_id).to_string();
    let expected_relative_path = standard_build_id_debug_path(&encoded)?;

    tracing::trace!(name: "Debug file search", target: "chronon_native_engine::symbols",
        "Looking up build-id {} in {} local directories",
        encoded,
        search_dirs.len()
    );

    for base_dir in search_dirs {
        let path = base_dir.join(
            expected_relative_path
                .strip_prefix(DEFAULT_DEBUG_DIR)
                .unwrap_or(&expected_relative_path),
        );
        tracing::trace!(name: "Local debug path", target: "chronon_native_engine::symbols", "Trying local debug path: {}", path.display());

        if read_linux_build_id(&path).as_deref() == Some(build_id) {
            tracing::trace!(name: "Local debug found", target: "chronon_native_engine::symbols", "Found local debug file: {}", path.display());
            return Some(path);
        }
    }
    tracing::trace!(name: "Local debug not found", target: "chronon_native_engine::symbols", "No local debug file found for build-id {}", encoded);
    None
}

#[cfg(target_os = "linux")]
fn standard_build_id_debug_path(build_id: &str) -> Option<PathBuf> {
    if build_id.len() <= 2 {
        return None;
    }
    let (dir_part, file_part) = build_id.split_at(2);
    Some(
        PathBuf::from(DEFAULT_DEBUG_DIR)
            .join(".build-id")
            .join(dir_part)
            .join(format!("{file_part}.debug")),
    )
}

#[cfg(target_os = "linux")]
fn default_debuginfod_cache_dir() -> PathBuf {
    if let Some(path) = std::env::var_os("CHRONON_DEBUGINFOD_CACHE_DIR") {
        return PathBuf::from(path);
    }
    if let Some(path) = std::env::var_os("XDG_CACHE_HOME") {
        return PathBuf::from(path).join("chronon").join("debuginfod");
    }
    if let Some(path) = std::env::var_os("HOME") {
        return PathBuf::from(path)
            .join(".cache")
            .join("chronon")
            .join("debuginfod");
    }
    std::env::temp_dir().join("chronon-debuginfod")
}

pub(super) fn build_symbol_manager_config(debug_dirs: &[PathBuf]) -> SymbolManagerConfig {
    let mut config = SymbolManagerConfig::new();

    for dir in debug_dirs {
        config = config.extra_symbol_directory(dir.clone());
    }
    if std::env::var_os("DEBUGINFOD_URLS").is_some() {
        let cache_dir = default_debuginfod_cache_dir();
        config = config
            .use_debuginfod(true)
            .debuginfod_cache_dir_if_not_installed(cache_dir);
    }

    config
}

#[cfg(target_os = "linux")]
fn with_elf_object<T>(path: &Path, read: impl FnOnce(&object::File<'_>) -> Option<T>) -> Option<T> {
    let file = std::fs::File::open(path).ok()?;
    let mmap = unsafe { memmap2::MmapOptions::new().map(&file) }.ok()?;
    let object = object::File::parse(&mmap[..]).ok()?;
    read(&object)
}

#[cfg(target_os = "linux")]
pub(super) fn find_linux_debug_file(path: &Path, debug_dirs: &[PathBuf]) -> Option<PathBuf> {
    let build_id = read_linux_build_id(path)?;
    find_linux_debug_file_for_build_id(&build_id, debug_dirs)
}

#[cfg(target_os = "linux")]
pub(super) fn read_linux_build_id(path: &Path) -> Option<Rc<[u8]>> {
    with_elf_object(path, |object| {
        object.build_id().ok().flatten().map(Rc::from)
    })
}

#[cfg(target_os = "linux")]
pub(super) struct GnuDebugLinkFile {
    pub(super) path: PathBuf,
    pub(super) has_build_id: bool,
}

#[cfg(target_os = "linux")]
pub(super) fn gnu_debuglink_file(path: &Path) -> Option<GnuDebugLinkFile> {
    use std::os::unix::ffi::OsStrExt;

    let (name, expected_crc) = with_elf_object(path, |object| {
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
#[cfg(target_os = "linux")]
pub(super) fn recovery_header_avma(image_base: ModuleImageBase) -> u64 {
    image_base.avma
}

#[cfg(target_os = "linux")]
impl SymbolizationBackend for PlatformBackend {
    const EXECUTABLE_ONLY: bool = true;
    const CACHE_MISSING_IMAGE_BASE: bool = false;

    fn resolve(symbolizer: &mut SymbolizerWrapper, image: &ResolvedImage) -> Vec<NativeSymbol> {
        let mode = symbolizer.symbolization_mode;
        if let Some(scope) = ElfSymbolScope::for_direct_mode(mode) {
            return symbolizer
                .lookup_function_symbol(image, scope)
                .map(|name| {
                    vec![build_native_symbol(
                        name,
                        SourceLocation::default(),
                        &image.module_name,
                        image.module_offset,
                        image.is_python_runtime,
                    )]
                })
                .unwrap_or_default();
        }

        symbolizer.ensure_memory_symbol_map(&image.path, image.image_base, image.backing);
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
        symbols
    }
}
