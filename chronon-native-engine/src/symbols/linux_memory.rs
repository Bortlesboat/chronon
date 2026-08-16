//! Symbol recovery for deleted Linux mappings.

use super::linux_backend::recovery_header_avma;
use super::SymbolizerWrapper;
use crate::ModuleImageBase;
use std::path::Path;
use std::rc::Rc;
use wholesym::SymbolMap as WholeSymbolMap;

/// Memory-recovered `.dynsym` lookup table for a deleted module. SVMA-keyed.
#[cfg(target_os = "linux")]
pub(super) struct MemSymTable {
    /// `(start_svma, end_svma, name)`, sorted by `start_svma`.
    funcs: Box<[(u64, u64, Rc<str>)]>,
}

#[cfg(target_os = "linux")]
impl MemSymTable {
    pub(super) fn build(syms: Vec<crate::linux::elf_loader::MemFuncSym>) -> Option<Self> {
        if syms.is_empty() {
            return None;
        }
        let mut funcs: Vec<(u64, u64, Rc<str>)> = syms
            .into_iter()
            .map(|s| {
                (
                    s.svma_start,
                    s.svma_start.saturating_add(s.size),
                    Rc::from(s.name.as_str()),
                )
            })
            .collect();
        funcs.sort_by_key(|entry| entry.0);
        // Extend zero-size symbols up to the next symbol's start.
        for i in 0..funcs.len() {
            if funcs[i].1 <= funcs[i].0 {
                let next = funcs.get(i + 1).map_or(funcs[i].0 + 1, |e| e.0);
                funcs[i].1 = next.max(funcs[i].0 + 1);
            }
        }
        Some(Self {
            funcs: funcs.into_boxed_slice(),
        })
    }

    pub(super) fn lookup(&self, svma: u64) -> Option<&Rc<str>> {
        let idx = self
            .funcs
            .partition_point(|entry| entry.0 <= svma)
            .checked_sub(1)?;
        let (start, end, name) = &self.funcs[idx];
        (svma >= *start && svma < *end).then_some(name)
    }
}

