//! Module loading for core file native unwinding.
//!
//! This module provides module loading from core file shared libraries,
//! similar to `ModuleManager` but for offline analysis of Linux core files.
//!
//! Creates one framehop module per memory mapping (not per library) with
//! mapping-specific ranges and image-wide bases.

use super::elf_loader;
use super::types::{ElfSectionInfo, MappingBacking, ModuleInfo};
use crate::error::Result;
use crate::module_traits::SortedModules;
use crate::FramehopSectionData;
use crate::ModuleImageBase;
use crate::{path_to_name, JitSymbol, ModuleSource, NativeUnwinderCore};
use chronon_process::is_python_module;
use chronon_process::process::corefile::{CoreFileProcess, SharedLibrary};

use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Module loader for core file analysis.
///
/// Unlike `ModuleManager` which reads from `/proc/<pid>/maps`,
/// `CoreModuleLoader` works with the `SharedLibrary` list from `CoreFileProcess`.
///
/// Creates one `ModuleInfo` per memory mapping with image-wide bases.
pub struct CoreModuleLoader {
    /// Loaded modules with DWARF info (one per mapping)
    modules: SortedModules<ModuleInfo>,
}

impl CoreModuleLoader {
    /// Install the core's saved JIT unwind data and return its generated symbols.
    ///
    /// The registry is read once. Installed modules own their captured metadata.
    pub fn load_jit_modules(
        &self,
        process: &CoreFileProcess,
        core: &mut NativeUnwinderCore,
    ) -> Vec<JitSymbol> {
        #[cfg(target_pointer_width = "64")]
        {
            use super::jit::{CoreJitMemory, JitDebugReader};

            let mut reader = JitDebugReader::with_memory(CoreJitMemory(process));
            reader.registry.initialize(0, &self.modules);
            reader.apply_updates(core).unwrap_or_default()
        }
        #[cfg(not(target_pointer_width = "64"))]
        {
            let _ = (process, core);
            Vec::new()
        }
    }

    /// Create a module loader from core file's shared library list.
    ///
    /// Handles two kinds of `SharedLibrary` entries:
    /// - `Mapping` entries (from NT_FILE), used directly
    /// - `Rendezvous` entries (from link_map), expanded
    ///   into per-segment mappings from ELF PT_LOAD segments
    ///
    /// # Errors
    /// Returns an error if the loaded module address ranges are invalid or
    /// overlap. Individual module loading failures are logged and skipped.
    pub fn from_shared_libs(libs: &[SharedLibrary]) -> Result<Self> {
        let mut elf_cache = HashMap::with_capacity(libs.len());
        let mut modules = Vec::with_capacity(libs.len());

        Self::load_all_modules(libs, &mut modules, &mut elf_cache);
        let module_count = modules.len();
        let modules = SortedModules::new(modules)?;

        tracing::debug!(
            name: "Core modules summary",
            "CoreModuleLoader: Loaded {} modules from {} shared library entries",
            module_count,
            libs.len()
        );

        Ok(Self { modules })
    }

    /// Load all modules from shared library entries.
    fn load_all_modules(
        libs: &[SharedLibrary],
        modules: &mut Vec<ModuleInfo>,
        elf_cache: &mut HashMap<PathBuf, Arc<ElfSectionInfo>>,
    ) {
        for lib in libs {
            let result = match lib {
                SharedLibrary::Mapping {
                    path,
                    avma_range,
                    file_offset,
                    page_size,
                } => Self::load_mapping_module(
                    path,
                    avma_range,
                    *file_offset,
                    *page_size,
                    modules,
                    elf_cache,
                ),
                SharedLibrary::Rendezvous {
                    path, load_bias, ..
                } => Self::load_library_modules(path, *load_bias, modules, elf_cache),
            };
            if let Err(e) = result {
                tracing::debug!(
                    name: "Core module load failed",
                    "CoreModuleLoader: Failed to load {}: {}",
                    lib.path().display(),
                    e
                );
            }
        }
    }

