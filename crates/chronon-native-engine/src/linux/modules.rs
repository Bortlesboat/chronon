//! Module loading and ELF section extraction for native stack unwinding.
//!
//! This module parses `/proc/[pid]/maps` to discover loaded libraries and
//! extracts DWARF unwind information (.`eh_frame`, .`eh_frame_hdr`) for framehop.

#[cfg(target_pointer_width = "64")]
use super::jit::JitDebugReader;
use super::types::{ElfSectionInfo, ModuleInfo};
use super::RDebugReader;
use crate::error::{Error, Result};
use crate::module_traits::SortedModules;
use crate::FramehopSectionData;
use crate::SymModule;
use crate::{
    path_to_name, JitSymbol, ModuleImageBase, ModuleSource, NativeUnwinderCore, RawNativeStack,
};
use chronon_process::elf::LinkMap;
#[cfg(test)]
use chronon_process::proc_maps::parse_proc_maps_line;
use chronon_process::proc_maps::{proc_maps_entries_iter, ProcMapEntry};
use chronon_process::{CapturedRegs, ProcessMemory};
use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};
use smallvec::SmallVec;
use std::hash::BuildHasher;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const MAPS_REVALIDATION_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ElfSectionSource {
    File { header_avma: Option<u64> },
    MappedMemory { header_avma: u64 },
}

/// Hot address ranges and cold lookups for the installed module table.
/// Keep the ranges through a failed refresh, as framehop still holds its modules.
#[derive(Default)]
struct AttemptedMappings {
    recent: SmallVec<[std::ops::Range<u64>; 8]>,
    next_victim: usize,
    visited: Vec<u64>,
}

impl AttemptedMappings {
    /// Return an executable mapping when it still needs a path lookup.
    fn visit<'a>(
        &mut self,
        modules: &'a SortedModules<ModuleInfo>,
        addr: u64,
    ) -> Option<&'a ModuleInfo> {
        if self.recent.iter().any(|range| range.contains(&addr)) {
            return None;
        }
        let index = modules.find_index(addr)?;
        let module = &modules[index];
        if !module.is_executable {
            return None;
        }
        if self.recent.len() < self.recent.inline_size() {
            self.recent.push(module.avma_range.clone());
            return Some(module);
        }
        self.recent[self.next_victim] = module.avma_range.clone();
        self.next_victim = (self.next_victim + 1) % self.recent.inline_size();
        if self.visited.is_empty() {
            self.visited.resize(modules.len().div_ceil(64), 0);
        }
        let word = &mut self.visited[index / 64];
        let bit = 1 << (index % 64);
        let first = *word & bit == 0;
        *word |= bit;
        first.then_some(module)
    }
}

/// Manages loaded modules for a target process.
///
/// Parses `/proc/[pid]/maps` to discover modules and loads their DWARF
/// unwind information for use with framehop.
///
/// Supports polling-based change detection via `check_for_changes()` which
/// monitors the tail of the `link_map` chain for new library loads.
///
/// Link-map polling is an advisory change signal. `/proc/<pid>/maps` remains
/// the source for the module layout.
pub struct ModuleManager {
    process: chronon_process::LinuxProcess,
    python_runtime_address: Option<u64>,
    modules: SortedModules<ModuleInfo>,
    generation: u64,
    elf_cache: HashMap<PathBuf, Arc<ElfSectionInfo>>,
    framehop_attempted_paths: HashSet<PathBuf>,
    attempted_mappings: AttemptedMappings,
    #[cfg(target_pointer_width = "64")]
    /// GDB JIT state sharing this process's configured memory reader.
    jit_reader: JitDebugReader,

    /// Address of the last `link_map` entry (the one with `l_next == NULL`).
    /// When a new library is loaded, glibc appends it after this entry,
    /// so its `l_next` becomes non-NULL. That is how we detect changes.
    last_link_map_tail: u64,
    last_link_map_image: Option<LinkMapImage>,
    /// Tail and image read before the requested maps refresh. The baseline
    /// must predate the maps it describes, or a library loaded in between
    /// would be absorbed into it. `None` if the tail was unreadable.
    pending_link_map: Option<(u64, Option<LinkMapImage>)>,

