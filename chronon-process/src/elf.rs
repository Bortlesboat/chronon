//! Shared ELF segment types and helpers.
//!
//! This module provides [`LoadSegment`] and [`find_load_segment_for_file_offset`],
//! used by both the native engine (module loading, framehop base computation)
//! and the Python engine (PyRuntime address resolution from core files).

use goblin::elf::program_header::PT_LOAD;
use goblin::elf::Elf;

/// A PT_LOAD segment from an ELF binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadSegment {
    /// File offset of this segment
    pub p_offset: u64,
    /// Size of this segment in the file
    pub p_filesz: u64,
    /// Size of this segment in memory (may exceed p_filesz for BSS)
    pub p_memsz: u64,
    /// Virtual address of this segment (SVMA)
    pub p_vaddr: u64,
    /// Segment flags (PF_X = 0x1, PF_W = 0x2, PF_R = 0x4)
    pub p_flags: u32,
}

/// Collect PT_LOAD segments from an ELF, sorted by file offset.
pub fn collect_load_segments(elf: &Elf) -> Vec<LoadSegment> {
    let mut segments: Vec<LoadSegment> = elf
        .program_headers
        .iter()
        .filter(|ph| ph.p_type == PT_LOAD)
        .map(|ph| LoadSegment {
            p_offset: ph.p_offset,
            p_filesz: ph.p_filesz,
            p_memsz: ph.p_memsz,
            p_vaddr: ph.p_vaddr,
            p_flags: ph.p_flags,
        })
        .collect();
    segments.sort_by_key(|s| s.p_offset);
    segments
}

/// Find the PT_LOAD segment that backs a memory mapping at the given file offset.
///
/// The Linux kernel page-aligns segment boundaries when creating memory mappings,
/// so a mapping's `file_off_start` may be *before* the segment's raw `p_offset`.
/// For example, with segments at offsets 0x0 (size 0x13c04) and 0x13c10, the kernel
/// creates the code mapping at page-aligned offset 0x13000 — which falls inside
/// the first segment's raw range but actually belongs to the second segment.
///
/// # Matching invariant
///
/// A mapping at `file_off` is backed by segment `S` when:
///   `page_floor(S.p_offset) <= file_off < page_ceil(S.p_offset + S.p_memsz)`
///
/// When two segments share a page boundary (their page-aligned ranges overlap),
/// the segment with the larger `page_floor(p_offset)` wins. Since segments are
/// sorted by `p_offset`, reverse iteration returns the most-specific match.
///
/// # Platform assumptions
///
/// Uses a 4 KiB page size, matching the system page size on x86_64 Linux.
/// This must be updated if the crate targets aarch64 with 16 KiB or 64 KiB pages.
pub fn find_load_segment_for_file_offset(
    segments: &[LoadSegment],
    file_off: u64,
) -> Option<&LoadSegment> {
    find_load_segment_for_file_offset_pagesz(segments, file_off, PAGE_SIZE)
}

const PAGE_SIZE: u64 = 0x1000;

