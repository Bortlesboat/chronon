//! Shared ELF segment types and helpers.
//!
//! This module provides [`LoadSegment`] and helpers used by both the native
//! engine and Python runtime address resolution from core files.

use goblin::elf::program_header::PT_LOAD;
use goblin::elf::Elf;
use std::sync::OnceLock;

/// Native-layout `r_debug` rendezvous structure shared by live and core-file
/// ELF module discovery.
#[cfg(target_pointer_width = "64")]
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct RDebug {
    r_version: i32,
    _pad: i32,
    /// Address of the first `link_map` entry in the target address space.
    pub r_map: u64,
    r_brk: u64,
    /// Dynamic-linker update state. Zero means the link map is consistent.
    pub r_state: i32,
    _pad2: i32,
    r_ldbase: u64,
}

/// Native-layout `link_map` entry shared by live and core-file ELF module
/// discovery.
#[cfg(target_pointer_width = "64")]
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct LinkMap {
    /// Load bias to add to static virtual addresses in this image.
    pub l_addr: u64,
    /// Target address of the NUL-terminated image path.
    pub l_name: u64,
    l_ld: u64,
    /// Target address of the next entry, or zero at the end of the list.
    pub l_next: u64,
    l_prev: u64,
}

/// A PT_LOAD segment from an ELF binary.
#[derive(Debug, PartialEq)]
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

impl LoadSegment {
    fn file_range(&self) -> FileRange {
        FileRange::new(self.p_offset, self.p_filesz)
    }

    fn correlates_with_mapping(
        &self,
        mapping: FileRange,
        prev_seg: Option<&LoadSegment>,
        next_seg: Option<&LoadSegment>,
        page_size: PageSize,
    ) -> bool {
        if self.file_range().correlates_with(mapping) {
            return true;
        }

        if !mapping.is_page_aligned(page_size) {
            return false;
        }

        // A page-rounded edge belongs here only if an adjacent segment does not share it.
        self.contains_unshared_page_rounded_head(mapping, prev_seg, page_size)
            || self.contains_unshared_page_rounded_tail(mapping, next_seg, page_size)
    }

    fn contains_unshared_page_rounded_head(
        &self,
        mapping: FileRange,
        prev_seg: Option<&LoadSegment>,
        page_size: PageSize,
    ) -> bool {
        let segment = self.file_range();

        if !(segment.page_floor_start(page_size) <= mapping.start && mapping.start < segment.start)
        {
            return false;
        }
        if !(segment.start < mapping.end() && mapping.end() <= segment.end()) {
            return false;
        }

        match prev_seg {
            Some(prev) => prev.file_range().end() <= mapping.start,
            None => true,
        }
    }

    fn contains_unshared_page_rounded_tail(
        &self,
        mapping: FileRange,
        next_seg: Option<&LoadSegment>,
        page_size: PageSize,
    ) -> bool {
        let segment = self.file_range();

        if !segment.contains_value(mapping.start) {
            return false;
        }
        if !(segment.end() < mapping.end() && mapping.end() <= segment.page_ceil_end(page_size)) {
            return false;
        }

        match next_seg {
            Some(next) => mapping.end() <= next.p_offset,
            None => true,
        }
    }
}

#[derive(Clone, Copy)]
struct FileRange {
    start: u64,
    size: u64,
}

impl FileRange {
    fn new(start: u64, size: u64) -> Self {
        Self { start, size }
    }

    fn end(self) -> u64 {
        self.start.saturating_add(self.size)
    }

    fn contains(self, other: FileRange) -> bool {
        self.start <= other.start && other.end() <= self.end()
    }

    fn contains_value(self, value: u64) -> bool {
        self.start <= value && value < self.end()
    }

    fn correlates_with(self, other: FileRange) -> bool {
        self.contains(other) || other.contains(self)
    }

    fn is_page_aligned(self, page_size: PageSize) -> bool {
        self.start.is_multiple_of(page_size.value())
            && self.size >= page_size.value()
            && self.size.is_multiple_of(page_size.value())
    }

    fn page_floor_start(self, page_size: PageSize) -> u64 {
        page_size.align_down(self.start)
    }