    /// Whether we've detected a change that still needs a successful
    /// `/proc/<pid>/maps` refresh before we can safely clear the signal.
    refresh_pending: bool,
    /// Periodic maps checks cover unlinking and reusing the saved link-map node.
    last_maps_refresh: Instant,
    /// Skip parsing a periodic read whose complete contents were already accepted.
    last_maps_fingerprint: Option<u64>,
    /// Bound retries after a failed maps read or link-map baseline update.
    refresh_failed: bool,
}

/// Changes produced while ensuring unwind data for one address.
#[derive(Default)]
pub struct EnsureUnwindModulesResult {
    /// `(owning_path, framehop_modules)` for the address, if any modules loaded.
    /// Newly built modules for the image that contains the requested address.
    pub path_modules: Option<(PathBuf, Box<[framehop::Module<FramehopSectionData>]>)>,
    /// Image metadata that changed and must reach the symbolizer first.
    pub metadata_path: Option<PathBuf>,
}

/// Minimal reader interface for Linux linker map polling.
/// Reads a consistent link-map snapshot and follows its next pointers.
pub(super) trait LinkMapReader {
    /// Return whether the dynamic linker permits a stable traversal now.
    fn is_consistent(&self) -> Result<bool>;
    fn read_link_map(&self, addr: u64) -> Result<LinkMap>;
    fn read_link_map_image(&self, link_map: &LinkMap) -> Result<LinkMapImage>;
    fn link_map_tail(&self) -> Result<u64>;
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct LinkMapImage {
    pub(super) load_bias: u64,
    pub(super) name: SmallVec<[u8; 128]>,
}

impl ModuleManager {
    /// Module snapshot with build IDs read while the mappings are current.
    #[must_use]
    pub fn symbol_modules(&self) -> Vec<SymModule> {
        self.capture_symbol_modules(self.modules.iter())
    }

    /// Modules for one changed image path, with the same capture-time identity.
    #[must_use]
    pub fn symbol_modules_for_path(&self, path: &Path) -> Vec<SymModule> {
        self.capture_symbol_modules(self.modules.iter().filter(|module| module.path == path))
    }

    fn capture_symbol_modules<'a>(
        &self,
        modules: impl Iterator<Item = &'a ModuleInfo>,
    ) -> Vec<SymModule> {
        let mut captured = Vec::new();
        for module in modules {
            let mut symbol_module =
                SymModule::from_live_module(module, &self.process, captured.last());
            // A library can be replaced after the module snapshot was taken.
            // Check its mapping on both sides of the symbol read.
            if symbol_module.needs_memory_symbol_capture() && self.mapping_still_current(module) {
                if let Some(symbols) = module
                    .image_base
                    .and_then(|base| {
                        super::elf_loader::load_dynamic_symbols_from_memory(
                            &self.process,
                            base.avma,
                        )
                        .ok()
                    })
                    .filter(|_| self.mapping_still_current(module))
                {
                    symbol_module.set_captured_memory_symbols(symbols);
                }
            }
            captured.push(symbol_module);
        }
        captured
    }

    fn mapping_still_current(&self, module: &ModuleInfo) -> bool {
        let Some(identity) = module.file_identity else {
            return false;
        };
        let maps_path = format!("/proc/{}/maps", self.process.pid());
        let Ok(maps) = std::fs::read_to_string(maps_path) else {
            return false;
        };
        let mut found = false;
        // Validate every line even after a match, as parse_maps does.
        for entry in proc_maps_entries_iter(&maps) {
            let Ok(entry) = entry else {
                return false;
            };
            let range = entry.address_range.start as u64..entry.address_range.end as u64;
            if found || range != module.avma_range {
                continue;
            }
            found = Self::module_from_map(entry).is_some_and(|current| {
                current.file_identity == Some(identity)
                    && current.backing == module.backing
                    && current.path == module.path
            });
        }
        found
    }

