//! Module loading and ELF section extraction for native stack unwinding.
//!
//! This module parses `/proc/[pid]/maps` to discover loaded libraries and
//! extracts DWARF unwind information (.`eh_frame`, .`eh_frame_hdr`) for framehop.

use super::types::{ElfSectionInfo, ModuleInfo};
use crate::error::Result;
use crate::FramehopSectionData;
#[cfg(test)]
use crate::ModuleImageBase;
use crate::{is_python_module, path_to_name, ModuleSource};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Manages loaded modules for a target process.
///
/// Parses `/proc/[pid]/maps` to discover modules and loads their DWARF
/// unwind information for use with framehop.
///
/// Supports polling-based change detection via `check_for_changes()` which
/// monitors the tail of the `link_map` chain for new library loads.
pub struct ModuleManager {
    pid: i32,
    modules: Vec<ModuleInfo>,
    generation: u64,
    elf_cache: HashMap<PathBuf, ElfSectionInfo>,

    /// Address of the last `link_map` entry (the one with `l_next == NULL`).
    /// When a new library is loaded, glibc appends it after this entry,
    /// so its `l_next` becomes non-NULL — that's how we detect changes.
    last_link_map_tail: u64,

    /// Whether we've detected a change that still needs a successful
    /// `/proc/<pid>/maps` refresh before we can safely clear the signal.
    refresh_pending: bool,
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
            refresh_pending: false,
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
            refresh_pending: false,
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
            tracing::trace!(
                target: "chronon::native::modules",
                "linker state inconsistent or unreadable; skipping module refresh"
            );
            return false;
        }

        if self.refresh_pending {
            return true;
        }

        if self.last_link_map_tail == 0 {
            // First time: find the tail
            if let Some(tail) = reader.link_map_tail() {
                self.last_link_map_tail = tail;
            }
            return false;
        }

        // Check if the old tail's l_next is no longer NULL.
        // If the old tail can no longer be read, try to re-anchor using a
        // fresh walk from the head. If the whole chain is unreadable, reset
        // the baseline but force one refresh so the unwinder drops any stale
        // /proc/<pid>/maps snapshot immediately. Detected changes stay pending
        // until `update_link_map_tail()` runs after a successful refresh.
        match reader.read_link_map_next(self.last_link_map_tail) {
            Some(0) => false,
            Some(_) => {
                self.refresh_pending = true;
                true
            }
            None => match reader.link_map_tail() {
                Some(new_tail) if new_tail != self.last_link_map_tail => {
                    self.refresh_pending = true;
                    true
                }
                Some(_) => false,
                None => {
                    self.last_link_map_tail = 0;
                    self.refresh_pending = true;
                    true
                }
            },
        }
    }

    /// Update the cached tail pointer after a successful refresh.
    ///
    /// Call this after `refresh()` to update the change detection baseline.
    pub fn update_link_map_tail<R: LinkMapReader>(&mut self, r_debug_reader: Option<&R>) {
        self.refresh_pending = false;
        if let Some(reader) = r_debug_reader {
            if let Some(tail) = reader.link_map_tail() {
                self.last_link_map_tail = tail;
            } else {
                self.last_link_map_tail = 0;
            }
        } else {
            self.last_link_map_tail = 0;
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
    pub fn refresh(&mut self) -> Result<bool> {
        let maps_path = format!("/proc/{}/maps", self.pid);
        let content = std::fs::read_to_string(&maps_path)?;

        let mut new_modules = Self::parse_maps(&content);
        preserve_existing_section_info(&self.modules, &mut new_modules);
        let changed = new_modules.len() != self.modules.len()
            || new_modules.iter().zip(self.modules.iter()).any(|(a, b)| {
                a.path != b.path
                    || a.avma_range != b.avma_range
                    || a.file_off_start != b.file_off_start
                    || a.is_executable != b.is_executable
            });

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
        let is_executable = perms.contains('x');

        Some(ModuleInfo {
            name,
            path: path_buf,
            avma_range: start..end,
            image_base: None,
            file_off_start: file_offset,
            is_python,
            is_executable,
            section_info: None,
        })
    }

    /// Compute image-wide bases for all loaded mappings.
    ///
    /// Each mapping keeps its own `avma_range`, but the resolved image base is
    /// shared across mappings of the same object when correlation succeeds.
    fn compute_mapping_bases(&mut self) {
        for module in &mut self.modules {
            let Some(ref info) = module.section_info else {
                continue;
            };

            let layout = super::elf_loader::ElfImageLayout::new(info);
            module.image_base = layout
                .resolve_mapping(
                    module.file_off_start,
                    module.avma_range.start,
                    module.mapping_span(),
                )
                .map(|resolved| resolved.image_base);
        }
    }

    /// Load ELF sections needed for DWARF unwinding.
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
        let pending_paths: HashSet<PathBuf> = self
            .modules
            .iter()
            .filter(|module| module.section_info.is_none())
            .map(|module| module.path.clone())
            .collect();

        let mut loaded = HashMap::new();
        for path in pending_paths {
            let section_info = self.load_elf_sections(&path).ok();
            loaded.insert(path, section_info);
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

    /// Build framehop modules from loaded executable module mappings.
    ///
    /// Creates one framehop Module per executable `/proc/[pid]/maps` mapping
    /// with a tight `avma_range` and a resolved image base.
    ///
    /// Section data (.eh_frame, etc.) is shared across all mappings of the same
    /// library via Arc-wrapped buffers.
    pub fn build_framehop_modules(&mut self) -> Vec<framehop::Module<FramehopSectionData>> {
        self.ensure_section_info_loaded();

        let mut section_info_by_path: HashMap<&PathBuf, &ElfSectionInfo> = HashMap::new();
        for module in &self.modules {
            if let Some(ref info) = module.section_info {
                section_info_by_path.entry(&module.path).or_insert(info);
            }
        }

        self.modules
            .iter()
            .filter(|module| module.is_executable)
            .filter_map(|module| {
                let section_info = section_info_by_path.get(&module.path)?;
                super::elf_loader::module_to_framehop_with_section_info(module, section_info)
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
                    module.file_off_start,
                ),
                section_info,
            );
        }
    }

    for module in new_modules {
        if module.section_info.is_none() {
            let key: (&Path, u64, u64, u64) = (
                &module.path,
                module.avma_range.start,
                module.avma_range.end,
                module.file_off_start,
            );
            if let Some(section_info) = preserved.remove(&key) {
                module.section_info = Some(section_info);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::linux::test_fixtures::{
        fake_exec_section_info, fake_hard_case_section_info, fake_underflow_section_info,
    };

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
            image_base: None,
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
            image_base: None,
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
        // Parsing should keep tight mapping ranges and leave image-base
        // resolution for the ELF correlation step.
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

        for module in &modules {
            assert_eq!(
                module.image_base, None,
                "parse_maps_line should not guess image bases before ELF correlation"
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

        for module in &modules {
            assert_eq!(module.image_base, None);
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

    #[test]
    fn test_build_framehop_one_module_per_mapping() {
        // A library with 3 contiguous mappings should produce 3 framehop modules,
        // not 1 merged module.
        let modules = vec![
            ModuleInfo {
                name: "libfoo.so".into(),
                path: PathBuf::from("/lib/libfoo.so"),
                avma_range: 0x1000..0x2000,
                image_base: Some(ModuleImageBase::new(0x1000, 0)),
                file_off_start: 0,
                is_python: false,
                is_executable: true,
                section_info: Some(fake_exec_section_info()),
            },
            ModuleInfo {
                name: "libfoo.so".into(),
                path: PathBuf::from("/lib/libfoo.so"),
                avma_range: 0x2000..0x3000,
                image_base: Some(ModuleImageBase::new(0x1000, 0)),
                file_off_start: 0x1000,
                is_python: false,
                is_executable: true,
                section_info: None,
            },
            ModuleInfo {
                name: "libfoo.so".into(),
                path: PathBuf::from("/lib/libfoo.so"),
                avma_range: 0x3000..0x4000,
                image_base: Some(ModuleImageBase::new(0x1000, 0)),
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
                image_base: Some(ModuleImageBase::new(0x1000, 0)),
                file_off_start: 0,
                is_python: false,
                is_executable: true,
                section_info: Some(fake_exec_section_info()),
            },
            ModuleInfo {
                name: "libB.so".into(),
                path: PathBuf::from("/lib/libB.so"),
                avma_range: 0x2000..0x3000,
                image_base: Some(ModuleImageBase::new(0x2000, 0)),
                file_off_start: 0,
                is_python: false,
                is_executable: true,
                section_info: Some(fake_exec_section_info()),
            },
            ModuleInfo {
                name: "libA.so".into(),
                path: PathBuf::from("/lib/libA.so"),
                avma_range: 0x4000..0x5000,
                image_base: Some(ModuleImageBase::new(0x1000, 0)),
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
                image_base: Some(ModuleImageBase::new(0x1000, 0)),
                file_off_start: 0,
                is_python: false,
                is_executable: true,
                section_info: None,
            },
            ModuleInfo {
                name: "libnosections.so".into(),
                path: PathBuf::from("/lib/libnosections.so"),
                avma_range: 0x2000..0x3000,
                image_base: Some(ModuleImageBase::new(0x1000, 0)),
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
                image_base: Some(ModuleImageBase::new(0x1000, 0)),
                file_off_start: 0,
                is_python: false,
                is_executable: true,
                section_info: Some(fake_exec_section_info()),
            },
            ModuleInfo {
                name: "libA.so".into(),
                path: PathBuf::from("/lib/libA.so"),
                avma_range: 0x2000..0x3000,
                image_base: Some(ModuleImageBase::new(0x1000, 0)),
                file_off_start: 0x1000,
                is_python: false,
                is_executable: true,
                section_info: None,
            },
            ModuleInfo {
                name: "libB.so".into(),
                path: PathBuf::from("/lib/libB.so"),
                avma_range: 0x5000..0x6000,
                image_base: Some(ModuleImageBase::new(0x5000, 0)),
                file_off_start: 0,
                is_python: false,
                is_executable: true,
                section_info: Some(fake_exec_section_info()),
            },
            ModuleInfo {
                name: "libB.so".into(),
                path: PathBuf::from("/lib/libB.so"),
                avma_range: 0x6000..0x7000,
                image_base: Some(ModuleImageBase::new(0x5000, 0)),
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

    #[test]
    fn test_build_framehop_skips_non_executable_underflow_mapping() {
        let modules = vec![ModuleInfo {
            name: "libsodium.so".into(),
            path: PathBuf::from("/lib/libsodium.so"),
            avma_range: 0x7f90_3cfe_1000..0x7f90_3cfe_e000,
            image_base: Some(ModuleImageBase::new(0x7f90_3cec_6000, 0)),
            file_off_start: 0x11b000,
            is_python: false,
            is_executable: false,
            section_info: Some(fake_underflow_section_info()),
        }];

        let mut mgr = ModuleManager::with_modules(modules);
        let fh_modules = mgr.build_framehop_modules();

        assert!(fh_modules.is_empty());
    }

    #[test]
    fn test_build_framehop_uses_image_base_for_hard_case_mapping() {
        let modules = vec![ModuleInfo {
            name: "libxul.so".into(),
            path: PathBuf::from("/lib/libxul.so"),
            avma_range: 0x55d6_0538_4000..0x55d6_062e_1000,
            image_base: Some(ModuleImageBase::new(0x55d6_03ec_7000, 0)),
            file_off_start: 0x14bd000,
            is_python: false,
            is_executable: true,
            section_info: Some(fake_hard_case_section_info()),
        }];

        let mut mgr = ModuleManager::with_modules(modules);
        let fh_modules = mgr.build_framehop_modules();

        assert_eq!(fh_modules.len(), 1);
        assert_eq!(fh_modules[0].base_avma(), 0x55d6_03ec_6000);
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
    fn test_check_for_changes_reanchors_when_old_tail_unreadable() {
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
        mgr.update_link_map_tail(Some(&unreadable_tail_reader));

        // Once re-anchored, the same tail should stop reporting changes.
        let stabilized_reader = MockLinkMapReader {
            consistent: true,
            tail: Some(0x2000),
            next_for_tail: Some(0),
            next_read_succeeds: true,
        };
        assert!(!mgr.check_for_changes(Some(&stabilized_reader)));
    }

    #[test]
    fn test_check_for_changes_ignores_unreadable_tail_when_chain_unchanged() {
        let mut mgr = ModuleManager::new(123);
        let seed_reader = MockLinkMapReader {
            consistent: true,
            tail: Some(0x1000),
            next_for_tail: Some(0),
            next_read_succeeds: true,
        };
        assert!(!mgr.check_for_changes(Some(&seed_reader)));

        let unreadable_tail_reader = MockLinkMapReader {
            consistent: true,
            tail: Some(0x1000),
            next_for_tail: Some(0),
            next_read_succeeds: false,
        };
        assert!(!mgr.check_for_changes(Some(&unreadable_tail_reader)));
    }

    #[test]
    fn test_check_for_changes_forces_refresh_when_chain_fully_unreadable() {
        let mut mgr = ModuleManager::new(123);
        let seed_reader = MockLinkMapReader {
            consistent: true,
            tail: Some(0x1000),
            next_for_tail: Some(0),
            next_read_succeeds: true,
        };
        assert!(!mgr.check_for_changes(Some(&seed_reader)));

        let unreadable_chain_reader = MockLinkMapReader {
            consistent: true,
            tail: None,
            next_for_tail: Some(0),
            next_read_succeeds: false,
        };
        assert!(mgr.check_for_changes(Some(&unreadable_chain_reader)));
        mgr.update_link_map_tail(Some(&unreadable_chain_reader));

        // After the forced refresh resets the baseline, the next readable pass
        // should only re-seed the tail and not claim another module change.
        let reseed_reader = MockLinkMapReader {
            consistent: true,
            tail: Some(0x2000),
            next_for_tail: Some(0),
            next_read_succeeds: true,
        };
        assert!(!mgr.check_for_changes(Some(&reseed_reader)));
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

    #[test]
    fn test_check_for_changes_retries_until_successful_refresh_reanchors_tail() {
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

        // If refresh fails, the next poll must keep reporting the pending
        // change until the caller successfully updates the baseline.
        let stabilized_reader = MockLinkMapReader {
            consistent: true,
            tail: Some(0x3000),
            next_for_tail: Some(0),
            next_read_succeeds: true,
        };
        assert!(mgr.check_for_changes(Some(&stabilized_reader)));

        mgr.update_link_map_tail(Some(&stabilized_reader));
        assert!(!mgr.check_for_changes(Some(&stabilized_reader)));
    }
}
