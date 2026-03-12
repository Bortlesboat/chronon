//! Shared ELF section extraction for DWARF unwinding.
//!
//! This module provides common functionality for loading ELF sections
//! needed by framehop for stack unwinding. Used by both `ModuleManager`
//! (live processes) and `CoreModuleLoader` (core files).

use super::modules::{ElfSectionInfo, ModuleInfo};
use crate::error::{Error, Result};
use crate::FramehopSectionData;
use chronon_process::elf::collect_load_segments;
use goblin::elf::program_header::PT_LOAD;
use goblin::elf::Elf;
use memmap2::Mmap;
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;

/// Extract ELF section information needed for DWARF unwinding.
///
/// This is the core extraction logic shared between `ModuleManager` and
/// `CoreModuleLoader`. It takes a pre-parsed ELF and memory map.
///
/// # Arguments
/// * `elf` - Parsed ELF structure
/// * `mmap` - Memory-mapped file data
///
/// # Returns
/// `ElfSectionInfo` with `base_svma`, .`eh_frame`, .`eh_frame_hdr`, .text, and .got info.
#[tracing::instrument(name = "Extract ELF DWARF sections", level = "trace", skip(elf, mmap))]
pub(crate) fn extract_elf_sections(elf: &Elf, mmap: &Mmap) -> ElfSectionInfo {
    let base_svma = calculate_base_svma(elf);
    let eh_frame = find_section_by_name(".eh_frame", elf, mmap);
    let eh_frame_hdr = find_section_by_name(".eh_frame_hdr", elf, mmap);
    let text_svma = find_section_range(".text", elf);
    let got_svma = find_section_range(".got", elf);
    let load_segments = collect_load_segments(elf);

    ElfSectionInfo {
        base_svma,
        text_svma,
        eh_frame_svma: eh_frame.as_ref().map(|(addr, _)| *addr),
        eh_frame: eh_frame.map(|(_, data)| Arc::from(data)),
        eh_frame_hdr_svma: eh_frame_hdr.as_ref().map(|(addr, _)| *addr),
        eh_frame_hdr: eh_frame_hdr.map(|(_, data)| Arc::from(data)),
        got_svma,
        load_segments,
    }
}

/// Load ELF sections from a file path.
///
/// Opens the file, memory maps it, parses the ELF, and extracts sections.
/// This is a convenience wrapper around `extract_elf_sections`.
#[tracing::instrument(name = "Load ELF sections from file", level = "debug", skip(), fields(path = %path.display()))]
pub(crate) fn load_elf_sections_from_path(path: &Path) -> Result<ElfSectionInfo> {
    use std::fs::File;

    let file = File::open(path)?;
    let mmap = unsafe { Mmap::map(&file) }?;
    let elf = Elf::parse(&mmap).map_err(|e| {
        Error::RuntimeError(format!("Failed to parse ELF {}: {}", path.display(), e))
    })?;

    Ok(extract_elf_sections(&elf, &mmap))
}

/// Calculate the base SVMA from `PT_LOAD` segments.
///
/// The base SVMA is the lowest page-aligned virtual address from
/// the first `PT_LOAD` segment.
fn calculate_base_svma(elf: &Elf) -> u64 {
    elf.program_headers
        .iter()
        .find(|ph| ph.p_type == PT_LOAD)
        .map_or(0, |ph| ph.p_vaddr - (ph.p_vaddr % ph.p_align.max(1)))
}

/// Find a section by name and return its address and data.
// 64-bit only target: ELF section offsets and sizes fit in usize
fn find_section_by_name(name: &str, elf: &Elf, mmap: &Mmap) -> Option<(u64, Vec<u8>)> {
    elf.section_headers.iter().find_map(|sh| {
        let section_name = elf.shdr_strtab.get_at(sh.sh_name)?;
        if section_name == name {
            let start = sh.sh_offset as usize;
            let end = start + sh.sh_size as usize;
            if end <= mmap.len() {
                Some((sh.sh_addr, mmap[start..end].to_vec()))
            } else {
                None
            }
        } else {
            None
        }
    })
}

/// Find a section by name and return its address range.
fn find_section_range(name: &str, elf: &Elf) -> Option<Range<u64>> {
    elf.section_headers.iter().find_map(|sh| {
        let section_name = elf.shdr_strtab.get_at(sh.sh_name)?;
        if section_name == name {
            Some(sh.sh_addr..(sh.sh_addr + sh.sh_size))
        } else {
            None
        }
    })
}

/// Calculate the memory range from `PT_LOAD` segments.
///
/// Returns (`min_vaddr`, `max_vaddr`) covering all loadable segments.
#[cfg(test)]
fn calculate_memory_range(elf: &Elf) -> (u64, u64) {
    let mut vaddr_min = u64::MAX;
    let mut vaddr_max = 0u64;

    for ph in &elf.program_headers {
        if ph.p_type == PT_LOAD {
            vaddr_min = vaddr_min.min(ph.p_vaddr);
            vaddr_max = vaddr_max.max(ph.p_vaddr + ph.p_memsz);
        }
    }

    if vaddr_min == u64::MAX {
        (0, 0)
    } else {
        (vaddr_min, vaddr_max)
    }
}

