//! Module loading and ELF section extraction for native stack unwinding.
//!
//! This module parses `/proc/[pid]/maps` to discover loaded libraries and
//! extracts DWARF unwind information (.`eh_frame`, .`eh_frame_hdr`) for framehop.

use super::types::{ElfSectionInfo, ModuleInfo};
use crate::error::Result;
use crate::module_traits::SortedModules;
use crate::FramehopSectionData;
use crate::{is_python_module, path_to_name, ModuleImageBase, ModuleSource};
#[cfg(test)]
use chronon_process::proc_maps::parse_proc_maps_line;
use chronon_process::proc_maps::{proc_maps_entries, ProcMapEntry};
use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Capacity of the recently-attempted framehop range ring. Native stacks bounce
/// among a few modules, so a handful of remembered ranges absorbs the repeated
/// lookups; the oldest is dropped on overflow.
const FRAMEHOP_ATTEMPTED_RANGE_CACHE_CAP: usize = 8;

/// Manages loaded modules for a target process.
///
/// Parses `/proc/[pid]/maps` to discover modules and loads their DWARF
/// unwind information for use with framehop.
///
/// Supports polling-based change detection via `check_for_changes()` which
/// monitors the tail of the `link_map` chain for new library loads.
pub struct ModuleManager {
    pid: i32,
    modules: SortedModules<ModuleInfo>,
    generation: u64,
    elf_cache: HashMap<PathBuf, Arc<ElfSectionInfo>>,
    framehop_attempted_paths: HashSet<PathBuf>,
    framehop_attempted_ranges: [Option<std::ops::Range<u64>>; FRAMEHOP_ATTEMPTED_RANGE_CACHE_CAP],
    framehop_attempted_range_len: usize,

    /// Address of the last `link_map` entry (the one with `l_next == NULL`).
    /// When a new library is loaded, glibc appends it after this entry,
    /// so its `l_next` becomes non-NULL — that's how we detect changes.
    last_link_map_tail: u64,

    /// Whether we've detected a change that still needs a successful
    /// `/proc/<pid>/maps` refresh before we can safely clear the signal.
    refresh_pending: bool,
}

pub struct EnsureUnwindModulesResult {
    /// `(owning_path, framehop_modules)` for the address, if any modules loaded.
    pub path_modules: Option<(PathBuf, Box<[framehop::Module<FramehopSectionData>]>)>,
    pub metadata_path: Option<PathBuf>,
}

impl EnsureUnwindModulesResult {
    fn empty() -> Self {
        Self {
            path_modules: None,
            metadata_path: None,
        }
    }
}

/// Minimal reader interface for Linux linker map polling.
pub trait LinkMapReader {
    fn is_consistent(&self) -> Result<bool>;
    fn read_link_map_next(&self, addr: u64) -> Result<u64>;
    fn link_map_tail(&self) -> Result<u64>;
}

impl ModuleManager {
    /// Create a new module manager for the given process.
    #[must_use]
    pub fn new(pid: i32) -> Self {
        Self {
            pid,
            modules: SortedModules::default(),
            generation: 0,
            elf_cache: HashMap::default(),
            framehop_attempted_paths: HashSet::default(),
            framehop_attempted_ranges: std::array::from_fn(|_| None),
            framehop_attempted_range_len: 0,
            last_link_map_tail: 0,
            refresh_pending: false,
        }
    }

    /// Create a module manager with pre-populated modules (for testing).
    #[cfg(test)]
    pub fn with_modules(modules: Vec<ModuleInfo>) -> Result<Self> {
        Ok(Self {
            pid: -1,
            modules: SortedModules::new(modules)?,
            generation: 1,
            elf_cache: HashMap::default(),
            framehop_attempted_paths: HashSet::default(),
            framehop_attempted_ranges: std::array::from_fn(|_| None),
            framehop_attempted_range_len: 0,
            last_link_map_tail: 0,
            refresh_pending: false,
        })
    }