    /// Create a new module manager for the given process.
    #[must_use]
    pub fn new(
        process: chronon_process::LinuxProcess,
        python_runtime_address: Option<u64>,
    ) -> Self {
        #[cfg(target_pointer_width = "64")]
        let jit_reader = JitDebugReader::new(process.clone());
        Self {
            process,
            python_runtime_address,
            modules: SortedModules::default(),
            generation: 0,
            elf_cache: HashMap::default(),
            framehop_attempted_paths: HashSet::default(),
            attempted_mappings: AttemptedMappings::default(),
            #[cfg(target_pointer_width = "64")]
            jit_reader,
            last_link_map_tail: 0,
            last_link_map_image: None,
            pending_link_map: None,
            refresh_pending: false,
            last_maps_refresh: Instant::now(),
            last_maps_fingerprint: None,
            refresh_failed: false,
        }
    }

    /// Create a module manager with pre-populated modules (for testing).
    #[cfg(test)]
    fn with_modules(modules: Vec<ModuleInfo>) -> Result<Self> {
        let mut manager = Self::new(
            chronon_process::LinuxProcess::without_liveness_check(-1),
            None,
        );
        manager.replace_modules(SortedModules::new(modules)?);
        manager.generation = 1;
        Ok(manager)
    }

    fn replace_modules(&mut self, modules: SortedModules<ModuleInfo>) {
        self.modules = modules;
        self.attempted_mappings.visited.clear();
    }

    /// Clear all state tied to the current process image before an exec refresh.
    pub fn reset_after_exec(&mut self) {
        self.replace_modules(SortedModules::default());
        self.generation = self.generation.saturating_add(1);
        self.elf_cache.clear();
        self.framehop_attempted_paths.clear();
        self.attempted_mappings = AttemptedMappings::default();
        #[cfg(target_pointer_width = "64")]
        {
            self.jit_reader = JitDebugReader::new(self.process.clone());
        }
        self.last_link_map_tail = 0;
        self.last_link_map_image = None;
        self.pending_link_map = None;
        self.refresh_pending = false;
        self.last_maps_refresh = Instant::now();
        self.last_maps_fingerprint = None;
        self.refresh_failed = false;
    }

    /// Check the linker signal and periodically reconcile mappings it can miss.
    ///
    /// We store the address of the last entry in the chain (whose `l_next` is NULL).
    /// When glibc loads a new library, it appends after this entry, making its
    /// `l_next` non-NULL. Reusing or removing that node can leave it NULL, so a
    /// maps refresh is also due once per second, including without a linker reader.
    ///
    /// Returns `true` if a refresh is needed (libraries may have changed).
    /// Returns `false` if no change is detected or the linker state cannot be
    /// read consistently. Transient read failures are retried on later polls.
    ///
    /// Before returning `true`, the current tail is snapshotted so the next
    /// baseline is read before the maps refresh it describes. Without a
    /// baseline, a readable tail is snapshotted and a refresh requested, so the
    /// maps are re-read after it. An inconsistent or unreadable linker state
    /// returns `false`; a pending refresh stays pending until mappings have
    /// been read successfully after a readable tail.
    pub fn check_for_changes<P: ProcessMemory>(
        &mut self,
        r_debug_reader: Option<&RDebugReader<P>>,
    ) -> bool {
        match r_debug_reader {
            Some(reader) => self.check_for_changes_with(reader),
            None => self.maps_revalidation_due(),
        }
    }

    fn maps_revalidation_due(&self) -> bool {
        self.last_maps_refresh.elapsed() >= MAPS_REVALIDATION_INTERVAL
    }

