//! Module loading and ELF section extraction for native stack unwinding.
//!
//! This module parses `/proc/[pid]/maps` to discover loaded libraries and
//! extracts DWARF unwind information (.`eh_frame`, .`eh_frame_hdr`) for framehop.

use crate::error::Result;
use crate::FramehopSectionData;
use crate::{is_python_module, path_to_name, ModuleInfoRecord, ModuleSource};
use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Information about a loaded module/DSO in the target process.
///
/// Each `ModuleInfo` represents a single memory mapping (not a whole library).
/// Multiple `ModuleInfo` entries may share the same path but have different
/// `avma_range`, `base_avma`, and `base_svma` values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleInfo {
    /// Module name (e.g., "libpython3.12.so.1.0")
    pub name: String,

    /// Full path to the module file
    pub path: PathBuf,

    /// Address range in process memory (AVMA - Actual Virtual Memory Address)
    pub avma_range: Range<u64>,

    /// Base address for relocation calculations.
    /// Per-mapping: `base_avma = avma_start - file_off_start`.
    pub base_avma: u64,

    /// Per-mapping base SVMA from the matched PT_LOAD segment.
    /// `base_svma = seg.p_vaddr - seg.p_offset` for the PT_LOAD backing this mapping.
    /// Satisfies framehop's invariant: `AVMA - base_avma == SVMA - base_svma`.
    pub base_svma: u64,

    /// File offset corresponding to `avma_range.start`.
    pub file_off_start: u64,

    /// Whether this is the Python runtime module
    pub is_python: bool,

    /// Whether this mapping has executable permissions (from /proc/pid/maps)
    pub is_executable: bool,

    /// ELF section information for framehop (loaded lazily)
    pub section_info: Option<ElfSectionInfo>,
}

impl ModuleInfoRecord for ModuleInfo {
    fn avma_range(&self) -> &Range<u64> {
        &self.avma_range
    }

    fn is_python(&self) -> bool {
        self.is_python
    }
}

pub use chronon_process::elf::LoadSegment;

/// ELF section addresses and data needed for DWARF unwinding.
///
/// The `eh_frame` and `eh_frame_hdr` fields are wrapped in `Arc` to enable
/// cheap cloning when sharing section info between multiple memory mappings
/// of the same library. This avoids redundant allocations (typical `eh_frame`
/// is 50-200KB, so sharing is significant).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElfSectionInfo {
    /// Base stated virtual address (from ELF headers, first PT_LOAD page-aligned)
    pub base_svma: u64,

    /// .text section range (SVMA)
    pub text_svma: Option<Range<u64>>,

    /// .`eh_frame` section address (SVMA)
    pub eh_frame_svma: Option<u64>,

    /// .`eh_frame` section data (Arc-wrapped for zero-copy sharing across modules)
    pub eh_frame: Option<Arc<[u8]>>,

    /// .`eh_frame_hdr` section address (SVMA)
    pub eh_frame_hdr_svma: Option<u64>,

    /// .`eh_frame_hdr` section data (Arc-wrapped for zero-copy sharing across modules)
    pub eh_frame_hdr: Option<Arc<[u8]>>,

    /// .got section range (SVMA) - needed for some DWARF expressions
    pub got_svma: Option<Range<u64>>,

    /// PT_LOAD segments sorted by file offset.
    /// Used to compute per-mapping base_svma from file offsets.
    pub load_segments: Vec<LoadSegment>,
}

/// Manages loaded modules for a target process.
///
/// Parses `/proc/[pid]/maps` to discover modules and loads their DWARF
/// unwind information for use with framehop.
///
/// Supports polling-based change detection via `check_for_changes()` which
/// monitors the tail of the `link_map` chain for new library loads.
pub struct ModuleManager {
    /// Target process ID
    pid: i32,

    /// Loaded modules
    modules: Vec<ModuleInfo>,

    /// Generation counter for cache invalidation
    generation: u64,

    /// Cached module data by path
    elf_cache: HashMap<PathBuf, ElfSectionInfo>,