/// Convert a `ModuleInfo` to a framehop Module.
///
/// Uses `module.base_svma` (per-mapping) for the framehop invariant:
///   AVMA - base_avma == SVMA - base_svma
///
/// This is the shared conversion logic used by both `ModuleManager`
/// and `CoreModuleLoader`.
#[tracing::instrument(name = "Convert ELF module to framehop", level = "trace", skip(module), fields(name = %module.name))]
pub(crate) fn module_to_framehop(
    module: &ModuleInfo,
) -> Option<framehop::Module<FramehopSectionData>> {
    let section_info = module.section_info.as_ref()?;

    let explicit_info = framehop::ExplicitModuleSectionInfo {
        base_svma: module.base_svma,
        text_svma: section_info.text_svma.clone(),
        text: None,
        stubs_svma: None,
        stub_helper_svma: None,
        got_svma: section_info.got_svma.clone(),
        unwind_info: None,
        eh_frame_svma: section_info.eh_frame_svma.and_then(|addr| {
            section_info
                .eh_frame
                .as_ref()
                .map(|data| addr..(addr + data.len() as u64))
        }),
        eh_frame: section_info.eh_frame.clone(),
        eh_frame_hdr_svma: section_info.eh_frame_hdr_svma.and_then(|addr| {
            section_info
                .eh_frame_hdr
                .as_ref()
                .map(|data| addr..(addr + data.len() as u64))
        }),
        eh_frame_hdr: section_info.eh_frame_hdr.clone(),
        debug_frame: None,
        text_segment_svma: None,
        text_segment: None,
    };

    Some(framehop::Module::new(
        module.name.clone(),
        module.avma_range.clone(),
        module.base_avma,
        explicit_info,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(target_os = "linux")]
    fn test_extract_sections_from_libc() {
        // Test with libc which should always be available
        let libc_paths = [
            "/lib/x86_64-linux-gnu/libc.so.6",
            "/lib/aarch64-linux-gnu/libc.so.6",
            "/lib64/libc.so.6",
            "/usr/lib/libc.so.6",
        ];

        let mut found = false;
        for path in &libc_paths {
            if let Ok(result) = load_elf_sections_from_path(Path::new(path)) {
                found = true;
                // libc should have .text and .eh_frame
                assert!(result.text_svma.is_some(), "libc should have .text section");
                assert!(
                    result.eh_frame.is_some() || result.eh_frame_hdr.is_some(),
                    "libc should have .eh_frame or .eh_frame_hdr"
                );
                // base_svma of 0 is valid for position-independent executables
                break;
            }
        }
        if !found {
            // Skip test if no libc found (shouldn't happen on Linux)
            eprintln!("No libc found, skipping test");
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    #[allow(clippy::manual_is_multiple_of)]
    fn test_calculate_base_svma_from_real_elf() {
        use std::fs::File;

        let paths = [
            "/lib/x86_64-linux-gnu/libc.so.6",
            "/lib/aarch64-linux-gnu/libc.so.6",
            "/lib64/libc.so.6",
            "/usr/lib/libc.so.6",
            "/bin/ls",
            "/usr/bin/ls",
        ];

        for path in &paths {
            if let Ok(file) = File::open(path) {
                if let Ok(mmap) = unsafe { Mmap::map(&file) } {
                    if let Ok(elf) = Elf::parse(&mmap) {
                        let base = calculate_base_svma(&elf);
                        // Base SVMA should be page-aligned (typically 4K or larger)
                        assert!(
                            base % 0x1000 == 0 || base == 0,
                            "base_svma {base} should be page-aligned for {path}",
                        );
                        return;
                    }
                }
            }
        }
        eprintln!("No ELF binary found, skipping test");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn test_calculate_memory_range_from_real_elf() {
        use std::fs::File;

        let paths = ["/bin/ls", "/usr/bin/ls", "/bin/cat", "/usr/bin/cat"];

        for path in &paths {
            if let Ok(file) = File::open(path) {
                if let Ok(mmap) = unsafe { Mmap::map(&file) } {
                    if let Ok(elf) = Elf::parse(&mmap) {
                        let (min, max) = calculate_memory_range(&elf);
                        // Should have valid range
                        assert!(max >= min, "max should be >= min");
                        if min != u64::MAX {
                            // If we found PT_LOAD segments, range should be reasonable
                            assert!(max - min > 0, "memory range should be non-zero");
                        }
                        return;
                    }
                }
            }
        }
        eprintln!("No ELF binary found, skipping test");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn test_missing_section_returns_none() {
        use std::fs::File;

        let paths = ["/bin/ls", "/usr/bin/ls"];

        for path in &paths {
            if let Ok(file) = File::open(path) {
                if let Ok(mmap) = unsafe { Mmap::map(&file) } {
                    if let Ok(elf) = Elf::parse(&mmap) {
                        // .nonexistent_section_xyz should not exist
                        let missing = find_section_by_name(".nonexistent_section_xyz", &elf, &mmap);
                        assert!(missing.is_none(), "nonexistent section should return None");

                        let missing_range = find_section_range(".nonexistent_section_xyz", &elf);
                        assert!(
                            missing_range.is_none(),
                            "nonexistent section range should return None"
                        );
                        return;
                    }
                }
            }
        }
        eprintln!("No ELF binary found, skipping test");
    }

    #[test]
    fn test_load_elf_sections_from_nonexistent_path() {
        let result = load_elf_sections_from_path(Path::new("/nonexistent/path/to/binary"));
        assert!(result.is_err(), "nonexistent path should return error");
    }

    #[test]
    fn test_load_elf_sections_from_non_elf() {
        // /etc/passwd is definitely not an ELF file
        #[cfg(unix)]
        {
            let result = load_elf_sections_from_path(Path::new("/etc/passwd"));
            assert!(result.is_err(), "non-ELF file should return error");
        }
    }
}
