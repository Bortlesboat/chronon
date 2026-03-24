//! Shared ELF section extraction for DWARF unwinding.
//!
//! This module provides common functionality for loading ELF sections
//! needed by framehop for stack unwinding. Used by both `ModuleManager`
//! (live processes) and `CoreModuleLoader` (core files).

use super::types::{ElfSectionInfo, ModuleInfo};
use crate::error::{Error, Result};
use crate::{FramehopSectionData, ModuleImageBase};
use chronon_process::elf::{
    collect_load_segments, file_ranges_correlate, find_load_contribution_for_file_range,
    LoadSegment,
};
use goblin::elf::program_header::PT_LOAD;
use goblin::elf::Elf;
use memmap2::Mmap;
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SvmaFileRange {
    svma: u64,
    file_offset: u64,
    size: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReferenceContribution<'a> {
    Segment(&'a LoadSegment),
    Text(SvmaFileRange),
}

impl ReferenceContribution<'_> {
    fn file_range(self) -> SvmaFileRange {
        match self {
            Self::Segment(seg) => contribution_from_segment(seg),
            Self::Text(range) => range,
        }
    }

    fn is_executable(self) -> bool {
        match self {
            Self::Segment(seg) => (seg.p_flags & 0x1) != 0,
            Self::Text(_) => true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ResolvedElfMapping {
    pub(crate) image_base: ModuleImageBase,
    pub(crate) is_executable: bool,
}

pub(crate) struct ElfImageLayout<'a> {
    info: &'a ElfSectionInfo,
}

impl<'a> ElfImageLayout<'a> {
    pub(crate) fn new(info: &'a ElfSectionInfo) -> Self {
        Self { info }
    }

    #[must_use]
    pub(crate) fn base_svma(&self) -> u64 {
        self.info.base_svma
    }

    #[must_use]
    pub(crate) fn resolve_mapping(
        &self,
        mapping_start_file_offset: u64,
        mapping_start_avma: u64,
        mapping_span: u64,
    ) -> Option<ResolvedElfMapping> {
        let reference = self.reference_contribution(mapping_start_file_offset, mapping_span)?;
        let image_base = resolve_image_base_from_reference(
            self.base_svma(),
            reference.file_range(),
            mapping_start_file_offset,
            mapping_start_avma,
        );

        Some(ResolvedElfMapping {
            image_base,
            is_executable: reference.is_executable(),
        })
    }

    fn reference_contribution(
        &self,
        mapping_start_file_offset: u64,
        mapping_span: u64,
    ) -> Option<ReferenceContribution<'a>> {
        find_load_contribution_for_file_range(
            &self.info.load_segments,
            mapping_start_file_offset,
            mapping_span,
        )
        .map(ReferenceContribution::Segment)
        .or_else(|| {
            self.info
                .load_segments
                .is_empty()
                .then(|| self.text_reference(mapping_start_file_offset, mapping_span))?
        })
    }

    fn text_reference(
        &self,
        mapping_start_file_offset: u64,
        mapping_span: u64,
    ) -> Option<ReferenceContribution<'a>> {
        let (text_svma, text_file_range) = (
            self.info.text_svma.as_ref()?,
            self.info.text_file_range.as_ref()?,
        );
        let text = SvmaFileRange {
            svma: text_svma.start,
            file_offset: text_file_range.start,
            size: text_file_range.end.saturating_sub(text_file_range.start),
        };
        file_ranges_correlate(
            text.file_offset,
            text.size,
            mapping_start_file_offset,
            mapping_span,
        )
        .then_some(ReferenceContribution::Text(text))
    }
}

/// Extract ELF section information needed for DWARF unwinding.
///
/// This is the core extraction logic shared between `ModuleManager` and
/// `CoreModuleLoader`.
#[tracing::instrument(name = "Extract ELF DWARF sections", level = "trace", skip(elf, mmap))]
pub(crate) fn extract_elf_sections(elf: &Elf, mmap: &Mmap) -> ElfSectionInfo {
    let base_svma = calculate_base_svma(elf);
    let eh_frame = find_section_by_name(".eh_frame", elf, mmap);
    let eh_frame_hdr = find_section_by_name(".eh_frame_hdr", elf, mmap);
    let text_svma = find_section_range(".text", elf);
    let text_file_range = find_section_file_range(".text", elf);
    let got_svma = find_section_range(".got", elf);
    let load_segments = collect_load_segments(elf);

    ElfSectionInfo {
        base_svma,
        text_svma,
        text_file_range,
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
/// This matches the relative-address base of the object itself: the virtual
/// address of the first `PT_LOAD` segment.
fn calculate_base_svma(elf: &Elf) -> u64 {
    elf.program_headers
        .iter()
        .find(|ph| ph.p_type == PT_LOAD)
        .map_or(0, |ph| ph.p_vaddr)
}

/// Find a section header by name.
fn find_section_header<'a>(name: &str, elf: &'a Elf) -> Option<&'a goblin::elf::SectionHeader> {
    elf.section_headers.iter().find(|sh| {
        elf.shdr_strtab
            .get_at(sh.sh_name)
            .is_some_and(|n| n == name)
    })
}

