//! Module loading for core file native unwinding.
//!
//! This module provides module loading from core file shared libraries,
//! similar to `ModuleManager` but for offline analysis of core dumps.
//!
//! Creates one framehop module per memory mapping (not per library) with
//! per-mapping bases computed from ELF PT_LOAD segments. This ensures
//! framehop's invariant `AVMA - base_avma == SVMA - base_svma` holds
//! for each mapping, even when PT_LOAD biases differ across segments.

use super::elf_loader;
use super::modules::{ElfSectionInfo, ModuleInfo};
use crate::error::{Error, Result};
use crate::FramehopSectionData;
use crate::{is_python_module, path_to_name, ModuleSource};
use chronon_process::process::corefile::SharedLibrary;

use goblin::elf::Elf;
use memmap2::Mmap;
use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};

/// Module loader for core file analysis.
///
/// Unlike `ModuleManager` which reads from /proc/[pid]/maps,
/// `CoreModuleLoader` works with the `SharedLibrary` list from `CoreFileProcess`.
///
/// Creates one `ModuleInfo` per memory mapping with per-mapping bases.
pub struct CoreModuleLoader {
    /// Loaded modules with DWARF info (one per mapping)
    modules: Vec<ModuleInfo>,

    /// Cached ELF sections by path
    elf_cache: HashMap<PathBuf, ElfSectionInfo>,
}

impl CoreModuleLoader {
    /// Create a module loader from core file's shared library list.
    ///
    /// Handles two kinds of `SharedLibrary` entries:
    /// - **Per-mapping entries** (from NT_FILE): `is_rendezvous == false`, used directly
    /// - **Per-library entries** (from rendezvous): `is_rendezvous == true`, expanded
    ///   into per-segment mappings from ELF PT_LOAD segments
    ///
    /// # Errors
    /// This function always succeeds but returns `Result` for API consistency.
    /// Individual module loading failures are logged and skipped.
    #[tracing::instrument(name = "Load modules from core file", level = "debug", skip(libs), fields(lib_count = libs.len()))]
    pub fn from_shared_libs(libs: &[SharedLibrary]) -> Result<Self> {
        let mut loader = Self {
            modules: Vec::with_capacity(libs.len()),
            elf_cache: HashMap::with_capacity(libs.len()),
        };

        loader.load_all_modules(libs);

        tracing::debug!(
            name: "Core modules summary",
            "CoreModuleLoader: Loaded {} modules from {} shared library entries",
            loader.modules.len(),
            libs.len()
        );

        Ok(loader)
    }

    /// Load all modules from shared library entries.
    fn load_all_modules(&mut self, libs: &[SharedLibrary]) {
        for lib in libs {
            let result = if !lib.is_rendezvous {
                // Per-mapping entry (from NT_FILE): use directly
                self.load_mapping_module(lib)
            } else {
                // Per-library entry (from rendezvous): expand to per-segment
                self.load_library_modules(lib)
            };
            if let Err(e) = result {
                tracing::debug!(
                    name: "Core module load failed",
                    "CoreModuleLoader: Failed to load {}: {}",
                    lib.path.display(),
                    e
                );
            }
        }
    }

    /// Load a single per-mapping module (from NT_FILE entry).
    ///
    /// The SharedLibrary already has avma_start, avma_end, and file_off_start.
    /// We just need to find the matching PT_LOAD segment and compute bases.
    fn load_mapping_module(&mut self, lib: &SharedLibrary) -> Result<()> {
        let path = &lib.path;
        let section_info = self.load_or_get_elf_sections(path)?;
        let name = path_to_name(path);
        let is_python = is_python_module(&name);

        // Compute per-mapping bases from the matched PT_LOAD segment
        let base_avma = lib.avma_start - lib.file_off_start;
        let base_svma = chronon_process::elf::find_load_segment_for_file_offset(
            &section_info.load_segments,
            lib.file_off_start,
        )
        .map(|seg| seg.p_vaddr - seg.p_offset)
        .unwrap_or(section_info.base_svma);

        self.modules.push(ModuleInfo {
            name,
            path: path.clone(),
            avma_range: lib.avma_start..lib.avma_end,
            base_avma,
            base_svma,
            file_off_start: lib.file_off_start,
            is_python,
            is_executable: true, // NT_FILE doesn't provide perms; assume executable
            section_info: Some(section_info),
        });

        Ok(())
    }

    /// Load per-segment modules from a per-library entry (from rendezvous).
    ///
    /// Expands a single library entry into one ModuleInfo per PT_LOAD segment.
    fn load_library_modules(&mut self, lib: &SharedLibrary) -> Result<()> {
        let path = &lib.path;
        let section_info = self.load_or_get_elf_sections(path)?;
        let name = path_to_name(path);
        let is_python = is_python_module(&name);
        let load_bias = lib.avma_start; // rendezvous base_addr is the load bias

        for seg in &section_info.load_segments {
            let avma_start = load_bias + seg.p_vaddr;
            let avma_end = avma_start + seg.p_memsz;
            let file_off_start = seg.p_offset;
            let base_avma = avma_start - file_off_start;
            let base_svma = seg.p_vaddr - seg.p_offset;

            self.modules.push(ModuleInfo {
                name: name.clone(),
                path: path.clone(),
                avma_range: avma_start..avma_end,
                base_avma,
                base_svma,
                file_off_start,
                is_python,
                is_executable: (seg.p_flags & 0x1) != 0, // PF_X
                section_info: Some(section_info.clone()),
            });
        }

        Ok(())
    }

    /// Load or retrieve cached ELF sections for a file.
    fn load_or_get_elf_sections(&mut self, path: &Path) -> Result<ElfSectionInfo> {
        if let Some(cached) = self.elf_cache.get(path) {
            return Ok(cached.clone());
        }

        let file = File::open(path)?;
        let mmap = unsafe { Mmap::map(&file) }?;
        let elf = Elf::parse(&mmap).map_err(|e| {
            Error::RuntimeError(format!("Failed to parse ELF {}: {}", path.display(), e))
        })?;

        let section_info = elf_loader::extract_elf_sections(&elf, &mmap);
        self.elf_cache
            .insert(path.to_path_buf(), section_info.clone());
        Ok(section_info)
    }

    /// Build framehop modules from loaded module information.
    #[tracing::instrument(
        name = "Build framehop modules (core file)",
        level = "debug",
        skip(self)
    )]
    pub fn build_framehop_modules(&self) -> Vec<framehop::Module<FramehopSectionData>> {
        self.modules
            .iter()
            .filter_map(elf_loader::module_to_framehop)
            .collect()
    }
}

/// Implement `ModuleSource` trait for generic module lookup.
///
/// This allows `CoreModuleLoader` to be used with generic functions that work
/// with any module source (live processes or core files).
impl ModuleSource for CoreModuleLoader {
    type Module = ModuleInfo;

    fn modules(&self) -> &[ModuleInfo] {
        &self.modules
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_core_module_loader_empty() {
        let loader = CoreModuleLoader::from_shared_libs(&[]).unwrap();
        assert!(loader.modules().is_empty());
    }
}