impl SymbolizerWrapper {
    /// Look up `svma` in the memory-recovered `.dynsym` for a deleted module,
    /// building the table on first miss. No-op when the file still exists.
    #[cfg(target_os = "linux")]
    pub(super) fn lookup_mem_dynsym(
        &mut self,
        path: &Path,
        image_base: ModuleImageBase,
        svma: u64,
    ) -> Option<Rc<str>> {
        self.ensure_mem_dynsym_loaded(path, image_base);
        self.image_states
            .get(path)?
            .mem_dynsym
            .get()?
            .lookup(svma)
            .map(Rc::clone)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn mem_dynsym_attempted(&self, path: &Path) -> bool {
        self.image_states
            .get(path)
            .is_some_and(|state| state.mem_dynsym.is_attempted())
    }

    #[cfg(target_os = "linux")]
    pub(super) fn ensure_mem_dynsym_loaded(&mut self, path: &Path, image_base: ModuleImageBase) {
        if self.mem_dynsym_attempted(path) {
            return;
        }

        if path.exists() {
            self.image_states
                .entry(path.to_path_buf())
                .or_default()
                .mem_dynsym
                .store_failure();
            return;
        }
        self.ensure_mem_dynsym_loaded_from_memory(path, image_base);
    }

    #[cfg(target_os = "linux")]
    pub(super) fn ensure_mem_dynsym_loaded_from_memory(
        &mut self,
        path: &Path,
        image_base: ModuleImageBase,
    ) {
        if self.mem_dynsym_attempted(path) {
            return;
        }

        let table = match crate::linux::elf_loader::load_dynamic_symbols_from_memory(
            &self.process,
            recovery_header_avma(image_base),
        ) {
            Ok(symbols) => MemSymTable::build(symbols),
            Err(error) => {
                tracing::debug!(
                    target: "chronon::native::symbols",
                    module = %path.display(),
                    error = %error,
                    "failed to recover dynamic symbols from mapped memory"
                );
                None
            }
        };
        if table.is_some() {
            tracing::debug!(
                target: "chronon::native::symbols",
                module = %path.display(),
                "recovered exported symbols from mapped .dynsym for deleted module"
            );
        }
        let state = &mut self
            .image_states
            .entry(path.to_path_buf())
            .or_default()
            .mem_dynsym;
        match table {
            Some(table) => state.store(table),
            None => state.store_failure(),
        }
    }

    /// For a deleted module, recover its build ID from memory and load the
    /// matching debug file into the wholesym map cache. Caches None outcomes
    /// too so we don't retry every sample.
    #[cfg(target_os = "linux")]
    pub(super) fn ensure_memory_symbol_map(&mut self, path: &Path, image_base: ModuleImageBase) {
        if path.exists() {
            return;
        }
        self.ensure_memory_symbol_map_loaded(path, image_base);
    }

    #[cfg(target_os = "linux")]
    pub(super) fn ensure_memory_symbol_map_loaded(
        &mut self,
        path: &Path,
        image_base: ModuleImageBase,
    ) {
        let should_attempt = self.image_states.get(path).is_none_or(|state| {
            state.symbol_map.get().is_none() && !state.memory_symbol_map_attempted
        });
        if !should_attempt {
            return;
        }
        self.image_states
            .entry(path.to_path_buf())
            .or_default()
            .memory_symbol_map_attempted = true;
        match self.recover_symbol_map_from_memory(path, recovery_header_avma(image_base)) {
            Ok(Some(map)) => {
                tracing::debug!(
                    target: "chronon::native::symbols",
                    module = %path.display(),
                    "loaded debug file via build ID recovered from mapped memory"
                );
                // Recovered from this process's memory, so it is not shareable
                // with symbolizers for other processes.
                self.image_states
                    .entry(path.to_path_buf())
                    .or_default()
                    .symbol_map
                    .store(Rc::new(map));
            }
            Ok(None) => self
                .image_states
                .entry(path.to_path_buf())
                .or_default()
                .symbol_map
                .store_failure(),
            Err(error) => {
                tracing::debug!(
                    target: "chronon::native::symbols",
                    module = %path.display(),
                    error = %error,
                    "failed to recover symbol map from mapped memory"
                );
                self.image_states
                    .entry(path.to_path_buf())
                    .or_default()
                    .symbol_map
                    .store_failure();
            }
        }
    }

    /// Recover a module's build ID from memory and ask wholesym for the matching
    /// debug file. Registers `LibraryInfo` first so debuginfod/`.build-id`
    /// lookups can use the build ID.
    #[cfg(target_os = "linux")]
    pub(super) fn recover_symbol_map_from_memory(
        &mut self,
        path: &Path,
        header_avma: u64,
    ) -> crate::Result<Option<WholeSymbolMap>> {
        use wholesym::samply_symbols::DebugIdExt;
        use wholesym::{debugid::DebugId, CodeId, ElfBuildId, LibraryInfo};

        let build_id =
            crate::linux::elf_loader::load_build_id_from_memory(&self.process, header_avma)?;
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            return Ok(None);
        };
        let name = name.to_owned();
        let debug_id = DebugId::from_identifier(&build_id.bytes, build_id.little_endian);
        let path_str = path.to_str().map(ToOwned::to_owned);

        self.symbol_manager.add_known_library(LibraryInfo {
            debug_name: Some(name.clone()),
            debug_id: Some(debug_id),
            debug_path: path_str.clone(),
            name: Some(name.clone()),
            code_id: Some(CodeId::ElfBuildId(ElfBuildId::from_bytes(&build_id.bytes))),
            path: path_str,
            arch: None,
        });
        let symbol_map = self
            .runtime
            .block_on(self.symbol_manager.load_symbol_map(&name, debug_id))
            .map_err(|source| crate::Error::SymbolManager {
                operation: "load recovered symbol map",
                path: path.to_path_buf(),
                source: Box::new(source),
            })?;
        Ok(Some(symbol_map))
    }
}
