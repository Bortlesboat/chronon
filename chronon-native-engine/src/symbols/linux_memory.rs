//! Symbol recovery for deleted Linux mappings.

use super::linux_backend::recovery_header_avma;
use super::SymbolizerWrapper;
use crate::{ModuleImageBase, NativeSymbolizationMode};
use object::Object;
use std::ops::Range;
use std::path::Path;
use std::rc::Rc;
use wholesym::SymbolMap as WholeSymbolMap;

#[cfg(target_os = "linux")]
pub(super) struct MemSymTable {
    pub(super) funcs: Box<[MemSymEntry]>,
    pub(super) names: Box<str>,
}

#[cfg(target_os = "linux")]
pub(super) struct MemSymEntry {
    pub(super) start: u64,
    end: u64,
    pub(super) name: Range<u32>,
}

#[cfg(target_os = "linux")]
impl MemSymTable {
    pub(super) fn build(syms: Vec<crate::linux::elf_loader::MemFuncSym>) -> Option<Self> {
        Self::from_entries(
            syms.iter()
                .map(|symbol| {
                    (
                        symbol.svma_start,
                        symbol.svma_start.saturating_add(symbol.size),
                        symbol.name.as_str(),
                    )
                })
                .collect(),
        )
    }

    fn from_entries(mut funcs: Vec<(u64, u64, &str)>) -> Option<Self> {
        if funcs.is_empty() {
            return None;
        }
        funcs.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(b.2)));
        funcs.dedup_by_key(|entry| entry.0);
        for i in 0..funcs.len() {
            if funcs[i].1 <= funcs[i].0 {
                let floor = funcs[i].0.saturating_add(1);
                let next = funcs.get(i + 1).map_or(floor, |e| e.0);
                funcs[i].1 = next.max(floor);
            }
        }

        let name_bytes = funcs
            .iter()
            .try_fold(0usize, |total, entry| total.checked_add(entry.2.len()))?;
        let mut names = String::with_capacity(name_bytes);
        let mut entries = Vec::with_capacity(funcs.len());
        for (start, end, name) in funcs {
            let name_start = u32::try_from(names.len()).ok()?;
            names.push_str(name);
            let name_end = u32::try_from(names.len()).ok()?;
            entries.push(MemSymEntry {
                start,
                end,
                name: name_start..name_end,
            });
        }
        Some(Self {
            funcs: entries.into_boxed_slice(),
            names: names.into_boxed_str(),
        })
    }

    pub(super) fn lookup(&self, svma: u64) -> Option<&str> {
        let idx = self
            .funcs
            .partition_point(|entry| entry.start <= svma)
            .checked_sub(1)?;
        let entry = &self.funcs[idx];
        (svma >= entry.start && svma < entry.end)
            .then(|| &self.names[entry.name.start as usize..entry.name.end as usize])
    }
}

#[cfg(target_os = "linux")]
fn elf_symbol_entry<'data>(
    symbol: impl object::ObjectSymbol<'data>,
) -> Option<(u64, u64, &'data str)> {
    use object::{SymbolKind, SymbolSection};

    // Do not use is_definition(): it excludes ELF IFUNC resolvers such as memcpy.
    if !matches!(symbol.section(), SymbolSection::Section(_))
        || symbol.address() == 0
        || symbol.kind() != SymbolKind::Text
    {
        return None;
    }
    let name = symbol.name().ok()?;
    if name.is_empty() {
        return None;
    }
    let start = symbol.address();
    Some((start, start.saturating_add(symbol.size()), name))
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
pub(super) enum ElfSymbolScope {
    Dynamic,
    All,
}

#[cfg(target_os = "linux")]
impl ElfSymbolScope {
    pub(super) fn for_direct_mode(mode: NativeSymbolizationMode) -> Option<Self> {
        match mode {
            NativeSymbolizationMode::Dynsym => Some(Self::Dynamic),
            NativeSymbolizationMode::Functions => Some(Self::All),
            NativeSymbolizationMode::Full => None,
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) fn elf_function_table(path: &Path, scope: ElfSymbolScope) -> Option<MemSymTable> {
    super::linux_backend::with_elf_object(path, |object| {
        let mut funcs: Vec<_> = object
            .dynamic_symbols()
            .filter_map(elf_symbol_entry)
            .collect();
        if matches!(scope, ElfSymbolScope::All) {
            funcs.extend(object.symbols().filter_map(elf_symbol_entry));
        }
        MemSymTable::from_entries(funcs)
    })
    .ok()
    .flatten()
}

impl SymbolizerWrapper {
    #[cfg(target_os = "linux")]
    pub(super) fn lookup_function_symbol(
        &mut self,
        path: &Path,
        image_base: ModuleImageBase,
        svma: u64,
        scope: ElfSymbolScope,
    ) -> Option<String> {
        self.ensure_function_symbols_loaded(path, image_base, scope);
        self.image_states
            .get(path)?
            .function_symbols
            .get()?
            .lookup(svma)
            .map(wholesym::samply_symbols::demangle_any)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn ensure_function_symbols_loaded(
        &mut self,
        path: &Path,
        image_base: ModuleImageBase,
        scope: ElfSymbolScope,
    ) {
        if self
            .image_states
            .get(path)
            .is_some_and(|state| state.function_symbols.is_attempted())
        {
            return;
        }

        let on_disk = path.exists();
        let symbols = if on_disk {
            elf_function_table(path, scope)
        } else {
            match crate::linux::elf_loader::load_dynamic_symbols_from_memory(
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
            }
        };
        if !on_disk && symbols.is_some() {
            tracing::debug!(
                target: "chronon::native::symbols",
                module = %path.display(),
                "recovered exported symbols from mapped .dynsym"
            );
        }
        let state = &mut self
            .image_states
            .entry(path.to_path_buf())
            .or_default()
            .function_symbols;
        match symbols {
            Some(symbols) => state.store(symbols),
            None => state.store_failure(),
        }
    }

    /// For a deleted module, recover its build ID from memory and load the
    /// matching debug file into the wholesym map cache. Caches None outcomes
    /// too so we don't retry every sample.
    #[cfg(target_os = "linux")]
    pub(super) fn ensure_memory_symbol_map(&mut self, path: &Path, image_base: ModuleImageBase) {
        let loaded = self
            .image_states
            .get(path)
            .is_some_and(|state| state.symbol_map.is_attempted());
        if loaded {
            return;
        }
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
            Ok(None) => self.fail_symbol_map(path),
            Err(error) => {
                tracing::debug!(
                    target: "chronon::native::symbols",
                    module = %path.display(),
                    error = %error,
                    "failed to recover symbol map from mapped memory"
                );
                self.fail_symbol_map(path);
            }
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn fail_symbol_map(&mut self, path: &Path) {
        self.image_states
            .entry(path.to_path_buf())
            .or_default()
            .symbol_map
            .store_failure();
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