    /// Address of the last `link_map` entry (the one with `l_next == NULL`).
    /// When a new library is loaded, glibc appends it after this entry,
    /// so its `l_next` becomes non-NULL — that's how we detect changes.
    last_link_map_tail: u64,
}

/// Minimal reader interface for Linux linker map polling.
pub trait LinkMapReader {
    fn is_consistent(&self) -> bool;
    /// Read `l_next` from the `link_map` entry at `addr`. Returns the `l_next` pointer.
    fn read_link_map_next(&self, addr: u64) -> Option<u64>;
    /// Walk the chain and return the address of the tail entry (`l_next == NULL`).
    fn link_map_tail(&self) -> Option<u64>;
}

impl ModuleManager {
    /// Create a new module manager for the given process.
    #[must_use]
    pub fn new(pid: i32) -> Self {
        Self {
            pid,
            modules: Vec::new(),
            generation: 0,
            elf_cache: HashMap::new(),
            last_link_map_tail: 0,
        }
    }

    /// Create a module manager with pre-populated modules (for testing).
    #[cfg(test)]
    #[must_use]
    pub fn with_modules(modules: Vec<ModuleInfo>) -> Self {
        Self {
            pid: -1,
            modules,
            generation: 1,
            elf_cache: HashMap::new(),
            last_link_map_tail: 0,
        }
    }

    /// Check if libraries may have changed by checking the tail of the `link_map` chain.
    ///
    /// We store the address of the last entry in the chain (whose `l_next` is NULL).
    /// When glibc loads a new library, it appends after this entry, making its
    /// `l_next` non-NULL. This is a single read to detect changes.
    ///
    /// Returns `true` if a refresh is needed (libraries may have changed).
    /// Returns `false` if no change detected or if the linker is in an inconsistent
    /// state (dlopen/dlclose in progress).
    pub fn check_for_changes<R: LinkMapReader>(&mut self, r_debug_reader: Option<&R>) -> bool {
        let Some(reader) = r_debug_reader else {
            return false;
        };

        // Don't refresh if linker is in the middle of loading/unloading
        if !reader.is_consistent() {
            return false;
        }

        if self.last_link_map_tail == 0 {
            // First time: find the tail
            if let Some(tail) = reader.link_map_tail() {
                self.last_link_map_tail = tail;
            }
            return false;
        }

        // Check if the old tail's l_next is no longer NULL.
        // If the old tail cannot be read anymore, force a refresh:
        // this commonly happens when the previous tail was unloaded.
        match reader.read_link_map_next(self.last_link_map_tail) {
            Some(0) => false,
            Some(_) => {
                // New library appended — update tail to the new end
                if let Some(new_tail) = reader.link_map_tail() {
                    self.last_link_map_tail = new_tail;
                }
                true
            }
            None => true,
        }
    }

    /// Update the cached tail pointer after a successful refresh.
    ///
    /// Call this after `refresh()` to update the change detection baseline.
    pub fn update_link_map_tail<R: LinkMapReader>(&mut self, r_debug_reader: Option<&R>) {
        if let Some(reader) = r_debug_reader {
            if let Some(tail) = reader.link_map_tail() {
                self.last_link_map_tail = tail;
            }
        }
    }

    /// Get the current generation (incremented on each refresh).
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Refresh modules from /proc/[pid]/maps.
    ///
    /// Returns true if modules changed.
    ///
    /// # Errors
    /// Returns an error if reading /proc/[pid]/maps fails.
    #[tracing::instrument(name = "Refresh /proc maps modules", level = "debug", skip(self))]
    pub fn refresh(&mut self) -> Result<bool> {
        let maps_path = format!("/proc/{}/maps", self.pid);
        let content = std::fs::read_to_string(&maps_path)?;

        let mut new_modules = Self::parse_maps(&content);
        preserve_existing_section_info(&self.modules, &mut new_modules);
        let changed = new_modules.len() != self.modules.len()
            || new_modules
                .iter()
                .zip(self.modules.iter())
                .any(|(a, b)| a.path != b.path || a.avma_range != b.avma_range);

        if changed {
            self.modules = new_modules;
            self.generation += 1;
        }

        Ok(changed)
    }