    fn load_mapping_module(
        path: &Path,
        avma_range: &Range<u64>,
        file_offset: u64,
        page_size: u64,
        modules: &mut Vec<ModuleInfo>,
        elf_cache: &mut HashMap<PathBuf, Arc<ElfSectionInfo>>,
    ) -> Result<()> {
        let section_info = Self::load_or_get_elf_sections(path, elf_cache)?;
        let name = path_to_name(path);
        let is_python = is_python_module(&name);
        let layout = elf_loader::ElfImageLayout::new(&section_info);
        // NT_FILE uses the dumped process's page size. Host page size can be
        // different when a core is inspected on another machine.
        let resolved = layout.resolve_mapping_with_page_size(
            file_offset,
            avma_range.start,
            avma_range.end.saturating_sub(avma_range.start),
            page_size,
        );
        let (image_base, is_executable) = if let Some(resolved) = resolved {
            (Some(resolved.image_base), resolved.is_executable)
        } else if section_info.load_segments.is_empty() {
            // Without PT_LOAD metadata, the mapping offset is the only available
            // basis for the load bias. Existing but ambiguous metadata is rejected.
            let base_avma = avma_range.start.wrapping_sub(file_offset);
            (
                Some(ModuleImageBase::new(base_avma, section_info.base_svma)),
                true,
            )
        } else {
            (None, true)
        };

        modules.push(ModuleInfo {
            name,
            path: path.to_path_buf(),
            avma_range: avma_range.clone(),
            image_base,
            file_off_start: file_offset,
            is_python,
            is_executable,
            backing: MappingBacking::Linked,
            file_identity: None,
            section_info: Some(section_info),
        });

        Ok(())
    }

    /// Load per-segment modules from a per-library entry (from rendezvous).
    ///
    /// Expands a single library entry into one ModuleInfo per PT_LOAD segment.
    fn load_library_modules(
        path: &Path,
        load_bias: u64,
        modules: &mut Vec<ModuleInfo>,
        elf_cache: &mut HashMap<PathBuf, Arc<ElfSectionInfo>>,
    ) -> Result<()> {
        let section_info = Self::load_or_get_elf_sections(path, elf_cache)?;
        let name = path_to_name(path);
        let is_python = is_python_module(&name);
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

            modules.push(ModuleInfo {
                name: name.clone(),
                path: path.to_path_buf(),
                avma_range: avma_start..avma_end,
                image_base,
                file_off_start,
                is_python,
                is_executable,
                backing: MappingBacking::Linked,
                file_identity: None,
                section_info: Some(Arc::clone(&section_info)),
            });
        }

