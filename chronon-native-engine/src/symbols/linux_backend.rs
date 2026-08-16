//! Linux debug-file discovery and symbol-manager configuration.

use super::{
    build_native_symbol, PlatformBackend, ResolvedImage, SymbolizationBackend, SymbolizerWrapper,
};
use crate::{ModuleImageBase, NativeSymbol, SourceLocation};
use std::path::{Path, PathBuf};
use tokio::runtime::Runtime as TokioRuntime;
use wholesym::{CodeId, LookupAddress, SymbolManager, SymbolManagerConfig};

/// Standard system debug directory on Linux.
#[cfg(target_os = "linux")]
const DEFAULT_DEBUG_DIR: &str = "/usr/lib/debug";

/// Parse debug directories from environment.
/// Priority: `CHRONON_DEBUG_DIRS` (runtime) > `CHRONON_DEFAULT_DEBUG_DIRS` (build-time) > /usr/lib/debug
#[cfg(target_os = "linux")]
pub(super) fn parse_debug_dirs() -> Vec<PathBuf> {
    let dirs_str = std::env::var("CHRONON_DEBUG_DIRS")
        .ok()
        .or_else(|| option_env!("CHRONON_DEFAULT_DEBUG_DIRS").map(String::from));

    let dirs: Vec<PathBuf> = match dirs_str {
        Some(s) if !s.is_empty() => s
            .split(':')
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .collect(),
        _ => {
            // Use default system debug directory
            let default_dir = PathBuf::from(DEFAULT_DEBUG_DIR);
            if default_dir.exists() {
                vec![default_dir]
            } else {
                Vec::new()
            }
        }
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
pub(super) fn lookup_local_debug_file(build_id: &str, search_dirs: &[PathBuf]) -> Option<PathBuf> {
    let expected_relative_path = standard_build_id_debug_path(build_id)?;

    tracing::trace!(name: "Debug file search", target: "chronon_native_engine::symbols",
        "Looking up build-id {} in {} local directories",
        build_id,
        search_dirs.len()
    );

    for base_dir in search_dirs {
        let path = base_dir.join(
            expected_relative_path
                .strip_prefix(DEFAULT_DEBUG_DIR)
                .unwrap_or(&expected_relative_path),
        );
        tracing::trace!(name: "Local debug path", target: "chronon_native_engine::symbols", "Trying local debug path: {}", path.display());

        match std::fs::metadata(&path) {
            Ok(meta) if meta.is_file() && meta.len() > 0 => {
                tracing::trace!(name: "Local debug found", target: "chronon_native_engine::symbols", "Found local debug file: {}", path.display());
                return Some(path);
            }
            Ok(meta) if meta.len() == 0 => {
                tracing::trace!(name: "Local debug empty", target: "chronon_native_engine::symbols",
                    "Skipping empty debug file: {} (likely stale cache entry)",
                    path.display()
                );
            }
            _ => {}
        }
    }
    tracing::trace!(name: "Local debug not found", target: "chronon_native_engine::symbols", "No local debug file found for build-id {}", build_id);
    None
}

#[cfg(target_os = "linux")]
pub(super) fn standard_build_id_debug_path(build_id: &str) -> Option<PathBuf> {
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

pub(super) fn build_symbol_manager_config(
    debug_dirs: &[PathBuf],
    redirect_paths: &[(PathBuf, PathBuf)],
) -> SymbolManagerConfig {
    let mut config = SymbolManagerConfig::new();

    for (source, dest) in redirect_paths {
        config = config.redirect_path_for_testing(source.clone(), dest.clone());
    }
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
pub(super) fn discover_linux_debug_file_redirect(
    runtime: &TokioRuntime,
    path: &Path,
    debug_dirs: &[PathBuf],
) -> Option<(PathBuf, PathBuf)> {
    if debug_dirs.is_empty() {
        return None;
    }

    let library_info = match runtime
        .block_on(SymbolManager::library_info_for_binary_at_path(path, None))
    {
        Ok(info) => info,
        Err(err) => {
            tracing::trace!(name: "wholesym library info failed", target: "chronon_native_engine::symbols",
                module = %path.display(),
                error = %err,
                "Skipping custom debug-dir redirect discovery"
            );
            return None;
        }
    };

    let build_id = linux_build_id_string(&library_info)?;
    let standard_path = standard_build_id_debug_path(&build_id)?;
    let actual_path = lookup_local_debug_file(&build_id, debug_dirs)?;
    (actual_path != standard_path).then_some((standard_path, actual_path))
}

#[cfg(target_os = "linux")]
fn linux_build_id_string(info: &wholesym::LibraryInfo) -> Option<String> {
    match &info.code_id {
        Some(CodeId::ElfBuildId(build_id)) => Some(build_id.to_string()),
        _ => None,
    }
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
        symbolizer.ensure_memory_symbol_map(&image.path, image.image_base);
        let mut symbols = symbolizer
            .symbolize_with_wholesym(
                &image.path,
                LookupAddress::Svma(image.svma),
                image.module_offset,
                &image.module_name,
                image.is_python_runtime,
            )
            .unwrap_or_default();

        if symbols.is_empty() {
            if let Some(name) =
                symbolizer.lookup_mem_dynsym(&image.path, image.image_base, image.svma)
            {
                symbols.push(build_native_symbol(
                    name.to_string(),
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