/// Inner implementation with explicit page size (for testing with non-4K pages).
fn find_load_segment_for_file_offset_pagesz(
    segments: &[LoadSegment],
    file_off: u64,
    page_size: u64,
) -> Option<&LoadSegment> {
    let page_mask = !(page_size - 1);

    // Segments are sorted by p_offset ascending. Walk backwards so that
    // when two segments share a page boundary, the later segment (more
    // specific match) wins.
    segments.iter().rev().find(|seg| {
        let seg_page_start = seg.p_offset & page_mask;
        let seg_page_end = (seg.p_offset + seg.p_memsz + page_size - 1) & page_mask;
        file_off >= seg_page_start && file_off < seg_page_end
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(p_offset: u64, p_filesz: u64, p_memsz: u64, p_vaddr: u64) -> LoadSegment {
        LoadSegment {
            p_offset,
            p_filesz,
            p_memsz,
            p_vaddr,
            p_flags: 0x5, // PF_R | PF_X
        }
    }

    /// Real Rust PIE layout (from `rustc -g -C opt-level=0`).
    /// Key property: non-uniform bias (p_vaddr - p_offset differs per segment).
    fn rust_pie_segments() -> Vec<LoadSegment> {
        vec![
            seg(0x0000000000000000, 0x13c04, 0x13c04, 0x0000000000000000), // R
            seg(0x0000000000013c10, 0x400b0, 0x400b0, 0x0000000000014c10), // R E
            seg(0x0000000000053cc0, 0x02e98, 0x03340, 0x0000000000055cc0), // RW
            seg(0x0000000000056b58, 0x009c0, 0x00a98, 0x0000000000059b58), // RW
        ]
    }

    /// Real C PIE layout (from `cc -g -O0`).
    /// Key property: uniform bias for R/RE/R segments (p_vaddr == p_offset).
    fn c_pie_segments() -> Vec<LoadSegment> {
        vec![
            seg(0x000, 0x5a8, 0x5a8, 0x000),   // R
            seg(0x1000, 0x2c2, 0x2c2, 0x1000), // R E
            seg(0x2000, 0x1a0, 0x1a0, 0x2000), // R
            seg(0x2e00, 0x224, 0x240, 0x3e00), // RW (non-uniform bias here)
        ]
    }

    #[test]
    fn test_rust_pie_code_mapping_at_page_boundary() {
        let segs = rust_pie_segments();
        let matched = find_load_segment_for_file_offset(&segs, 0x13000).unwrap();
        assert_eq!(
            matched.p_offset, 0x13c10,
            "must match the code segment, not the read-only one"
        );
        assert_eq!(
            matched.p_vaddr - matched.p_offset,
            0x1000,
            "code segment bias must be 0x1000"
        );
    }

    #[test]
    fn test_rust_pie_readonly_mapping() {
        let segs = rust_pie_segments();
        let matched = find_load_segment_for_file_offset(&segs, 0x0).unwrap();
        assert_eq!(matched.p_offset, 0x0);
    }

    #[test]
    fn test_rust_pie_data_mappings() {
        let segs = rust_pie_segments();

        let matched = find_load_segment_for_file_offset(&segs, 0x53000).unwrap();
        assert_eq!(matched.p_offset, 0x53cc0);

        let matched = find_load_segment_for_file_offset(&segs, 0x56000).unwrap();
        assert_eq!(matched.p_offset, 0x56b58);
    }

    #[test]
    fn test_rust_pie_mid_segment_offsets() {
        let segs = rust_pie_segments();

        let matched = find_load_segment_for_file_offset(&segs, 0x8000).unwrap();
        assert_eq!(matched.p_offset, 0x0);

        let matched = find_load_segment_for_file_offset(&segs, 0x20000).unwrap();
        assert_eq!(matched.p_offset, 0x13c10);
    }

    #[test]
    fn test_c_pie_uniform_bias() {
        let segs = c_pie_segments();

        let matched = find_load_segment_for_file_offset(&segs, 0x0).unwrap();
        assert_eq!(matched.p_offset, 0x0);

        let matched = find_load_segment_for_file_offset(&segs, 0x1000).unwrap();
        assert_eq!(matched.p_offset, 0x1000);

        let matched = find_load_segment_for_file_offset(&segs, 0x2000).unwrap();
        assert!(
            matched.p_offset == 0x2000 || matched.p_offset == 0x2e00,
            "ambiguous case: either segment is acceptable"
        );
    }

    #[test]
    fn test_file_offset_past_all_segments_returns_none() {
        let segs = rust_pie_segments();
        assert!(find_load_segment_for_file_offset(&segs, 0x1000000).is_none());
    }

    #[test]
    fn test_empty_segments_returns_none() {
        assert!(find_load_segment_for_file_offset(&[], 0x1000).is_none());
    }

    #[test]
    fn test_single_segment() {
        let segs = vec![seg(0x0, 0x5000, 0x5000, 0x0)];

        assert_eq!(
            find_load_segment_for_file_offset(&segs, 0x0)
                .unwrap()
                .p_offset,
            0x0
        );
        assert_eq!(
            find_load_segment_for_file_offset(&segs, 0x4000)
                .unwrap()
                .p_offset,
            0x0
        );
        assert!(find_load_segment_for_file_offset(&segs, 0x5000).is_none());
    }

    #[test]
    fn test_bss_memsz_extends_range() {
        let segs = vec![seg(0x1000, 0x100, 0x2000, 0x1000)];

        let matched = find_load_segment_for_file_offset(&segs, 0x2000);
        assert!(matched.is_some(), "BSS region must be covered by memsz");

        assert!(find_load_segment_for_file_offset(&segs, 0x3000).is_none());
    }

    #[test]
    fn test_16k_pages_non_uniform_bias() {
        let segs = rust_pie_segments();
        let matched = find_load_segment_for_file_offset_pagesz(&segs, 0x10000, 0x4000).unwrap();
        assert_eq!(matched.p_offset, 0x13c10);
    }

    #[test]
    fn test_16k_pages_separates_segments() {
        let segs = rust_pie_segments();
        let matched = find_load_segment_for_file_offset_pagesz(&segs, 0x0, 0x4000).unwrap();
        assert_eq!(matched.p_offset, 0x0);

        let matched = find_load_segment_for_file_offset_pagesz(&segs, 0x10000, 0x4000).unwrap();
        assert_eq!(matched.p_offset, 0x13c10);
    }

    #[test]
    fn test_64k_pages_shared_page_ambiguity() {
        let segs = rust_pie_segments();
        let matched = find_load_segment_for_file_offset_pagesz(&segs, 0x0, 0x10000).unwrap();
        assert_eq!(matched.p_offset, 0x0);

        let matched = find_load_segment_for_file_offset_pagesz(&segs, 0x10000, 0x10000).unwrap();
        assert_eq!(matched.p_offset, 0x13c10);
    }

    #[test]
    fn test_bias_computation_with_matched_segment() {
        let segs = rust_pie_segments();

        let file_off: u64 = 0x13000;
        let avma_start: u64 = 0x555555568000;
        let seg = find_load_segment_for_file_offset(&segs, file_off).unwrap();
        let base_avma = avma_start - file_off;
        let base_svma = seg.p_vaddr - seg.p_offset;

        let entry_svma: u64 = 0x14c10;
        let entry_avma = entry_svma - base_svma + base_avma;
        assert_eq!(entry_avma, 0x555555568c10, "entry point AVMA");

        let computed_svma = entry_avma - base_avma + base_svma;
        assert_eq!(computed_svma, entry_svma, "round-trip SVMA must match");
    }
}