    /// Check if libraries may have changed by checking the tail of the `link_map` chain.
    ///
    /// We store the address of the last entry in the chain (whose `l_next` is NULL).
    /// When glibc loads a new library, it appends after this entry, making its
    /// `l_next` non-NULL. This is a single read to detect changes.
    ///
    /// Returns `true` if a refresh is needed (libraries may have changed).
    /// Returns `false` if no change is detected or the linker state cannot be
    /// read consistently. Transient read failures are retried on later polls.
    pub fn check_for_changes<R: LinkMapReader>(&mut self, r_debug_reader: Option<&R>) -> bool {
        let Some(reader) = r_debug_reader else {
            return false;
        };

        // Don't refresh if linker is in the middle of loading/unloading
        let consistent = match reader.is_consistent() {
            Ok(consistent) => consistent,
            Err(error) => {
                tracing::trace!(
                    target: "chronon::native::modules",
                    error = %crate::error::ErrorChain(&error),
                    "linker state unreadable; skipping module refresh"
                );
                return false;
            }
        };
        if !consistent {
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
            if let Ok(tail) = reader.link_map_tail() {
                self.last_link_map_tail = tail;
            }
            return false;
        }

        match reader.read_link_map_next(self.last_link_map_tail) {
            Ok(0) => false,
            Ok(_) => {
                self.refresh_pending = true;
                true
            }
            Err(_) => match reader.link_map_tail() {
                Ok(new_tail) if new_tail != self.last_link_map_tail => {
                    self.refresh_pending = true;
                    true
                }
                Ok(_) => false,
                Err(_) => {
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
        match r_debug_reader {
            Some(reader) => match reader.link_map_tail() {
                Ok(tail) => {
                    self.last_link_map_tail = tail;
                    self.refresh_pending = false;
                }
                Err(error) => {
                    tracing::trace!(
                        target: "chronon::native::modules",
                        error = %crate::error::ErrorChain(&error),
                        "link-map tail unreadable after refresh; keeping refresh pending"
                    );
                }
            },
            None => {
                self.last_link_map_tail = 0;
                self.refresh_pending = false;
            }
        }
    }

    /// Get the current generation (incremented on each refresh).
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Refresh modules from `/proc/<pid>/maps`. Returns paths whose mappings
    /// were added, removed, or relayouted; empty if nothing changed.
    ///
    /// # Errors
    /// Returns an error if reading `/proc/<pid>/maps` fails or its module
    /// address ranges are invalid or overlap.
    pub fn refresh(&mut self) -> Result<HashSet<PathBuf>> {
        let maps_path = format!("/proc/{}/maps", self.pid);
        let content = std::fs::read_to_string(&maps_path)?;

        let mut new_modules = Self::parse_maps(&content)?;
        let stale_paths = Self::compute_stale_paths(&self.modules, &new_modules);

        if !stale_paths.is_empty() {
            self.apply_cached_section_info(&mut new_modules);
            let new_modules = SortedModules::new(new_modules)?;
            self.retain_elf_cache_for_modules(&new_modules);
            self.modules = new_modules;
            self.generation += 1;
            self.framehop_attempted_paths
                .retain(|path| !stale_paths.contains(path));
            self.framehop_attempted_ranges.fill(None);
            self.framehop_attempted_range_len = 0;
        }

        Ok(stale_paths)
    }

    fn compute_stale_paths(old: &[ModuleInfo], new: &[ModuleInfo]) -> HashSet<PathBuf> {
        fn sig(m: &ModuleInfo) -> (&Path, std::ops::Range<u64>, u64, bool) {
            (
                m.path.as_path(),
                m.avma_range.clone(),
                m.file_off_start,
                m.is_executable,
            )
        }

        let old_set: HashSet<_> = old.iter().map(sig).collect();
        let new_set: HashSet<_> = new.iter().map(sig).collect();
        old_set
            .symmetric_difference(&new_set)
            .map(|(p, ..)| p.to_path_buf())
            .collect()
    }

    /// Parse /proc/[pid]/maps content into `ModuleInfo` entries.
    ///
    /// Each mapping line becomes a separate `ModuleInfo` entry. We don't merge
    /// mappings because non-contiguous mappings (common with PIE executables)
    /// would create incorrect address ranges that overlap with other libraries.
    fn parse_maps(content: &str) -> Result<Vec<ModuleInfo>> {
        Ok(proc_maps_entries(content)
            .map_err(|source| crate::Error::ProcMapsParse { source })?
            .into_iter()
            .filter_map(Self::module_from_map)
            .collect())
    }

    /// Parse a single line from /proc/[pid]/maps.
    #[cfg(test)]
    fn parse_maps_line(line: &str) -> Option<ModuleInfo> {
        Self::module_from_map(parse_proc_maps_line(line).ok()?)
    }

    fn module_from_map(entry: ProcMapEntry) -> Option<ModuleInfo> {
        if entry.is_special() {
            return None;
        }
        if !entry.permissions.is_executable() && !entry.permissions.is_readable() {
            return None;
        }
        let is_executable = entry.permissions.is_executable();
        let avma_range = entry.address_range.start as u64..entry.address_range.end as u64;
        let file_off_start = entry.file_offset;
        let path = entry.into_path()?;
        let name = path_to_name(&path);
        let is_python = is_python_module(&name);

        Some(ModuleInfo {
            name,
            path,
            avma_range,
            image_base: None,
            file_off_start,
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
        for metadata in self.modules.iter_metadata_mut() {
            if let Some(info) = metadata.section_info.as_ref() {
                let image_base =
                    resolve_module_image_base(metadata.file_off_start, metadata.avma_range, info);
                *metadata.image_base = image_base;
            }
        }
    }

    /// Load ELF sections for DWARF unwinding. Falls back to reading them out of
    /// the target's mapped memory when the backing file is gone.
    fn load_elf_sections(&mut self, path: &Path) -> Result<Arc<ElfSectionInfo>> {
        if let Some(cached) = self.elf_cache.get(path) {
            return Ok(Arc::clone(cached));
        }

        let info = match super::elf_loader::load_elf_sections_from_path(path) {
            Ok(info) => info,
            Err(file_err) => self
                .header_avma_for(path)
                .filter(|_| self.pid > 0)
                .ok_or(())
                .and_then(|avma| {
                    super::elf_loader::load_elf_sections_from_memory(self.pid, avma).map_err(|_| ())
                })
                .map_err(|()| file_err)
                .inspect(|_| {
                    tracing::debug!(
                        target: "chronon::native::modules",
                        module = %path.display(),
                        "backing file gone; recovered unwind sections from mapped memory"
                    );
                })?,
        };
        let section_info = Arc::new(info);
        self.elf_cache
            .insert(path.to_path_buf(), Arc::clone(&section_info));
        Ok(section_info)
    }

    /// AVMA of `path`'s ELF header: `mapping_start - mapping_file_offset`.
    fn header_avma_for(&self, path: &Path) -> Option<u64> {
        let mapping = self.modules.iter().find(|m| m.path == path)?;
        Some(
            mapping
                .avma_range
                .start
                .wrapping_sub(mapping.file_off_start),
        )
    }

    fn retain_elf_cache_for_modules(&mut self, modules: &[ModuleInfo]) {
        let live_paths: HashSet<&Path> =
            modules.iter().map(|module| module.path.as_path()).collect();
        self.elf_cache
            .retain(|path, _| live_paths.contains(path.as_path()));
    }

    fn apply_cached_section_info(&self, modules: &mut [ModuleInfo]) {
        for module in modules {
            if let Some(section_info) = self.elf_cache.get(module.path.as_path()) {
                module.image_base = resolve_module_image_base(
                    module.file_off_start,
                    &module.avma_range,
                    section_info,
                );
                module.section_info = Some(Arc::clone(section_info));
            }
        }
    }

    fn ensure_section_info_loaded(&mut self) {
        for idx in 0..self.modules.len() {
            if self.modules[idx].section_info.is_some() {
                continue;
            }
            let path = self.modules[idx].path.clone();
            let Ok(info) = self.load_elf_sections(&path) else {
                continue;
            };
            if let Some(metadata) = self.modules.metadata_at_mut(idx) {
                *metadata.section_info = Some(info);
            }
        }

        self.compute_mapping_bases();
    }

    /// Returns true if any matching module's `section_info` or `image_base` was updated.
    fn apply_section_info_to_path(
        &mut self,
        path: &Path,
        section_info: &Arc<ElfSectionInfo>,
    ) -> bool {
        self.modules
            .iter_metadata_mut()
            .filter(|metadata| metadata.path == path)
            .fold(false, |changed, module| {
                let same_arc = module
                    .section_info
                    .as_ref()
                    .is_some_and(|existing| Arc::ptr_eq(existing, section_info));
                if same_arc {
                    return changed;
                }
                let added = module.section_info.is_none();
                if added {
                    *module.section_info = Some(Arc::clone(section_info));
                }
                let image_base = resolve_module_image_base(
                    module.file_off_start,
                    module.avma_range,
                    section_info,
                );
                let rebased = *module.image_base != image_base;
                if rebased {
                    *module.image_base = image_base;
                }
                changed || added || rebased
            })
    }

    fn module_for_address(&self, addr: u64) -> Option<&ModuleInfo> {
        self.modules.find(addr)
    }

    fn has_attempted_framehop_for_address(&self, addr: u64) -> bool {
        self.framehop_attempted_ranges[..self.framehop_attempted_range_len]
            .iter()
            .flatten()
            .any(|range| range.contains(&addr))
    }

    fn remember_framehop_attempted_range(&mut self, range: std::ops::Range<u64>) {
        let cached_ranges =
            &mut self.framehop_attempted_ranges[..self.framehop_attempted_range_len];
        if cached_ranges
            .iter()
            .flatten()
            .any(|cached| cached.start == range.start && cached.end == range.end)
        {
            return;
        }
        if self.framehop_attempted_range_len == FRAMEHOP_ATTEMPTED_RANGE_CACHE_CAP {
            self.framehop_attempted_ranges.rotate_left(1);
            self.framehop_attempted_ranges[FRAMEHOP_ATTEMPTED_RANGE_CACHE_CAP - 1] = Some(range);
        } else {
            self.framehop_attempted_ranges[self.framehop_attempted_range_len] = Some(range);
            self.framehop_attempted_range_len += 1;
        }
    }

    /// Lazily build framehop modules for the executable mapping containing `addr`.
    /// `metadata_path` is `Some` only when ELF metadata was newly attached
    /// (caller must refresh symbol modules for that path before symbolization).
    pub fn ensure_unwind_modules_for_address(&mut self, addr: u64) -> EnsureUnwindModulesResult {
        if self.has_attempted_framehop_for_address(addr) {
            return EnsureUnwindModulesResult::empty();
        }

        let (path, range, already_attempted) = {
            let Some(module) = self
                .module_for_address(addr)
                .filter(|module| module.is_executable)
            else {
                return EnsureUnwindModulesResult::empty();
            };

            (
                module.path.clone(),
                module.avma_range.clone(),
                self.framehop_attempted_paths
                    .contains(module.path.as_path()),
            )
        };
        if already_attempted {
            self.remember_framehop_attempted_range(range);
            return EnsureUnwindModulesResult::empty();
        }

        let section_info = match self.load_elf_sections(&path) {
            Ok(section_info) => section_info,
            Err(err) => {
                tracing::trace!(
                    target: "chronon::native::modules",
                    path = %path.display(),
                    error = %err,
                    "failed to lazily load ELF unwind sections"
                );
                self.framehop_attempted_paths.insert(path);
                self.remember_framehop_attempted_range(range);
                return EnsureUnwindModulesResult::empty();
            }
        };

        let metadata_changed = self.apply_section_info_to_path(&path, &section_info);
        let modules: Box<[_]> = self
            .modules
            .iter()
            .filter(|module| module.path == path && module.is_executable)
            .filter_map(|module| {
                super::elf_loader::module_to_framehop_with_section_info(module, &section_info)
            })
            .collect();

        let metadata_path = metadata_changed.then(|| path.clone());
        let path_modules = (!modules.is_empty()).then(|| (path.clone(), modules));
        self.framehop_attempted_paths.insert(path);
        self.remember_framehop_attempted_range(range);

        EnsureUnwindModulesResult {
            path_modules,
            metadata_path,
        }
    }

    /// Build framehop modules from loaded executable module mappings.
    ///
    /// Creates one framehop Module per executable `/proc/[pid]/maps` mapping
    /// with a tight `avma_range` and a resolved image base.
    ///
    /// Section data (.eh_frame, etc.) is shared through cloneable section views.
    pub fn build_framehop_modules(&mut self) -> Vec<framehop::Module<FramehopSectionData>> {
        self.ensure_section_info_loaded();

        let section_info_by_path: HashMap<&PathBuf, &ElfSectionInfo> = self
            .modules
            .iter()
            .filter_map(|m| m.section_info.as_ref().map(|info| (&m.path, info)))
            .fold(HashMap::default(), |mut acc, (path, info)| {
                acc.entry(path).or_insert(info);
                acc
            });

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

fn resolve_module_image_base(
    file_off_start: u64,
    avma_range: &std::ops::Range<u64>,
    section_info: &ElfSectionInfo,
) -> Option<ModuleImageBase> {
    super::elf_loader::ElfImageLayout::new(section_info)
        .resolve_mapping(
            file_off_start,
            avma_range.start,
            avma_range.end.saturating_sub(avma_range.start),
        )
        .map(|resolved| resolved.image_base)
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

    fn find_module(&self, addr: u64) -> Option<&Self::Module> {
        self.module_for_address(addr)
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
    fn test_parse_maps_line_handles_path_with_spaces() {
        let line = "7fa000000000-7fa000010000 r-xp 00000000 08:01 1 /opt/My App/lib/libfoo.so";
        let module = ModuleManager::parse_maps_line(line).unwrap();
        assert_eq!(module.path, PathBuf::from("/opt/My App/lib/libfoo.so"));
        assert_eq!(module.name, "libfoo.so");
    }

    #[test]
    fn test_parse_maps_line_strips_deleted_suffix() {
        let line = "7fa000000000-7fa000010000 r-xp 00000000 08:01 1 /tmp/libstale.so (deleted)";
        let module = ModuleManager::parse_maps_line(line).unwrap();
        assert_eq!(module.path, PathBuf::from("/tmp/libstale.so"));
        assert_eq!(module.name, "libstale.so");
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

        let mut mgr = ModuleManager::with_modules(modules).unwrap();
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

        let mut mgr = ModuleManager::with_modules(modules).unwrap();
        let fh_modules = mgr.build_framehop_modules();

        assert_eq!(
            fh_modules.len(),
            3,
            "Should be 3 modules: 2 for libA, 1 for libB"
        );

        let ranges: Vec<_> = {
            let mut v: Vec<_> = fh_modules.iter().map(|m| m.avma_range().clone()).collect();
            v.sort_by_key(|r| r.start);
            v
        };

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

        let mut mgr = ModuleManager::with_modules(modules).unwrap();
        let fh_modules = mgr.build_framehop_modules();

        assert_eq!(fh_modules.len(), 0, "No section_info anywhere = no modules");
    }

    #[test]
    fn test_cached_elf_sections_survive_for_live_paths() {
        let kept = PathBuf::from("/lib/libkept.so");
        let removed = PathBuf::from("/lib/libremoved.so");
        let mut modules = vec![ModuleInfo {
            name: "libkept.so".into(),
            path: kept.clone(),
            avma_range: 0x7000..0x8000,
            image_base: None,
            file_off_start: 0,
            is_python: false,
            is_executable: true,
            section_info: None,
        }];

        let mut mgr = ModuleManager::with_modules(Vec::new()).unwrap();
        mgr.elf_cache.insert(kept.clone(), fake_exec_section_info());
        mgr.elf_cache
            .insert(removed.clone(), fake_exec_section_info());

        mgr.retain_elf_cache_for_modules(&modules);
        mgr.apply_cached_section_info(&mut modules);

        assert!(mgr.elf_cache.contains_key(&kept));
        assert!(!mgr.elf_cache.contains_key(&removed));
        assert!(modules[0].section_info.is_some());
        assert_eq!(modules[0].image_base, Some(ModuleImageBase::new(0x7000, 0)));
    }

    #[test]
    fn test_lazy_framehop_loads_only_matching_path() {
        let matching = PathBuf::from("/lib/libmatch.so");
        let untouched = PathBuf::from("/lib/libuntouched.so");
        let modules = vec![
            ModuleInfo {
                name: "libmatch.so".into(),
                path: matching.clone(),
                avma_range: 0x1000..0x2000,
                image_base: None,
                file_off_start: 0,
                is_python: false,
                is_executable: true,
                section_info: None,
            },
            ModuleInfo {
                name: "libuntouched.so".into(),
                path: untouched.clone(),
                avma_range: 0x3000..0x4000,
                image_base: None,
                file_off_start: 0,
                is_python: false,
                is_executable: true,
                section_info: None,
            },
        ];

        let mut mgr = ModuleManager::with_modules(modules).unwrap();
        mgr.elf_cache
            .insert(matching.clone(), fake_exec_section_info());
        mgr.elf_cache
            .insert(untouched.clone(), fake_exec_section_info());

        let result = mgr.ensure_unwind_modules_for_address(0x1800);

        assert!(result.metadata_path.is_some());
        let (_, modules) = result.path_modules.expect("modules loaded");
        assert_eq!(modules.len(), 1);
        assert!(mgr.framehop_attempted_paths.contains(&matching));
        assert!(!mgr.framehop_attempted_paths.contains(&untouched));
        assert!(mgr
            .modules
            .iter()
            .find(|module| module.path == untouched)
            .unwrap()
            .section_info
            .is_none());
    }

    #[test]
    fn test_lazy_framehop_address_in_gap_does_not_load() {
        let path = PathBuf::from("/lib/libgap.so");
        let modules = vec![
            ModuleInfo {
                name: "libgap.so".into(),
                path: path.clone(),
                avma_range: 0x1000..0x2000,
                image_base: None,
                file_off_start: 0,
                is_python: false,
                is_executable: true,
                section_info: None,
            },
            ModuleInfo {
                name: "libgap.so".into(),
                path: path.clone(),
                avma_range: 0x4000..0x5000,
                image_base: None,
                file_off_start: 0x3000,
                is_python: false,
                is_executable: true,
                section_info: None,
            },
        ];

        let mut mgr = ModuleManager::with_modules(modules).unwrap();
        mgr.elf_cache.insert(path, fake_exec_section_info());

        let result = mgr.ensure_unwind_modules_for_address(0x2800);

        assert!(result.path_modules.is_none());
        assert!(result.metadata_path.is_none());
        assert!(mgr.framehop_attempted_paths.is_empty());
    }

    #[test]
    fn test_find_module_uses_sorted_address_lookup() {
        let modules = vec![
            ModuleInfo {
                name: "liblate.so".into(),
                path: PathBuf::from("/lib/liblate.so"),
                avma_range: 0x5000..0x6000,
                image_base: None,
                file_off_start: 0,
                is_python: false,
                is_executable: true,
                section_info: None,
            },
            ModuleInfo {
                name: "libearly.so".into(),
                path: PathBuf::from("/lib/libearly.so"),
                avma_range: 0x1000..0x2000,
                image_base: None,
                file_off_start: 0,
                is_python: true,
                is_executable: true,
                section_info: None,
            },
        ];
        let mgr = ModuleManager::with_modules(modules).unwrap();

        assert_eq!(
            mgr.find_module(0x1800).map(|module| module.name.as_str()),
            Some("libearly.so")
        );
        assert!(mgr.find_module(0x3000).is_none());
        assert_eq!(
            mgr.find_module(0x5800).map(|module| module.name.as_str()),
            Some("liblate.so")
        );
        assert!(mgr.is_python_address(0x1800));
        assert!(!mgr.is_python_address(0x5800));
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

        let mut mgr = ModuleManager::with_modules(modules).unwrap();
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

        let mut mgr = ModuleManager::with_modules(modules).unwrap();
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

        let mut mgr = ModuleManager::with_modules(modules).unwrap();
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
        fn is_consistent(&self) -> Result<bool> {
            Ok(self.consistent)
        }

        fn read_link_map_next(&self, _addr: u64) -> Result<u64> {
            if self.next_read_succeeds {
                self.next_for_tail.ok_or_else(|| crate::Error::ModuleState {
                    operation: "read link-map next",
                    detail: "missing mock value".to_string(),
                })
            } else {
                Err(crate::Error::ModuleState {
                    operation: "read link-map next",
                    detail: "injected read failure".to_string(),
                })
            }
        }

        fn link_map_tail(&self) -> Result<u64> {
            self.tail.ok_or_else(|| crate::Error::ModuleState {
                operation: "walk link map",
                detail: "injected read failure".to_string(),
            })
        }
    }

    struct UnreadableConsistencyReader;

    impl LinkMapReader for UnreadableConsistencyReader {
        fn is_consistent(&self) -> Result<bool> {
            Err(crate::Error::ModuleState {
                operation: "read linker state",
                detail: "injected read failure".to_string(),
            })
        }

        fn read_link_map_next(&self, _addr: u64) -> Result<u64> {
            unreachable!()
        }

        fn link_map_tail(&self) -> Result<u64> {
            unreachable!()
        }
    }

    #[test]
    fn test_check_for_changes_ignores_transient_consistency_read_error() {
        let mut mgr = ModuleManager::new(123);

        assert!(!mgr.check_for_changes(Some(&UnreadableConsistencyReader)));
    }

    #[test]
    fn test_check_for_changes_reanchors_after_old_tail_read_error() {
        let mut mgr = ModuleManager::new(123);

        // First call seeds the initial tail baseline.
        let seed_reader = MockLinkMapReader {
            consistent: true,
            tail: Some(0x1000),
            next_for_tail: Some(0),
            next_read_succeeds: true,
        };
        assert!(!mgr.check_for_changes(Some(&seed_reader)));

        let unreadable_tail_reader = MockLinkMapReader {
            consistent: true,
            tail: Some(0x2000),
            next_for_tail: Some(0),
            next_read_succeeds: false,
        };
        assert!(mgr.check_for_changes(Some(&unreadable_tail_reader)));

        mgr.update_link_map_tail(Some(&unreadable_tail_reader));

        let stabilized_reader = MockLinkMapReader {
            consistent: true,
            tail: Some(0x2000),
            next_for_tail: Some(0),
            next_read_succeeds: true,
        };
        assert!(!mgr.check_for_changes(Some(&stabilized_reader)));
    }

    #[test]
    fn test_check_for_changes_ignores_transient_old_tail_read_error() {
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
    fn test_check_for_changes_retries_refresh_for_fully_unreadable_chain() {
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

        let reseed_reader = MockLinkMapReader {
            consistent: true,
            tail: Some(0x2000),
            next_for_tail: Some(0),
            next_read_succeeds: true,
        };
        assert!(mgr.check_for_changes(Some(&reseed_reader)));
        mgr.update_link_map_tail(Some(&reseed_reader));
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

        let unreadable_tail_reader = MockLinkMapReader {
            consistent: true,
            tail: None,
            next_for_tail: Some(0),
            next_read_succeeds: true,
        };
        mgr.update_link_map_tail(Some(&unreadable_tail_reader));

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