    fn check_for_changes_with<R: LinkMapReader>(&mut self, reader: &R) -> bool {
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

        let revalidation_due = self.maps_revalidation_due();
        if self.refresh_failed && !revalidation_due {
            return false;
        }
        if self.refresh_pending || revalidation_due {
            self.snapshot_link_map(reader);
            return true;
        }

        if self.last_link_map_tail == 0 {
            // The maps were read before this tail. Re-read them after it.
            self.snapshot_link_map(reader);
            return self.pending_link_map.is_some();
        }

        let changed = match reader.read_link_map(self.last_link_map_tail) {
            Ok(link_map) if link_map.l_next == 0 => match reader.read_link_map_image(&link_map) {
                Ok(image) if self.last_link_map_image.as_ref() == Some(&image) => false,
                Ok(_) => {
                    self.refresh_pending = true;
                    true
                }
                Err(_) => false,
            },
            Ok(_) => {
                self.refresh_pending = true;
                true
            }
            // Mapping changes can remove the saved tail. Read the full list tail
            // before deciding whether the baseline still identifies this image.
            Err(_) => match reader.link_map_tail() {
                Ok(new_tail) if new_tail != self.last_link_map_tail => {
                    self.refresh_pending = true;
                    true
                }
                Ok(_) => false,
                Err(_) => {
                    // Neither pointer is usable. Clear the baseline and force a
                    // refresh so a later successful read starts from known state.
                    self.last_link_map_tail = 0;
                    self.last_link_map_image = None;
                    self.refresh_pending = true;
                    true
                }
            },
        };
        if changed {
            self.snapshot_link_map(reader);
        }
        changed
    }

    fn snapshot_link_map<R: LinkMapReader>(&mut self, reader: &R) {
        let tail = reader.link_map_tail().inspect_err(|error| {
            tracing::trace!(
                target: "chronon::native::modules",
                error = %crate::error::ErrorChain(error),
                "link-map tail unreadable before refresh"
            );
        });
        self.pending_link_map = tail.ok().map(|tail| {
            let image = reader
                .read_link_map(tail)
                .and_then(|link_map| reader.read_link_map_image(&link_map))
                .ok();
            (tail, image)
        });
    }

    /// Update the cached tail pointer after a successful refresh.
    ///
    /// Call this after `refresh()` to adopt the tail snapshotted by
    /// `check_for_changes()` before the maps were read.
    pub fn update_link_map_tail<P: ProcessMemory>(
        &mut self,
        r_debug_reader: Option<&RDebugReader<P>>,
    ) {
        match r_debug_reader {
            Some(_) => self.update_link_map_tail_with(),
            None => {
                self.last_link_map_tail = 0;
                self.last_link_map_image = None;
                self.refresh_pending = false;
            }
        }
    }

    fn update_link_map_tail_with(&mut self) {
        let pending = self.pending_link_map.take();
        if self.last_link_map_tail != 0 && !self.refresh_pending {
            return;
        }
        match pending {
            Some((tail, image)) => {
                self.last_link_map_tail = tail;
                self.last_link_map_image = image;
                self.refresh_pending = false;
                self.refresh_failed = false;
            }
            None => {
                tracing::trace!(
                    target: "chronon::native::modules",
                    "link-map tail unreadable before refresh; keeping refresh pending"
                );
                self.refresh_pending = true;
                self.refresh_failed = true;
            }
        }
    }

    /// Return the mapping generation.
    ///
    /// It changes after an actual layout change or an exec reset.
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
        use chronon_process::ProcessMemory;

        self.last_maps_refresh = Instant::now();
        self.refresh_failed = true;
        let maps_path = format!("/proc/{}/maps", self.process.pid());
        let content = std::fs::read_to_string(&maps_path)?;
        let fingerprint = rustc_hash::FxBuildHasher.hash_one(content.as_bytes());
        if self.last_maps_fingerprint == Some(fingerprint) {
            self.refresh_failed = false;
            return Ok(HashSet::default());
        }

        let mut new_modules = Self::parse_maps(&content)?;
        let stale_paths = Self::compute_stale_paths(&self.modules, &new_modules);

        if !stale_paths.is_empty() {
            for path in &stale_paths {
                self.elf_cache.remove(path);
            }
            self.apply_cached_section_info(&mut new_modules);
            let new_modules = SortedModules::new(new_modules)?;
            self.retain_elf_cache_for_modules(&new_modules);
            self.replace_modules(new_modules);
            self.identify_python_runtime()?;
            self.generation += 1;
            self.last_link_map_tail = 0;
            self.last_link_map_image = None;
            self.framehop_attempted_paths
                .retain(|path| !stale_paths.contains(path));
            self.attempted_mappings = AttemptedMappings::default();
        }