/// Find a section by name and return its address and data.
// 64-bit only target: ELF section offsets and sizes fit in usize
fn find_section_by_name(name: &str, elf: &Elf, mmap: &Mmap) -> Option<(u64, Vec<u8>)> {
    let sh = find_section_header(name, elf)?;
    let start = sh.sh_offset as usize;
    let end = start + sh.sh_size as usize;
    (end <= mmap.len()).then(|| (sh.sh_addr, mmap[start..end].to_vec()))
}

/// Find a section by name and return its SVMA range.
fn find_section_range(name: &str, elf: &Elf) -> Option<Range<u64>> {
    find_section_header(name, elf).map(|sh| sh.sh_addr..(sh.sh_addr + sh.sh_size))
}

/// Find a section by name and return its file-offset range.
fn find_section_file_range(name: &str, elf: &Elf) -> Option<Range<u64>> {
    find_section_header(name, elf).map(|sh| sh.sh_offset..(sh.sh_offset + sh.sh_size))
}

fn contribution_from_segment(seg: &chronon_process::elf::LoadSegment) -> SvmaFileRange {
    SvmaFileRange {
        svma: seg.p_vaddr,
        file_offset: seg.p_offset,
        size: seg.p_filesz,
    }
}

fn resolve_image_base_from_reference(
    base_svma: u64,
    reference: SvmaFileRange,
    mapping_start_file_offset: u64,
    mapping_start_avma: u64,
) -> ModuleImageBase {
    let image_bias = chronon_process::elf::compute_vma_bias(
        reference.file_offset,
        reference.svma,
        mapping_start_file_offset,
        mapping_start_avma,
    );
    ModuleImageBase::new(base_svma.wrapping_add(image_bias), base_svma)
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
/// Uses one image-wide `base_avma` / `base_svma` pair together with the
/// mapping-specific `avma_range`.
///
/// This is the shared conversion logic used by both `ModuleManager`
/// and `CoreModuleLoader`.
#[tracing::instrument(name = "Convert ELF module to framehop", level = "trace", skip(module), fields(name = %module.name))]
pub(crate) fn module_to_framehop(
    module: &ModuleInfo,
) -> Option<framehop::Module<FramehopSectionData>> {
    let section_info = module.section_info.as_ref()?;
    module_to_framehop_with_section_info(module, section_info)
}

pub(crate) fn module_to_framehop_with_section_info(
    module: &ModuleInfo,
    section_info: &ElfSectionInfo,
) -> Option<framehop::Module<FramehopSectionData>> {
    let image_base = module.image_base?;

    let explicit_info = framehop::ExplicitModuleSectionInfo {
        base_svma: image_base.svma,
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
        image_base.avma,
        explicit_info,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::linux::test_fixtures::fake_hard_case_section_info;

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
                        let first_load = elf
                            .program_headers
                            .iter()
                            .find(|ph| ph.p_type == PT_LOAD)
                            .map(|ph| ph.p_vaddr)
                            .unwrap_or(0);
                        assert!(
                            base == first_load,
                            "base_svma {base:#x} should match first PT_LOAD {first_load:#x} for {path}",
                        );
                        return;
                    }
                }
            }
        }
        eprintln!("No ELF binary found, skipping test");
    }

    #[test]
    fn test_resolve_mapping_matches_samply_hard_case() {
        let section_info = fake_hard_case_section_info();

        let resolved = ElfImageLayout::new(&section_info)
            .resolve_mapping(0x14bd000, 0x55d605384000, 0xf5d000)
            .map(|resolved| resolved.image_base);
        assert_eq!(resolved, Some(ModuleImageBase::new(0x55d603ec6000, 0)));
    }

    #[test]
    fn test_resolve_mapping_falls_back_to_text_section() {
        let section_info = ElfSectionInfo {
            base_svma: 0,
            text_svma: Some(0x4000..0x5000),
            text_file_range: Some(0x3000..0x4000),
            eh_frame_svma: None,
            eh_frame: None,
            eh_frame_hdr_svma: None,
            eh_frame_hdr: None,
            got_svma: None,
            load_segments: Vec::new(),
        };

        let resolved = ElfImageLayout::new(&section_info)
            .resolve_mapping(0x3000, 0x7f00_1000, 0x1000)
            .map(|resolved| resolved.image_base);
        assert_eq!(resolved, Some(ModuleImageBase::new(0x7eff_d000, 0)));
    }

    #[test]
    fn test_resolve_mapping_does_not_guess_from_page_overlap() {
        let section_info = ElfSectionInfo {
            base_svma: 0,
            text_svma: Some(0x23c10..0x24c10),
            text_file_range: Some(0x13c10..0x14c10),
            eh_frame_svma: None,
            eh_frame: None,
            eh_frame_hdr_svma: None,
            eh_frame_hdr: None,
            got_svma: None,
            load_segments: vec![chronon_process::elf::LoadSegment {
                p_offset: 0x13c10,
                p_filesz: 0x1000,
                p_memsz: 0x1000,
                p_vaddr: 0x23c10,
                p_flags: 0x5,
            }],
        };

        let resolved = ElfImageLayout::new(&section_info)
            .resolve_mapping(0x13000, 0x5555_5556_8000, 0x800)
            .map(|resolved| resolved.image_base);
        assert_eq!(resolved, None);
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