        Ok(())
    }

    /// Load or retrieve cached ELF sections for a file.
    fn load_or_get_elf_sections(
        path: &Path,
        elf_cache: &mut HashMap<PathBuf, Arc<ElfSectionInfo>>,
    ) -> Result<Arc<ElfSectionInfo>> {
        if let Some(cached) = elf_cache.get(path) {
            return Ok(Arc::clone(cached));
        }

        let section_info = Arc::new(elf_loader::load_elf_sections_from_path(path)?);
        elf_cache.insert(path.to_path_buf(), Arc::clone(&section_info));
        Ok(section_info)
    }

    /// Build framehop modules from loaded executable module mappings.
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

    fn find_module(&self, addr: u64) -> Option<&Self::Module> {
        self.modules.find(addr)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::linux::test_fixtures::{fake_exec_section_info, fake_underflow_section_info};
    use chronon_process::elf::LoadSegment;
    use std::path::PathBuf;

    fn shared_page_section_info() -> Arc<ElfSectionInfo> {
        Arc::new(ElfSectionInfo {
            base_svma: 0,
            text_svma: None,
            text_file_range: None,
            eh_frame_svma: None,
            eh_frame: None,
            eh_frame_hdr_svma: None,
            eh_frame_hdr: None,
            got_svma: None,
            load_segments: vec![
                LoadSegment {
                    p_offset: 0x0,
                    p_filesz: 0x13c04,
                    p_memsz: 0x13c04,
                    p_vaddr: 0x0,
                    p_flags: 0x4,
                },
                LoadSegment {
                    p_offset: 0x13c10,
                    p_filesz: 0x400b0,
                    p_memsz: 0x400b0,
                    p_vaddr: 0x14c10,
                    p_flags: 0x5,
                },
            ]
            .into_boxed_slice(),
        })
    }

    #[test]
    fn test_core_module_loader_empty() {
        let loader = CoreModuleLoader::from_shared_libs(&[]).unwrap();
        assert!(loader.modules().is_empty());
    }

    #[test]
    fn test_core_module_loader_rejects_invalid_module_range() {
        let start = 0x4000;
        let end = 0x2000;
        let lib = SharedLibrary::Mapping {
            path: std::env::current_exe().unwrap(),
            avma_range: start..end,
            file_offset: 0,
            page_size: 0x1000,
        };

        let error = match CoreModuleLoader::from_shared_libs(&[lib]) {
            Ok(_) => panic!("invalid module range must be rejected"),
            Err(error) => error,
        };

        assert!(matches!(
            error,
            crate::Error::InvalidModuleRange {
                start: 0x4000,
                end: 0x2000
            }
        ));
    }

    #[test]
    fn test_core_module_loader_rejects_overlapping_module_ranges() {
        let path = std::env::current_exe().unwrap();
        let libs = [
            SharedLibrary::Mapping {
                path: path.clone(),
                avma_range: 0x2000..0x4000,
                file_offset: 0,
                page_size: 0x1000,
            },
            SharedLibrary::Mapping {
                path,
                avma_range: 0x3000..0x5000,
                file_offset: 0,
                page_size: 0x1000,
            },
        ];

        let error = match CoreModuleLoader::from_shared_libs(&libs) {
            Ok(_) => panic!("overlapping module ranges must be rejected"),
            Err(error) => error,
        };

        assert!(matches!(
            error,
            crate::Error::OverlappingModuleRange {
                previous_end: 0x4000,
                start: 0x3000
            }
        ));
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
    fn test_load_mapping_module_does_not_guess_shared_page_overlap() {
        let path = PathBuf::from("/tmp/libshared-page.so");
        let section_info = shared_page_section_info();
        let mut elf_cache = HashMap::from([(path.clone(), Arc::clone(&section_info))]);
        let lib = SharedLibrary::Mapping {
            path,
            avma_range: 0x5555_5556_8000..0x5555_5556_9000,
            file_offset: 0x13000,
            page_size: 0x1000,
        };
        let mut modules = Vec::new();

        CoreModuleLoader::load_all_modules(&[lib], &mut modules, &mut elf_cache);

        assert_eq!(modules.len(), 1);
        assert_eq!(modules[0].image_base, None);
    }

    #[test]
    fn test_rendezvous_expands_load_segments_from_load_bias() {
        let path = PathBuf::from("/tmp/libshared-page.so");
        let section_info = shared_page_section_info();
        let mut elf_cache = HashMap::from([(path.clone(), section_info)]);
        let library = SharedLibrary::Rendezvous {
            path,
            load_bias: 0x4000,
            avma_end: None,
        };
        let mut modules = Vec::new();

        CoreModuleLoader::load_all_modules(&[library], &mut modules, &mut elf_cache);

        assert_eq!(modules.len(), 2);
        assert_eq!(modules[0].avma_range, 0x4000..0x17c04);
        assert_eq!(modules[0].file_off_start, 0);
        assert!(!modules[0].is_executable);
        assert_eq!(modules[1].avma_range, 0x18c10..0x58cc0);
        assert_eq!(modules[1].file_off_start, 0x13c10);
        assert!(modules[1].is_executable);
    }

    #[test]
    fn test_build_framehop_modules_skips_non_executable_core_mappings() {
        let loader = CoreModuleLoader {
            modules: SortedModules::new(vec![
                ModuleInfo {
                    name: "libsodium.so".into(),
                    path: PathBuf::from("/lib/libsodium.so"),
                    avma_range: 0x7f90_3cfe_1000..0x7f90_3cfe_e000,
                    image_base: Some(ModuleImageBase::new(0x7f90_3cec_6000, 0)),
                    file_off_start: 0x11b000,
                    is_python: false,
                    is_executable: false,
                    backing: MappingBacking::Linked,
                    file_identity: None,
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
                    backing: MappingBacking::Linked,
                    file_identity: None,
                    section_info: Some(fake_exec_section_info()),
                },
            ])
            .unwrap(),
        };

        let fh_modules = loader.build_framehop_modules();

        assert_eq!(fh_modules.len(), 1);
        assert_eq!(fh_modules[0].name(), "libpython.so");
    }

    #[test]
    fn test_core_find_module_uses_sorted_address_lookup() {
        let modules = vec![
            ModuleInfo {
                name: "liblate.so".into(),
                path: PathBuf::from("/lib/liblate.so"),
                avma_range: 0x8000..0x9000,
                image_base: Some(ModuleImageBase::new(0x8000, 0)),
                file_off_start: 0,
                is_python: false,
                is_executable: true,
                backing: MappingBacking::Linked,
                file_identity: None,
                section_info: Some(fake_exec_section_info()),
            },
            ModuleInfo {
                name: "libpython.so".into(),
                path: PathBuf::from("/lib/libpython.so"),
                avma_range: 0x2000..0x3000,
                image_base: Some(ModuleImageBase::new(0x2000, 0)),
                file_off_start: 0,
                is_python: true,
                is_executable: true,
                backing: MappingBacking::Linked,
                file_identity: None,
                section_info: Some(fake_exec_section_info()),
            },
        ];
        let loader = CoreModuleLoader {
            modules: SortedModules::new(modules).unwrap(),
        };

        assert_eq!(
            loader
                .find_module(0x2800)
                .map(|module| module.name.as_str()),
            Some("libpython.so")
        );
        assert!(loader.find_module(0x5000).is_none());
        assert_eq!(
            loader
                .find_module(0x8800)
                .map(|module| module.name.as_str()),
            Some("liblate.so")
        );
        assert!(loader.is_python_address(0x2800));
        assert!(!loader.is_python_address(0x8800));
    }
}