        self.refresh_failed = false;
        self.last_maps_fingerprint = Some(fingerprint);
        Ok(stale_paths)
    }

    fn identify_python_runtime(&mut self) -> Result<()> {
        let Some(runtime_address) = self.python_runtime_address else {
            return Ok(());
        };
        let path = self
            .module_for_address(runtime_address)
            .map(|module| module.path.clone())
            .ok_or_else(|| Error::ModuleState {
                operation: "Python runtime binding",
                detail: format!("no mapping contains _PyRuntime at 0x{runtime_address:x}"),
            })?;

        let section_info = self.load_elf_sections(&path)?;
        self.apply_section_info_to_path(&path, &section_info);
        let image_base = self
            .module_for_address(runtime_address)
            .and_then(|module| module.image_base)
            .ok_or_else(|| Error::ModuleState {
                operation: "Python runtime binding",
                detail: format!(
                    "could not resolve the loaded image containing _PyRuntime at 0x{runtime_address:x}"
                ),
            })?;
        self.mark_python_runtime_image(image_base);
        Ok(())
    }

    fn mark_python_runtime_image(&mut self, image_base: ModuleImageBase) {
        for module in self.modules.iter_metadata_mut() {
            *module.is_python = *module.image_base == Some(image_base);
        }
        debug_assert!(self.modules.iter().any(|module| module.is_python));
    }

    fn compute_stale_paths(old: &[ModuleInfo], new: &[ModuleInfo]) -> HashSet<PathBuf> {
        fn sig(
            m: &ModuleInfo,
        ) -> (
            &Path,
            std::ops::Range<u64>,
            u64,
            bool,
            super::MappingBacking,
            Option<stackpulse_jit::FileIdentity>,
        ) {
            (
                m.path.as_path(),
                m.avma_range.clone(),
                m.file_off_start,
                m.is_executable,
                m.backing,
                m.file_identity,
            )
        }

        let old_set: HashSet<_> = old.iter().map(sig).collect();
        let new_set: HashSet<_> = new.iter().map(sig).collect();
        old_set
            .symmetric_difference(&new_set)
            .map(|(p, ..)| p.to_path_buf())
            .collect()
    }

    /// Parse `/proc/<pid>/maps` content into `ModuleInfo` entries.
    ///
    /// Each mapping line becomes a separate `ModuleInfo` entry. We don't merge
    /// mappings because non-contiguous mappings (common with PIE executables)
    /// would create incorrect address ranges that overlap with other libraries.
    fn parse_maps(content: &str) -> Result<Vec<ModuleInfo>> {
        let mut modules = Vec::new();
        for entry in proc_maps_entries_iter(content) {
            let entry = entry.map_err(|source| crate::Error::ProcMapsParse { source })?;
            if let Some(module) = Self::module_from_map(entry) {
                modules.push(module);
            }
        }
        Ok(modules)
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
        let backing = if entry.is_deleted() {
            super::MappingBacking::Deleted
        } else {
            super::MappingBacking::Linked
        };
        let avma_range = entry.address_range.start as u64..entry.address_range.end as u64;
        let file_off_start = entry.file_offset;
        let file_identity = Some(stackpulse_jit::FileIdentity {
            device: entry.device,
            inode: entry.inode,
        });
        let path = entry.into_path()?;
        let name = path_to_name(&path);

        Some(ModuleInfo {
            name,
            path,
            avma_range,
            image_base: None,
            file_off_start,
            file_identity,
            is_python: false,
            is_executable,
            backing,
            section_info: None,
        })
    }

    /// Load ELF sections for DWARF unwinding. Falls back to reading them out of
    /// the target's mapped memory when the backing file is gone.
    ///
    /// Deleted images use mapped memory. Linked images try the file first and
    /// use mapped memory only when an ELF header mapping is available.
    fn load_elf_sections(&mut self, path: &Path) -> Result<Arc<ElfSectionInfo>> {
        if let Some(cached) = self.elf_cache.get(path) {
            return Ok(Arc::clone(cached));
        }
        let source = self.elf_section_source(path)?;

        let info = match source {
            ElfSectionSource::MappedMemory { header_avma } => {
                self.load_elf_sections_from_memory(path, header_avma)?
            }
            ElfSectionSource::File { header_avma } => {
                let module = self
                    .modules
                    .iter()
                    .find(|module| module.path == path)
                    .unwrap();
                let file = match module.file_identity {
                    Some(identity)
                        if !chronon_process::proc_maps::shares_filesystem(
                            self.process.pid().as_raw(),
                        ) =>
                    {
                        chronon_process::proc_maps::open_mapped_file(
                            self.process.pid().as_raw(),
                            path,
                            module.avma_range.clone(),
                            (identity.device, identity.inode),
                        )
                    }
                    _ => chronon_process::proc_maps::open_regular(path),
                };
                let loaded = file
                    .map_err(Error::Io)
                    .and_then(|file| super::elf_loader::load_elf_sections_from_file(path, &file));
                match loaded {
                    Ok(info) => info,
                    Err(file_err) => match header_avma {
                        Some(header_avma) => {
                            match self.load_elf_sections_from_memory(path, header_avma) {
                                Ok(info) => info,
                                Err(memory_err) => {
                                    tracing::debug!(
                                        target: "chronon::native::modules",
                                        module = %path.display(),
                                        error = %memory_err,
                                        "mapped-memory unwind recovery failed"
                                    );
                                    return Err(file_err);
                                }
                            }
                        }
                        None => return Err(file_err),
                    },
                }
            }
        };
        let section_info = Arc::new(info);
        self.elf_cache
            .insert(path.to_path_buf(), Arc::clone(&section_info));
        Ok(section_info)
    }

    fn elf_section_source(&self, path: &Path) -> Result<ElfSectionSource> {
        let mut backing = None;
        let mut identity = None;
        let mut header_avma = None;
        let multiple_images = || Error::ModuleState {
            operation: "ELF unwind metadata loading",
            detail: format!("multiple mapped images share {}", path.display()),
        };
        for module in self.modules.iter().filter(|module| module.path == path) {
            if identity
                .replace(module.file_identity)
                .is_some_and(|previous| previous != module.file_identity)
            {
                return Err(multiple_images());
            }
            if backing
                .replace(module.backing)
                .is_some_and(|previous| previous != module.backing)
            {
                return Err(multiple_images());
            }
            if module.file_off_start == 0 {
                if module.backing == super::MappingBacking::Deleted
                    && header_avma.is_some_and(|previous| previous != module.avma_range.start)
                {
                    return Err(multiple_images());
                }
                header_avma.get_or_insert(module.avma_range.start);
            }
        }

        let backing = backing.ok_or_else(|| Error::ModuleState {
            operation: "ELF unwind metadata loading",
            detail: format!("no mapped image for {}", path.display()),
        })?;
        match backing {
            super::MappingBacking::Linked => Ok(ElfSectionSource::File { header_avma }),
            super::MappingBacking::Deleted => {
                let header_avma = header_avma.ok_or_else(|| Error::ModuleState {
                    operation: "ELF unwind metadata loading",
                    detail: format!("no ELF header mapping for {}", path.display()),
                })?;
                Ok(ElfSectionSource::MappedMemory { header_avma })
            }
        }
    }

    fn load_elf_sections_from_memory(
        &self,
        path: &Path,
        header_avma: u64,
    ) -> Result<ElfSectionInfo> {
        let info = super::elf_loader::load_elf_sections_from_memory(&self.process, header_avma)?;
        tracing::debug!(
            target: "chronon::native::modules",
            module = %path.display(),
            "recovered unwind sections from mapped memory"
        );
        Ok(info)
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

    /// Lazily build framehop modules for the executable mapping containing `addr`.
    /// `metadata_path` is `Some` only when ELF metadata was newly attached
    /// (caller must refresh symbol modules for that path before symbolization).
    ///
    /// Each path is attempted once until a mapping refresh or exec reset.
    /// `metadata_path` must be applied to the symbolizer before it handles the
    /// current address.
    pub fn ensure_unwind_modules_for_address(&mut self, addr: u64) -> EnsureUnwindModulesResult {
        let Some(module) = self.attempted_mappings.visit(&self.modules, addr) else {
            return EnsureUnwindModulesResult::default();
        };
        if self
            .framehop_attempted_paths
            .contains(module.path.as_path())
        {
            return EnsureUnwindModulesResult::default();
        }
        let path = module.path.clone();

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
                return EnsureUnwindModulesResult::default();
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

        EnsureUnwindModulesResult {
            path_modules,
            metadata_path,
        }
    }
    /// Unwind a live capture, loading ordinary metadata and retrying changed JIT CFI once.
    /// Discovered metadata paths remain available even if unwinding fails.
    pub fn unwind<R, E, F>(
        &mut self,
        core: &mut NativeUnwinderCore,
        regs: &CapturedRegs,
        read_memory: &mut R,
        metadata_paths: &mut HashSet<PathBuf>,
        mut is_python_runtime: F,
    ) -> Result<RawNativeStack>
    where
        R: FnMut(u64) -> std::result::Result<u64, E>,
        F: FnMut(u64) -> bool,
    {
        let load_modules = |manager: &mut Self, paths: &mut HashSet<PathBuf>, addr| {
            let loaded = manager.ensure_unwind_modules_for_address(addr);
            if let Some(path) = loaded.metadata_path {
                paths.insert(path);
            }
            loaded.path_modules
        };
        let mut result = core.unwind_with_memory_reader_raw_lazy(
            regs,
            read_memory,
            |addr| load_modules(self, metadata_paths, addr),
            &mut is_python_runtime,
        );
        if let Some(address) = core.jit_refresh_address() {
            if self.refresh_jit_for_address(address, core) {
                result = core.retry_with_memory_reader_raw_lazy(
                    regs,
                    read_memory,
                    |addr| load_modules(self, metadata_paths, addr),
                    &mut is_python_runtime,
                );
            }
        }
        result
    }

    /// Initialize JIT state for a direct unwind without refreshing symbols mid-batch.
    pub fn initialize_jit_modules(
        &mut self,
        core: &mut NativeUnwinderCore,
    ) -> Option<Vec<JitSymbol>> {
        #[cfg(target_pointer_width = "64")]
        self.jit_reader
            .registry
            .initialize(self.generation, &self.modules);
        self.apply_jit_updates(core)
    }

    #[cfg(target_pointer_width = "64")]
    /// Poll registrations and publish removals before taking a native sample.
    ///
    /// Returns the complete symbol snapshot when registrations change, after
    /// retiring old unwind modules.
    pub fn poll_jit_modules(&mut self, core: &mut NativeUnwinderCore) -> Option<Vec<JitSymbol>> {
        self.jit_reader
            .registry
            .refresh(self.generation, &self.modules);
        self.apply_jit_updates(core)
    }

    /// Reload changed live CFI for a known JIT frame before retrying its capture.
    fn refresh_jit_for_address(&mut self, address: u64, core: &mut NativeUnwinderCore) -> bool {
        #[cfg(target_pointer_width = "64")]
        if self.jit_reader.registry.refresh_for_address(address) {
            // This refresh changes only unwind rules, preserving symbol identities.
            self.jit_reader.apply_updates(core);
            return true;
        }
        let _ = (address, core);
        false
    }

    #[cfg(target_pointer_width = "64")]
    /// Publish staged JIT registration changes.
    ///
    /// Return a complete symbol snapshot only when registrations changed.
    /// This does not poll the target; it drains updates from the last refresh.
    fn apply_jit_updates(&mut self, core: &mut NativeUnwinderCore) -> Option<Vec<JitSymbol>> {
        self.jit_reader.apply_updates(core)
    }

    #[cfg(not(target_pointer_width = "64"))]
    /// Return no JIT updates on unsupported pointer widths.
    pub fn poll_jit_modules(&mut self, _core: &mut NativeUnwinderCore) -> Option<Vec<JitSymbol>> {
        None
    }

    #[cfg(not(target_pointer_width = "64"))]
    /// Return no lazy JIT updates on unsupported pointer widths.
    fn apply_jit_updates(&mut self, _core: &mut NativeUnwinderCore) -> Option<Vec<JitSymbol>> {
        None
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
        self.modules.find(addr)
    }
}

#[cfg(test)]
#[path = "modules_tests.rs"]
mod tests;