    /// Parse /proc/[pid]/maps content into `ModuleInfo` entries.
    ///
    /// Each mapping line becomes a separate `ModuleInfo` entry. We don't merge
    /// mappings because non-contiguous mappings (common with PIE executables)
    /// would create incorrect address ranges that overlap with other libraries.
    fn parse_maps(content: &str) -> Vec<ModuleInfo> {
        let mut modules: Vec<ModuleInfo> = Vec::new();

        for line in content.lines() {
            if let Some(module) = Self::parse_maps_line(line) {
                modules.push(module);
            }
        }

        modules
    }

    /// Parse a single line from /proc/[pid]/maps.
    fn parse_maps_line(line: &str) -> Option<ModuleInfo> {
        // Format: address perms offset dev inode pathname
        // Example: 7f1234560000-7f1234570000 r-xp 00001000 08:01 12345 /lib/x86_64-linux-gnu/libc.so.6

        let mut parts = line.split_whitespace();
        let addr_range = parts.next()?;
        let perms = parts.next()?;
        let offset = parts.next()?;
        let _dev = parts.next()?;
        let _inode = parts.next()?;
        let path = parts.next()?;

        if path.starts_with('[') || path.is_empty() {
            return None;
        }

        if !perms.contains('x') && !perms.contains('r') {
            return None;
        }

        let mut addr_parts = addr_range.split('-');
        let start = u64::from_str_radix(addr_parts.next()?, 16).ok()?;
        let end = u64::from_str_radix(addr_parts.next()?, 16).ok()?;
        let file_offset = u64::from_str_radix(offset, 16).ok()?;

        let path_buf = PathBuf::from(path);
        let name = path_to_name(&path_buf);
        let is_python = is_python_module(&name);
        let base_avma = start.saturating_sub(file_offset);
        let is_executable = perms.contains('x');

        Some(ModuleInfo {
            name,
            path: path_buf,
            avma_range: start..end,
            base_avma,
            base_svma: 0, // computed later after ELF is loaded
            file_off_start: file_offset,
            is_python,
            is_executable,
            section_info: None,
        })
    }

    /// Compute per-mapping base_svma for all modules.
    ///
    /// For each module, matches its `file_off_start` to a PT_LOAD segment
    /// and sets `base_svma = seg.p_vaddr - seg.p_offset`. This ensures
    /// framehop's invariant holds per-mapping even for non-uniform PT_LOAD bias.
    fn compute_mapping_bases(&mut self) {
        // Build lookup: path -> load_segments (cloned to avoid borrow conflict)
        let mut segments_by_path: HashMap<PathBuf, Vec<LoadSegment>> = HashMap::new();
        for module in &self.modules {
            if let Some(ref info) = module.section_info {
                segments_by_path
                    .entry(module.path.clone())
                    .or_insert_with(|| info.load_segments.clone());
            }
        }

        for module in &mut self.modules {
            if let Some(segments) = segments_by_path.get(&module.path) {
                if let Some(seg) = chronon_process::elf::find_load_segment_for_file_offset(
                    segments,
                    module.file_off_start,
                ) {
                    module.base_svma = seg.p_vaddr - seg.p_offset;
                } else if let Some(ref info) = module.section_info {
                    // Fallback to global base_svma
                    module.base_svma = info.base_svma;
                }
            }
        }
    }

    /// Load ELF sections needed for DWARF unwinding.
    #[tracing::instrument(name = "Load ELF unwind sections", level = "debug", skip(self))]
    fn load_elf_sections(&mut self, path: &Path) -> Result<ElfSectionInfo> {
        if let Some(cached) = self.elf_cache.get(path) {
            return Ok(cached.clone());
        }

        let section_info = super::elf_loader::load_elf_sections_from_path(path)?;
        self.elf_cache
            .insert(path.to_path_buf(), section_info.clone());
        Ok(section_info)
    }

