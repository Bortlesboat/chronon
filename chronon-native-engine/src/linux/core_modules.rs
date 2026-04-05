//! Module loading for core file native unwinding.
//!
//! This module provides module loading from core file shared libraries,
//! similar to `ModuleManager` but for offline analysis of Linux core files.
//!
//! Creates one framehop module per memory mapping (not per library) with
//! mapping-specific ranges and image-wide bases.

use super::elf_loader;
use super::types::{ElfSectionInfo, ModuleInfo};
use crate::error::{Error, Result};
use crate::FramehopSectionData;
use crate::ModuleImageBase;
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
/// Creates one `ModuleInfo` per memory mapping with image-wide bases.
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
        let layout = elf_loader::ElfImageLayout::new(&section_info);
        let resolved = layout.resolve_mapping(
            lib.file_off_start,
            lib.avma_start,
            lib.avma_end.saturating_sub(lib.avma_start),
        );
        // When resolve_mapping fails (common in core files with partial or
        // unaligned mappings), fall back to a bias-based computation so the
        // mapping is still available for unwinding/symbolization.
        let (image_base, is_executable) = if let Some(resolved) = resolved {
            (Some(resolved.image_base), resolved.is_executable)
        } else if let Some(seg) = chronon_process::elf::find_load_segment_for_file_offset(
            &section_info.load_segments,
            lib.file_off_start,
        ) {
            let bias = chronon_process::elf::compute_vma_bias(
                seg.p_offset,
                seg.p_vaddr,
                lib.file_off_start,
                lib.avma_start,
            );
            let base_svma = seg.p_vaddr.wrapping_sub(seg.p_offset);
            (
                Some(ModuleImageBase::new(
                    base_svma.wrapping_add(bias),
                    base_svma,
                )),
                true, // NT_FILE doesn't provide perms; assume executable
            )
        } else {
            let base_avma = lib.avma_start.wrapping_sub(lib.file_off_start);
            (
                Some(ModuleImageBase::new(base_avma, section_info.base_svma)),
                true,
            )
        };

        self.modules.push(ModuleInfo {
            name,
            path: path.clone(),
            avma_range: lib.avma_start..lib.avma_end,
            image_base,
            file_off_start: lib.file_off_start,
            is_python,
            is_executable,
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
        let layout = elf_loader::ElfImageLayout::new(&section_info);

        for seg in &section_info.load_segments {
            let avma_start = load_bias + seg.p_vaddr;
            let avma_end = avma_start + seg.p_memsz;
            let file_off_start = seg.p_offset;
            let resolved =
                layout.resolve_mapping(file_off_start, avma_start, avma_end - avma_start);
            let image_base = resolved.map(|resolved| resolved.image_base);
            let is_executable =
                resolved.map_or((seg.p_flags & 0x1) != 0, |resolved| resolved.is_executable);

            self.modules.push(ModuleInfo {
                name: name.clone(),
                path: path.clone(),
                avma_range: avma_start..avma_end,
                image_base,
                file_off_start,
                is_python,
                is_executable,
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

    /// Build framehop modules from loaded executable module mappings.
    #[tracing::instrument(
        name = "Build framehop modules (core file)",
        level = "debug",
        skip(self)
    )]
    pub fn build_framehop_modules(&self) -> Vec<framehop::Module<FramehopSectionData>> {
        self.modules
            .iter()
            .filter(|module| module.is_executable)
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
    use crate::linux::test_fixtures::{fake_exec_section_info, fake_underflow_section_info};
    use std::path::PathBuf;

    #[test]
    fn test_core_module_loader_empty() {
        let loader = CoreModuleLoader::from_shared_libs(&[]).unwrap();
        assert!(loader.modules().is_empty());
    }

    #[test]
    fn test_elf_image_layout_marks_underflow_segment_non_executable() {
        let section_info = fake_underflow_section_info();
        let resolved = elf_loader::ElfImageLayout::new(&section_info)
            .resolve_mapping(0x11b000, 0x7f90_3cfe_1000, 0x7000)
            .unwrap();

        assert!(!resolved.is_executable);
        assert_eq!(resolved.image_base.avma, 0x7f90_3cec_7000);
    }

    #[test]
    fn test_build_framehop_modules_skips_non_executable_core_mappings() {
        let loader = CoreModuleLoader {
            modules: vec![
                ModuleInfo {
                    name: "libsodium.so".into(),
                    path: PathBuf::from("/lib/libsodium.so"),
                    avma_range: 0x7f90_3cfe_1000..0x7f90_3cfe_e000,
                    image_base: Some(ModuleImageBase::new(0x7f90_3cec_6000, 0)),
                    file_off_start: 0x11b000,
                    is_python: false,
                    is_executable: false,
                    section_info: Some(fake_underflow_section_info()),
                },
                ModuleInfo {
                    name: "libpython.so".into(),
                    path: PathBuf::from("/lib/libpython.so"),
                    avma_range: 0x1000..0x2000,
                    image_base: Some(ModuleImageBase::new(0x1000, 0)),
                    file_off_start: 0,
                    is_python: true,
                    is_executable: true,
                    section_info: Some(fake_exec_section_info()),
                },
            ],
            elf_cache: HashMap::new(),
        };

        let fh_modules = loader.build_framehop_modules();

        assert_eq!(fh_modules.len(), 1);
        assert_eq!(fh_modules[0].name(), "libpython.so");
    }
}