    fn page_ceil_end(self, page_size: PageSize) -> u64 {
        page_size.align_up(self.end())
    }
}

#[derive(Clone, Copy)]
struct PageSize(u64);

impl PageSize {
    fn new(value: u64) -> Option<Self> {
        (value != 0).then_some(Self(value))
    }

    fn value(self) -> u64 {
        self.0
    }

    fn align_down(self, value: u64) -> u64 {
        value - (value % self.0)
    }

    fn align_up(self, value: u64) -> u64 {
        let remainder = value % self.0;
        if remainder == 0 {
            value
        } else {
            value.saturating_add(self.0 - remainder)
        }
    }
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

/// Find the PT_LOAD segment whose file contribution should be used as the
/// reference for computing an image-wide AVMA bias for a mapping.
///
/// This deliberately does not use simple overlap. A mapping can be larger than
/// the file-backed part of the segment due to alignment or BSS, and some real
/// systems expose partial mappings of a segment. We therefore accept either:
/// - the segment fully containing the mapping's file range, allowing the
///   mapping to end at the page-rounded segment file end, or
/// - the mapping's file range fully containing the segment's file range.
///
/// `segments` must be in file-offset order. Mutual containment covers partial
/// mappings. A page-rounded head or tail is accepted only when it does not
/// cross into the adjacent segment's file contribution.
pub fn find_load_contribution_for_file_range(
    segments: &[LoadSegment],
    file_off: u64,
    mapping_span: u64,
) -> Option<&LoadSegment> {
    find_load_contribution_for_file_range_pagesz(
        segments,
        file_off,
        mapping_span,
        system_page_size(),
    )
}

/// Variant of [`find_load_contribution_for_file_range`] with an explicit page
/// size for off-host inputs such as core files.
pub fn find_load_contribution_for_file_range_pagesz(
    segments: &[LoadSegment],
    file_off: u64,
    mapping_span: u64,
    page_size: u64,
) -> Option<&LoadSegment> {
    let page_size = PageSize::new(page_size)?;
    let mapping = FileRange::new(file_off, mapping_span);

    segments.iter().enumerate().find_map(|(idx, seg)| {
        let prev_seg = idx.checked_sub(1).and_then(|prev| segments.get(prev));
        let next_seg = segments.get(idx + 1);
        seg.correlates_with_mapping(mapping, prev_seg, next_seg, page_size)
            .then_some(seg)
    })
}

/// Compute the strict mapping bias with an explicit target page size.
pub fn compute_vma_bias_for_mapping_strict_pagesz(
    segments: &[LoadSegment],
    mapping_start_file_offset: u64,
    mapping_start_avma: u64,
    mapping_span: u64,
    page_size: u64,
) -> Option<u64> {
    let seg = find_load_contribution_for_file_range_pagesz(
        segments,
        mapping_start_file_offset,
        mapping_span,
        page_size,
    )?;
    Some(compute_vma_bias_for_load_segment(
        seg,
        mapping_start_file_offset,
        mapping_start_avma,
    ))
}

const DEFAULT_PAGE_SIZE: u64 = 0x1000;

pub(crate) fn system_page_size() -> u64 {
    static PAGE_SIZE: OnceLock<u64> = OnceLock::new();
    *PAGE_SIZE.get_or_init(|| {
        // SAFETY: sysconf reads process configuration and has no pointer arguments.
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if page_size > 0 {
            page_size as u64
        } else {
            DEFAULT_PAGE_SIZE
        }
    })
}

/// Check whether two file ranges mutually contain each other (either A
/// contains B or B contains A).
pub fn file_ranges_correlate(a_start: u64, a_size: u64, b_start: u64, b_size: u64) -> bool {
    FileRange::new(a_start, a_size).correlates_with(FileRange::new(b_start, b_size))
}

/// Compute the SVMA-to-AVMA bias from a known reference point.
///
/// Given a reference whose file offset and SVMA are known, together with the
/// mapping's start file offset and start AVMA, returns the bias such that
/// `svma + bias == avma` for any address in the image.
pub fn compute_vma_bias(
    reference_file_offset: u64,
    reference_svma: u64,
    mapping_start_file_offset: u64,
    mapping_start_avma: u64,
) -> u64 {
    // Use wrapping arithmetic throughout: the intermediate values and final
    // bias are all valid as wrapping u64 since SVMA-to-AVMA biases can be
    // negative when viewed as unsigned.
    let file_delta = reference_file_offset.wrapping_sub(mapping_start_file_offset);
    let reference_avma = mapping_start_avma.wrapping_add(file_delta);
    reference_avma.wrapping_sub(reference_svma)
}

fn compute_vma_bias_for_load_segment(
    seg: &LoadSegment,
    mapping_start_file_offset: u64,
    mapping_start_avma: u64,
) -> u64 {
    compute_vma_bias(
        seg.p_offset,
        seg.p_vaddr,
        mapping_start_file_offset,
        mapping_start_avma,
    )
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

    #[test]
    fn test_find_load_contribution_for_file_range_prefers_containing_segment() {
        let segs = rust_pie_segments();

        let matched = find_load_contribution_for_file_range(&segs, 0x13000, 0x41000).unwrap();
        assert_eq!(matched.p_offset, 0x13c10);
    }

    #[test]
    fn test_find_load_contribution_accepts_page_rounded_segment_tail() {
        let segs = vec![LoadSegment {
            p_offset: 0,
            p_filesz: 0x8123,
            p_memsz: 0x8123,
            p_vaddr: 0x400000,
            p_flags: 0x5,
        }];

        let matched =
            find_load_contribution_for_file_range_pagesz(&segs, 0x2000, 0x7000, 0x1000).unwrap();
        assert_eq!(matched.p_offset, 0);

        let bias =
            compute_vma_bias_for_mapping_strict_pagesz(&segs, 0x2000, 0x402000, 0x7000, 0x1000);
        assert_eq!(bias, Some(0));
    }

    #[test]
    fn test_find_load_contribution_uses_explicit_page_size_for_segment_tail() {
        let segs = vec![LoadSegment {
            p_offset: 0,
            p_filesz: 0x18001,
            p_memsz: 0x18001,
            p_vaddr: 0,
            p_flags: 0x5,
        }];

        let target_64k =
            find_load_contribution_for_file_range_pagesz(&segs, 0x10000, 0x10000, 0x10000);
        assert_eq!(target_64k.map(|seg| seg.p_offset), Some(0));

        let host_4k = find_load_contribution_for_file_range_pagesz(&segs, 0x10000, 0x10000, 0x1000);
        assert_eq!(host_4k, None);
    }

    #[test]
    fn test_find_load_contribution_accepts_unshared_page_rounded_segment_head() {
        let segs = vec![LoadSegment {
            p_offset: 0x13c10,
            p_filesz: 0x3000,
            p_memsz: 0x3000,
            p_vaddr: 0x23c10,
            p_flags: 0x5,
        }];

        let matched =
            find_load_contribution_for_file_range_pagesz(&segs, 0x13000, 0x1000, 0x1000).unwrap();
        assert_eq!(matched.p_offset, 0x13c10);

        let bias = compute_vma_bias_for_mapping_strict_pagesz(
            &segs,
            0x13000,
            0x5555_5556_8000,
            0x1000,
            0x1000,
        );
        assert_eq!(bias, Some(0x5555_5554_5000));
    }

    #[test]
    fn test_find_load_contribution_rejects_shared_page_tail_guess() {
        let segs = rust_pie_segments();

        let matched = find_load_contribution_for_file_range(&segs, 0x13000, 0x1000);
        assert_eq!(matched, None);

        let strict = compute_vma_bias_for_mapping_strict_pagesz(
            &segs,
            0x13000,
            0x5555_5556_8000,
            0x1000,
            0x1000,
        );
        assert_eq!(strict, None);
    }

    #[test]
    fn test_compute_vma_bias_for_mapping_strict_rejects_page_overlap_guess() {
        let segs = vec![LoadSegment {
            p_offset: 0x13c10,
            p_filesz: 0x1000,
            p_memsz: 0x1000,
            p_vaddr: 0x23c10,
            p_flags: 0x5,
        }];

        let strict = compute_vma_bias_for_mapping_strict_pagesz(
            &segs,
            0x13000,
            0x5555_5556_8000,
            0x800,
            0x1000,
        );
        assert_eq!(strict, None);
    }
}