    fn ensure_section_info_loaded(&mut self) {
        let pending_paths: Vec<PathBuf> = self
            .modules
            .iter()
            .filter(|module| module.section_info.is_none())
            .map(|module| module.path.clone())
            .collect();

        let mut loaded = HashMap::new();
        for path in pending_paths {
            let section_info = self.load_elf_sections(&path).ok();
            loaded.entry(path).or_insert(section_info);
        }

        for module in &mut self.modules {
            if module.section_info.is_none() {
                if let Some(Some(section_info)) = loaded.get(&module.path) {
                    module.section_info = Some(section_info.clone());
                }
            }
        }

        self.compute_mapping_bases();
    }

    /// Build framehop modules from loaded module information.
    ///
    /// Creates one framehop Module per `/proc/[pid]/maps` mapping, where each Module
    /// gets its own tight `avma_range` and per-mapping `base_avma`/`base_svma`.
    ///
    /// Each mapping's bases are computed to satisfy framehop's invariant:
    ///   `AVMA - base_avma == SVMA - base_svma`
    /// where:
    ///   `base_avma = avma_start - file_off_start`
    ///   `base_svma = seg.p_vaddr - seg.p_offset` (matched PT_LOAD segment)
    ///
    /// Section data (.eh_frame, etc.) is shared across all mappings of the same
    /// library via Arc-wrapped buffers.
    #[tracing::instrument(name = "Build framehop module list", level = "debug", skip(self))]
    pub fn build_framehop_modules(&mut self) -> Vec<framehop::Module<FramehopSectionData>> {
        self.ensure_section_info_loaded();

        // Build lookup: path -> ElfSectionInfo (from whichever mapping has it)
        let mut section_info_by_path: HashMap<&PathBuf, &ElfSectionInfo> = HashMap::new();
        for module in &self.modules {
            if let Some(ref info) = module.section_info {
                section_info_by_path.entry(&module.path).or_insert(info);
            }
        }

        // Create one framehop Module per mapping with per-mapping bases
        self.modules
            .iter()
            .filter_map(|module| {
                // Only create modules for paths that have section info
                let section_info = section_info_by_path.get(&module.path)?;

                // Create a ModuleInfo with this mapping's own avma_range and bases
                let module_for_framehop = ModuleInfo {
                    name: module.name.clone(),
                    path: module.path.clone(),
                    avma_range: module.avma_range.clone(),
                    base_avma: module.base_avma,
                    base_svma: module.base_svma,
                    file_off_start: module.file_off_start,
                    is_python: module.is_python,
                    is_executable: module.is_executable,
                    section_info: Some((*section_info).clone()),
                };

                super::elf_loader::module_to_framehop(&module_for_framehop)
            })
            .collect()
    }
}

/// Implement `ModuleSource` trait for generic module lookup.
///
/// This allows `ModuleManager` to be used with generic functions that work
/// with any module source (live processes or core files).
impl ModuleSource for ModuleManager {
    type Module = ModuleInfo;

    fn modules(&self) -> &[ModuleInfo] {
        &self.modules
    }
}

fn preserve_existing_section_info(previous: &[ModuleInfo], new_modules: &mut [ModuleInfo]) {
    let mut preserved: HashMap<(&Path, u64, u64, u64), _> = HashMap::new();
    for module in previous {
        if let Some(section_info) = module.section_info.clone() {
            preserved.insert(
                (
                    &module.path,
                    module.avma_range.start,
                    module.avma_range.end,
                    module.base_avma,
                ),
                (module.base_svma, section_info),
            );
        }
    }

    for module in new_modules {
        if module.section_info.is_none() {
            let key: (&Path, u64, u64, u64) = (
                &module.path,
                module.avma_range.start,
                module.avma_range.end,
                module.base_avma,
            );
            if let Some((base_svma, section_info)) = preserved.remove(&key) {
                module.base_svma = base_svma;
                module.section_info = Some(section_info);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_maps_line() {
        // Test executable mapping
        let line =
            "7f1234560000-7f1234570000 r-xp 00001000 08:01 12345 /lib/x86_64-linux-gnu/libc.so.6";
        let module = ModuleManager::parse_maps_line(line).unwrap();
        let expected = ModuleInfo {
            name: "libc.so.6".to_string(),
            path: PathBuf::from("/lib/x86_64-linux-gnu/libc.so.6"),
            avma_range: 0x7f12_3456_0000..0x7f12_3457_0000,
            base_avma: 0x7f12_3455_f000, // start - offset = 0x7f1234560000 - 0x1000
            base_svma: 0,
            file_off_start: 0x1000,
            is_python: false,
            is_executable: true,
            section_info: None,
        };
        assert_eq!(module, expected);

        // Test Python module
        let line =
            "7f5678900000-7f5678a00000 r-xp 00000000 08:01 12345 /usr/lib/libpython3.12.so.1.0";
        let module = ModuleManager::parse_maps_line(line).unwrap();
        let expected = ModuleInfo {
            name: "libpython3.12.so.1.0".to_string(),
            path: PathBuf::from("/usr/lib/libpython3.12.so.1.0"),
            avma_range: 0x7f56_7890_0000..0x7f56_78a0_0000,
            base_avma: 0x7f56_7890_0000, // offset is 0
            base_svma: 0,
            file_off_start: 0,
            is_python: true,
            is_executable: true,
            section_info: None,
        };
        assert_eq!(module, expected);

        // Test anonymous mapping (should be skipped)
        let line = "7f9999900000-7f9999a00000 r-xp 00000000 00:00 0 [heap]";
        assert!(ModuleManager::parse_maps_line(line).is_none());
    }

    #[test]
    fn test_parse_maps_multiple_segments() {
        // Test parsing multiple segments from the same library
        // This simulates a typical shared library with multiple mappings

        // Real-world example: libpython3.13.so.1.0 segments
        // Note: all segments calculate the same base_avma (start - file_offset)
        let lines = [
            "7fbecf400000-7fbecf43a000 r--p 00000000 00:1d 4526268 /usr/lib/libpython3.13.so.1.0",
            "7fbecf43a000-7fbecf703000 r-xp 0003a000 00:1d 4526268 /usr/lib/libpython3.13.so.1.0",
            "7fbecf703000-7fbecf862000 r--p 00303000 00:1d 4526268 /usr/lib/libpython3.13.so.1.0",
            "7fbecf862000-7fbecf8b0000 r--p 00462000 00:1d 4526268 /usr/lib/libpython3.13.so.1.0",
            "7fbecf8b0000-7fbecf930000 rw-p 004b0000 00:1d 4526268 /usr/lib/libpython3.13.so.1.0",
        ];

        let modules: Vec<_> = lines
            .iter()
            .filter_map(|l| ModuleManager::parse_maps_line(l))
            .collect();
        assert_eq!(modules.len(), 5);

        // All should have the same base_avma
        let expected_base = 0x7fbe_cf40_0000_u64; // First segment start (offset 0)
        for module in &modules {
            assert_eq!(
                module.base_avma, expected_base,
                "All segments should calculate same base_avma: segment at {:x} has base {:x}",
                module.avma_range.start, module.base_avma
            );
        }

        // Check the ranges are correct
        assert_eq!(modules[0].avma_range, 0x7fbe_cf40_0000..0x7fbe_cf43_a000);
        assert_eq!(modules[1].avma_range, 0x7fbe_cf43_a000..0x7fbe_cf70_3000);
        assert_eq!(modules[4].avma_range, 0x7fbe_cf8b_0000..0x7fbe_cf93_0000);

        // All should have same path
        let path = PathBuf::from("/usr/lib/libpython3.13.so.1.0");
        for module in &modules {
            assert_eq!(module.path, path);
        }
    }

    #[test]
    fn test_parse_maps_with_gap() {
        // Test segments with a gap between them (non-contiguous mappings)
        // This validates the per-mapping approach: each mapping should produce
        // its own Module with a tight avma_range, and no range should span the gap.

        // Simulated library with a gap between segments
        let lines = [
            "7f0000000000-7f0000010000 r--p 00000000 08:01 12345 /lib/libtest.so",
            "7f0000010000-7f0000020000 r-xp 00010000 08:01 12345 /lib/libtest.so",
            // Gap: 7f0000020000-7f0000030000 is unmapped (could have another library!)
            "7f0000030000-7f0000040000 r--p 00030000 08:01 12345 /lib/libtest.so",
        ];

        let modules: Vec<_> = lines
            .iter()
            .filter_map(|l| ModuleManager::parse_maps_line(l))
            .collect();
        assert_eq!(modules.len(), 3);

        // All should have the same base_avma despite the gap
        let expected_base = 0x7f00_0000_0000_u64;
        for module in &modules {
            assert_eq!(
                module.base_avma, expected_base,
                "Segments with gap should still have same base_avma"
            );
        }

        // Each module should have its own tight avma_range (no gap spanning)
        assert_eq!(modules[0].avma_range, 0x7f00_0000_0000..0x7f00_0001_0000);
        assert_eq!(modules[1].avma_range, 0x7f00_0001_0000..0x7f00_0002_0000);
        assert_eq!(modules[2].avma_range, 0x7f00_0003_0000..0x7f00_0004_0000);

        // Verify that no single module's range spans the gap
        // The gap is 0x7f0000020000..0x7f0000030000
        let gap_start = 0x7f00_0002_0000_u64;
        let gap_end = 0x7f00_0003_0000_u64;
        for module in &modules {
            // But we need to be more precise: no module should SPAN the gap (start before, end after)
            let spans_gap = module.avma_range.start < gap_start && module.avma_range.end > gap_end;
            assert!(
                !spans_gap,
                "Module range {:x}..{:x} should not span gap {:x}..{:x}",
                module.avma_range.start, module.avma_range.end, gap_start, gap_end
            );
            // Each module's range should be entirely outside the gap, or at its boundaries
            let outside_gap =
                module.avma_range.end <= gap_start || module.avma_range.start >= gap_end;
            assert!(
                outside_gap,
                "Module range {:x}..{:x} should not overlap with gap {:x}..{:x}",
                module.avma_range.start, module.avma_range.end, gap_start, gap_end
            );
        }
    }

    /// Create a fake `ElfSectionInfo` for testing.
    fn fake_section_info() -> ElfSectionInfo {
        ElfSectionInfo {
            base_svma: 0,
            text_svma: Some(0x1000..0x2000),
            eh_frame_svma: Some(0x3000),
            eh_frame: Some(Arc::from(vec![0u8; 64])),
            eh_frame_hdr_svma: Some(0x3100),
            eh_frame_hdr: Some(Arc::from(vec![0u8; 32])),
            got_svma: Some(0x4000..0x4100),
            load_segments: vec![LoadSegment {
                p_offset: 0,
                p_filesz: 0x5000,
                p_memsz: 0x5000,
                p_vaddr: 0,
                p_flags: 0x5, // PF_R | PF_X
            }],
        }
    }

    #[test]
    fn test_build_framehop_one_module_per_mapping() {
        // A library with 3 contiguous mappings should produce 3 framehop modules,
        // not 1 merged module.
        let modules = vec![
            ModuleInfo {
                name: "libfoo.so".into(),
                path: PathBuf::from("/lib/libfoo.so"),
                avma_range: 0x1000..0x2000,
                base_avma: 0x1000,
                base_svma: 0,
                file_off_start: 0,
                is_python: false,
                is_executable: true,
                section_info: Some(fake_section_info()),
            },
            ModuleInfo {
                name: "libfoo.so".into(),
                path: PathBuf::from("/lib/libfoo.so"),
                avma_range: 0x2000..0x3000,
                base_avma: 0x1000,
                base_svma: 0,
                file_off_start: 0x1000,
                is_python: false,
                is_executable: true,
                section_info: None,
            },
            ModuleInfo {
                name: "libfoo.so".into(),
                path: PathBuf::from("/lib/libfoo.so"),
                avma_range: 0x3000..0x4000,
                base_avma: 0x1000,
                base_svma: 0,
                file_off_start: 0x2000,
                is_python: false,
                is_executable: true,
                section_info: None,
            },
        ];

        let mut mgr = ModuleManager::with_modules(modules);
        let fh_modules = mgr.build_framehop_modules();

        assert_eq!(
            fh_modules.len(),
            3,
            "Should produce one framehop module per mapping"
        );

        // Each module should have its own tight avma_range
        assert_eq!(fh_modules[0].avma_range(), (0x1000..0x2000));
        assert_eq!(fh_modules[1].avma_range(), (0x2000..0x3000));
        assert_eq!(fh_modules[2].avma_range(), (0x3000..0x4000));

        // All should share the same base_avma
        for m in &fh_modules {
            assert_eq!(m.base_avma(), 0x1000);
        }
    }

    #[test]
    fn test_build_framehop_other_lib_in_gap_no_overlap() {
        // Library A has mappings at 0x1000..0x2000 and 0x4000..0x5000 (gap: 0x2000..0x4000).
        // Library B is loaded in the gap at 0x2000..0x3000.
        // No framehop module from A should overlap with B's range.
        let modules = vec![
            ModuleInfo {
                name: "libA.so".into(),
                path: PathBuf::from("/lib/libA.so"),
                avma_range: 0x1000..0x2000,
                base_avma: 0x1000,
                base_svma: 0,
                file_off_start: 0,
                is_python: false,
                is_executable: true,
                section_info: Some(fake_section_info()),
            },
            ModuleInfo {
                name: "libB.so".into(),
                path: PathBuf::from("/lib/libB.so"),
                avma_range: 0x2000..0x3000,
                base_avma: 0x2000,
                base_svma: 0,
                file_off_start: 0,
                is_python: false,
                is_executable: true,
                section_info: Some(fake_section_info()),
            },
            ModuleInfo {
                name: "libA.so".into(),
                path: PathBuf::from("/lib/libA.so"),
                avma_range: 0x4000..0x5000,
                base_avma: 0x1000,
                base_svma: 0,
                file_off_start: 0x3000,
                is_python: false,
                is_executable: true,
                section_info: None,
            },
        ];

        let mut mgr = ModuleManager::with_modules(modules);
        let fh_modules = mgr.build_framehop_modules();

        assert_eq!(
            fh_modules.len(),
            3,
            "Should be 3 modules: 2 for libA, 1 for libB"
        );

        // Collect ranges and sort
        let mut ranges: Vec<_> = fh_modules.iter().map(|m| m.avma_range().clone()).collect();
        ranges.sort_by_key(|r| r.start);

        // No range should overlap with any other
        for pair in ranges.windows(2) {
            assert!(
                pair[0].end <= pair[1].start,
                "Ranges overlap: {:?} and {:?}",
                pair[0],
                pair[1],
            );
        }

        // libB's module should be exactly 0x2000..0x3000
        let lib_b: Vec<_> = fh_modules
            .iter()
            .filter(|m| m.name() == "libB.so")
            .collect();
        assert_eq!(lib_b.len(), 1);
        assert_eq!(lib_b[0].avma_range(), (0x2000..0x3000));
    }

    #[test]
    fn test_build_framehop_no_section_info_skips_library() {
        // A library where NO mapping has section_info should produce 0 modules.
        let modules = vec![
            ModuleInfo {
                name: "libnosections.so".into(),
                path: PathBuf::from("/lib/libnosections.so"),
                avma_range: 0x1000..0x2000,
                base_avma: 0x1000,
                base_svma: 0,
                file_off_start: 0,
                is_python: false,
                is_executable: true,
                section_info: None,
            },
            ModuleInfo {
                name: "libnosections.so".into(),
                path: PathBuf::from("/lib/libnosections.so"),
                avma_range: 0x2000..0x3000,
                base_avma: 0x1000,
                base_svma: 0,
                file_off_start: 0x1000,
                is_python: false,
                is_executable: true,
                section_info: None,
            },
        ];

        let mut mgr = ModuleManager::with_modules(modules);
        let fh_modules = mgr.build_framehop_modules();

        assert_eq!(fh_modules.len(), 0, "No section_info anywhere = no modules");
    }

    #[test]
    fn test_build_framehop_multiple_libraries() {
        // Two different libraries, each with 2 mappings. Should produce 4 modules total.
        let modules = vec![
            ModuleInfo {
                name: "libA.so".into(),
                path: PathBuf::from("/lib/libA.so"),
                avma_range: 0x1000..0x2000,
                base_avma: 0x1000,
                base_svma: 0,
                file_off_start: 0,
                is_python: false,
                is_executable: true,
                section_info: Some(fake_section_info()),
            },
            ModuleInfo {
                name: "libA.so".into(),
                path: PathBuf::from("/lib/libA.so"),
                avma_range: 0x2000..0x3000,
                base_avma: 0x1000,
                base_svma: 0,
                file_off_start: 0x1000,
                is_python: false,
                is_executable: true,
                section_info: None,
            },
            ModuleInfo {
                name: "libB.so".into(),
                path: PathBuf::from("/lib/libB.so"),
                avma_range: 0x5000..0x6000,
                base_avma: 0x5000,
                base_svma: 0,
                file_off_start: 0,
                is_python: false,
                is_executable: true,
                section_info: Some(fake_section_info()),
            },
            ModuleInfo {
                name: "libB.so".into(),
                path: PathBuf::from("/lib/libB.so"),
                avma_range: 0x6000..0x7000,
                base_avma: 0x5000,
                base_svma: 0,
                file_off_start: 0x1000,
                is_python: false,
                is_executable: true,
                section_info: None,
            },
        ];

        let mut mgr = ModuleManager::with_modules(modules);
        let fh_modules = mgr.build_framehop_modules();

        assert_eq!(fh_modules.len(), 4);

        let lib_a: Vec<_> = fh_modules
            .iter()
            .filter(|m| m.name() == "libA.so")
            .collect();
        let lib_b: Vec<_> = fh_modules
            .iter()
            .filter(|m| m.name() == "libB.so")
            .collect();
        assert_eq!(lib_a.len(), 2);
        assert_eq!(lib_b.len(), 2);

        for m in &lib_a {
            assert_eq!(m.base_avma(), 0x1000);
        }
        for m in &lib_b {
            assert_eq!(m.base_avma(), 0x5000);
        }
    }

    struct MockLinkMapReader {
        consistent: bool,
        tail: Option<u64>,
        next_for_tail: Option<u64>,
        next_read_succeeds: bool,
    }

    impl LinkMapReader for MockLinkMapReader {
        fn is_consistent(&self) -> bool {
            self.consistent
        }

        fn read_link_map_next(&self, _addr: u64) -> Option<u64> {
            if self.next_read_succeeds {
                self.next_for_tail
            } else {
                None
            }
        }

        fn link_map_tail(&self) -> Option<u64> {
            self.tail
        }
    }

    #[test]
    fn test_check_for_changes_forces_refresh_when_old_tail_unreadable() {
        let mut mgr = ModuleManager::new(123);

        // First call seeds the initial tail baseline.
        let seed_reader = MockLinkMapReader {
            consistent: true,
            tail: Some(0x1000),
            next_for_tail: Some(0),
            next_read_succeeds: true,
        };
        assert!(!mgr.check_for_changes(Some(&seed_reader)));

        // If the old tail can no longer be read (e.g. unloaded/unmapped),
        // we must force refresh to avoid getting stuck on stale baseline.
        let unreadable_tail_reader = MockLinkMapReader {
            consistent: true,
            tail: Some(0x2000),
            next_for_tail: Some(0),
            next_read_succeeds: false,
        };
        assert!(mgr.check_for_changes(Some(&unreadable_tail_reader)));
    }

    #[test]
    fn test_check_for_changes_detects_append_when_old_tail_has_next() {
        let mut mgr = ModuleManager::new(123);
        let seed_reader = MockLinkMapReader {
            consistent: true,
            tail: Some(0x1000),
            next_for_tail: Some(0),
            next_read_succeeds: true,
        };
        assert!(!mgr.check_for_changes(Some(&seed_reader)));

        let append_reader = MockLinkMapReader {
            consistent: true,
            tail: Some(0x3000),
            next_for_tail: Some(0x2000),
            next_read_succeeds: true,
        };
        assert!(mgr.check_for_changes(Some(&append_reader)));
    }
}
