//! Symbol recovery for deleted Linux mappings.

use super::linux_backend::{
    find_linux_debug_file_for_build_id, read_linux_build_id, recovery_header_avma,
};
use super::{AttemptState, LoadState, SymbolizerWrapper};
use crate::linux::MappingBacking;
use crate::{ModuleImageBase, NativeSymbolizationMode};
use memmap2::Mmap;
use object::Object;
use std::ops::Range;
use std::path::Path;
use std::rc::Rc;
use wholesym::SymbolMap as WholeSymbolMap;

#[cfg(target_os = "linux")]
pub(super) struct MemSymTable {
    pub(super) funcs: SymEntries,
    pub(super) names: SymbolNames,
}

#[cfg(target_os = "linux")]
pub(super) enum SymEntries {
    Compact(Box<[MemSymEntry]>),
    Wide(Box<[SymEntry<u64>]>),
}

#[cfg(target_os = "linux")]
pub(super) struct SymEntry<A> {
    pub(super) address: Range<A>,
    pub(super) name: Range<u32>,
}

pub(super) struct ElfFunction<'a> {
    address: Range<u64>,
    name: &'a str,
}

#[cfg(target_os = "linux")]
pub(super) type MemSymEntry = SymEntry<u32>;

#[cfg(target_os = "linux")]
pub(super) trait SymAddr: Copy + Ord + Into<u64> {}

#[cfg(target_os = "linux")]
impl SymAddr for u32 {}

#[cfg(target_os = "linux")]
impl SymAddr for u64 {}

#[cfg(target_os = "linux")]
impl<A> SymEntry<A>
where
    A: SymAddr + TryFrom<u64>,
{
    fn new(address: Range<u64>, name: Range<u32>) -> Option<Self> {
        let start = A::try_from(address.start).ok()?;
        A::try_from(address.start.saturating_add(1)).ok()?;
        Some(Self {
            address: start..A::try_from(address.end).ok()?,
            name,
        })
    }
}

#[cfg(target_os = "linux")]
fn addresses_fit_compact(funcs: &[ElfFunction<'_>]) -> bool {
    funcs
        .iter()
        .all(|function| SymEntry::<u32>::new(function.address.clone(), 0..0).is_some())
}

#[cfg(target_os = "linux")]
pub(super) enum SymbolNames {
    Mapped(Mmap),
    Owned(Box<str>),
}

#[cfg(target_os = "linux")]
impl SymbolNames {
    fn store(&self) -> &[u8] {
        match self {
            Self::Mapped(mmap) => mmap,
            Self::Owned(names) => names.as_bytes(),
        }
    }

    pub(super) fn get(&self, name: &Range<u32>) -> Option<&str> {
        std::str::from_utf8(name_bytes(self.store(), name)?).ok()
    }
}

#[cfg(target_os = "linux")]
fn name_bytes<'a>(store: &'a [u8], name: &Range<u32>) -> Option<&'a [u8]> {
    store.get(name.start as usize..name.end as usize)
}

#[cfg(target_os = "linux")]
pub(super) fn symbol_name_offset(data: &[u8], name: &str) -> Option<Range<u32>> {
    let base = data.as_ptr() as usize;
    let start = (name.as_ptr() as usize).checked_sub(base)?;
    let end = start.checked_add(name.len())?;
    if end > data.len() {
        return None;
    }
    Some(u32::try_from(start).ok()?..u32::try_from(end).ok()?)
}

#[cfg(target_os = "linux")]
impl MemSymTable {
    pub(super) fn build(syms: Vec<crate::linux::elf_loader::MemFuncSym>) -> Option<Self> {
        Self::from_functions(
            syms.iter()
                .map(|symbol| ElfFunction {
                    address: symbol.svma_start..symbol.svma_start.saturating_add(symbol.size),
                    name: symbol.name.as_str(),
                })
                .collect(),
        )
    }

    fn from_functions(mut funcs: Vec<ElfFunction<'_>>) -> Option<Self> {
        canonicalize_functions(&mut funcs)?;
        Self::from_canonical_functions(funcs)
    }

    fn from_canonical_functions(funcs: Vec<ElfFunction<'_>>) -> Option<Self> {
        let name_bytes = funcs
            .iter()
            .try_fold(0usize, |total, entry| total.checked_add(entry.name.len()))?;
        let mut names = String::with_capacity(name_bytes);
        let entries = if addresses_fit_compact(&funcs) {
            let entries = copied_entries::<u32>(&funcs, &mut names)?;
            SymEntries::Compact(entries.into_boxed_slice())
        } else {
            let entries = copied_entries::<u64>(&funcs, &mut names)?;
            SymEntries::Wide(entries.into_boxed_slice())
        };
        Some(Self {
            funcs: entries,
            names: SymbolNames::Owned(names.into_boxed_str()),
        })
    }

    #[cfg(test)]
    pub(super) fn from_entries(funcs: Vec<(u64, u64, &str)>) -> Option<Self> {
        Self::from_functions(
            funcs
                .into_iter()
                .map(|(start, end, name)| ElfFunction {
                    address: start..end,
                    name,
                })
                .collect(),
        )
    }

    pub(super) fn lookup(&self, svma: u64) -> Option<&str> {
        match &self.funcs {
            SymEntries::Compact(funcs) => lookup_entry(funcs, &self.names, svma),
            SymEntries::Wide(funcs) => lookup_entry(funcs, &self.names, svma),
        }
    }

    #[cfg(test)]
    pub(super) fn entries(&self) -> Box<dyn Iterator<Item = (u64, Option<&str>)> + '_> {
        let names = &self.names;
        match &self.funcs {
            SymEntries::Compact(funcs) => Box::new(
                funcs
                    .iter()
                    .map(|e| (e.address.start.into(), names.get(&e.name))),
            ),
            SymEntries::Wide(funcs) => {
                Box::new(funcs.iter().map(|e| (e.address.start, names.get(&e.name))))
            }
        }
    }

    #[cfg(test)]
    pub(super) fn is_compact(&self) -> bool {
        matches!(self.funcs, SymEntries::Compact(_))
    }
}

#[cfg(target_os = "linux")]
fn canonicalize_functions(funcs: &mut Vec<ElfFunction<'_>>) -> Option<()> {
    if funcs.is_empty() {
        return None;
    }
    funcs.sort_unstable_by(|a, b| {
        a.address
            .start
            .cmp(&b.address.start)
            .then_with(|| a.name.cmp(b.name))
    });
    funcs.dedup_by_key(|entry| entry.address.start);
    for i in 0..funcs.len() {
        if funcs[i].address.end <= funcs[i].address.start {
            let floor = funcs[i].address.start.saturating_add(1);
            let next = funcs.get(i + 1).map_or(floor, |entry| entry.address.start);
            funcs[i].address.end = next.max(floor);
        }
    }
    Some(())
}

#[cfg(target_os = "linux")]
fn copied_entries<A>(funcs: &[ElfFunction<'_>], names: &mut String) -> Option<Vec<SymEntry<A>>>
where
    A: SymAddr + TryFrom<u64>,
{
    let mut entries = Vec::with_capacity(funcs.len());
    for function in funcs {
        let name_start = u32::try_from(names.len()).ok()?;
        names.push_str(function.name);
        let name_end = u32::try_from(names.len()).ok()?;
        entries.push(SymEntry::new(
            function.address.clone(),
            name_start..name_end,
        )?);
    }
    Some(entries)
}

#[cfg(target_os = "linux")]
fn lookup_entry<'names, A: SymAddr>(
    funcs: &[SymEntry<A>],
    names: &'names SymbolNames,
    svma: u64,
) -> Option<&'names str> {
    let idx = funcs
        .partition_point(|entry| entry.address.start.into() <= svma)
        .checked_sub(1)?;
    let entry = &funcs[idx];
    if svma < entry.address.start.into() || svma >= entry.address.end.into() {
        return None;
    }
    names.get(&entry.name)
}

#[cfg(target_os = "linux")]
fn elf_symbol_entry<'data>(symbol: impl object::ObjectSymbol<'data>) -> Option<ElfFunction<'data>> {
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
    Some(ElfFunction {
        address: start..start.saturating_add(symbol.size()),
        name,
    })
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
fn visit_elf_functions<'data>(
    object: &object::File<'data>,
    scope: ElfSymbolScope,
    mut visit: impl FnMut(ElfFunction<'data>) -> Option<()>,
) -> Option<()> {
    if matches!(scope, ElfSymbolScope::All) {
        let mut found = false;
        for entry in object.symbols().filter_map(elf_symbol_entry) {
            found = true;
            visit(entry)?;
        }
        if found {
            return Some(());
        }
    }
    for entry in object.dynamic_symbols().filter_map(elf_symbol_entry) {
        visit(entry)?;
    }
    Some(())
}

#[cfg(target_os = "linux")]
fn borrowed_elf_entries<A>(functions: &[ElfFunction<'_>], data: &[u8]) -> Option<Box<[SymEntry<A>]>>
where
    A: SymAddr + TryFrom<u64>,
{
    let mut entries = Vec::with_capacity(functions.len());
    for function in functions {
        entries.push(SymEntry::new(
            function.address.clone(),
            symbol_name_offset(data, function.name)?,
        )?);
    }
    Some(entries.into_boxed_slice())
}

#[cfg(target_os = "linux")]
fn collect_elf_functions<'data>(
    object: &object::File<'data>,
    scope: ElfSymbolScope,
    capacity: usize,
) -> Option<Vec<ElfFunction<'data>>> {
    let mut funcs = Vec::with_capacity(capacity);
    visit_elf_functions(object, scope, |entry| {
        funcs.push(entry);
        Some(())
    })?;
    Some(funcs)
}

#[cfg(target_os = "linux")]
#[cfg(test)]
pub(super) fn elf_function_table(path: &Path, scope: ElfSymbolScope) -> Option<MemSymTable> {
    elf_function_table_for_image(path, scope, None)
}

#[cfg(target_os = "linux")]
fn elf_function_table_for_image(
    path: &Path,
    scope: ElfSymbolScope,
    expected_build_id: Option<&[u8]>,
) -> Option<MemSymTable> {
    let file = std::fs::File::open(path).ok()?;
    // SAFETY: same contract as `with_elf_object`: module files are mapped
    // read-only and are not expected to be truncated while profiling.
    let mmap = unsafe { memmap2::MmapOptions::new().map(&file) }.ok()?;
    let object = object::File::parse(&mmap[..]).ok()?;
    if expected_build_id.is_some_and(|expected| object.build_id().ok().flatten() != Some(expected))
    {
        return None;
    }
    let dynamic_capacity = object.dynamic_symbols().size_hint().0;
    let capacity = match scope {
        ElfSymbolScope::Dynamic => dynamic_capacity,
        ElfSymbolScope::All => object.symbols().size_hint().0.max(dynamic_capacity),
    };
    let mut functions = collect_elf_functions(&object, scope, capacity)?;
    canonicalize_functions(&mut functions)?;
    let entries = if addresses_fit_compact(&functions) {
        borrowed_elf_entries::<u32>(&functions, &mmap).map(SymEntries::Compact)
    } else {
        borrowed_elf_entries::<u64>(&functions, &mmap).map(SymEntries::Wide)
    };
    match entries {
        Some(entries) => {
            drop(object);
            Some(MemSymTable {
                funcs: entries,
                names: SymbolNames::Mapped(mmap),
            })
        }
        None => MemSymTable::from_canonical_functions(functions),
    }
}

impl SymbolizerWrapper {
    #[cfg(target_os = "linux")]
    pub(super) fn lookup_function_symbol(
        &mut self,
        path: &Path,
        image_base: ModuleImageBase,
        svma: u64,
        scope: ElfSymbolScope,
        backing: MappingBacking,
    ) -> Option<String> {
        self.ensure_function_symbols_loaded(path, image_base, scope, backing);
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
        backing: MappingBacking,
    ) {
        if self
            .image_states
            .get(path)
            .is_some_and(|state| state.function_symbols.is_attempted())
        {
            return;
        }

        let mapped_build_id = crate::linux::elf_loader::load_build_id_from_memory(
            &self.process,
            recovery_header_avma(image_base),
        )
        .ok()
        .map(|build_id| build_id.bytes);
        let use_mapped_image = backing == MappingBacking::Deleted
            || mapped_build_id.as_ref().is_some_and(|expected| {
                read_linux_build_id(path).as_deref() != Some(expected.as_slice())
            });
        let detached_debug_file = if matches!(scope, ElfSymbolScope::All) {
            if let Some(build_id) = &mapped_build_id {
                find_linux_debug_file_for_build_id(build_id, &self.local_debug_dirs)
            } else if use_mapped_image {
                None
            } else {
                self.ensure_linux_debug_file(path);
                self.image_states
                    .get(path)
                    .and_then(|state| state.debug_file.get().cloned())
            }
        } else {
            None
        };
        let symbols = detached_debug_file
            .as_deref()
            .and_then(|debug_file| {
                elf_function_table_for_image(debug_file, scope, mapped_build_id.as_deref())
            })
            .or_else(|| {
                (!use_mapped_image)
                    .then(|| elf_function_table_for_image(path, scope, mapped_build_id.as_deref()))
                    .flatten()
            })
            .or_else(|| {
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
            });
        if use_mapped_image && symbols.is_some() && detached_debug_file.is_none() {
            tracing::debug!(
                target: "chronon::native::symbols",
                module = %path.display(),
                "recovered exported symbols from mapped .dynsym"
            );
        }
        let state = &mut self.image_state_mut(path).function_symbols;
        match symbols {
            Some(symbols) => state.store(symbols),
            None => state.store_failure(),
        }
    }

    /// For a deleted module, recover its build ID from memory and load the
    /// matching debug file into the wholesym map cache. Caches None outcomes
    /// too so we don't retry every sample.
    #[cfg(target_os = "linux")]
    pub(super) fn ensure_memory_symbol_map(
        &mut self,
        path: &Path,
        image_base: ModuleImageBase,
        backing: MappingBacking,
    ) {
        if self
            .image_states
            .get(path)
            .is_some_and(|state| state.symbol_map.get().is_some())
        {
            return;
        }
        if backing == MappingBacking::Linked {
            let mapped_build_id = crate::linux::elf_loader::load_build_id_from_memory(
                &self.process,
                recovery_header_avma(image_base),
            )
            .ok()
            .map(|build_id| build_id.bytes);
            let path_matches = || {
                mapped_build_id.as_ref().is_none_or(|expected| {
                    read_linux_build_id(path).as_deref() == Some(expected.as_slice())
                })
            };
            if path_matches() {
                self.ensure_symbol_map_loaded(path);
            }
            let loaded = self
                .image_states
                .get(path)
                .is_some_and(|state| state.symbol_map.get().is_some());
            if loaded && path_matches() {
                return;
            }
            if loaded {
                self.image_state_mut(path).symbol_map = LoadState::Unloaded;
            }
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
            state.symbol_map.get().is_none()
                && matches!(state.memory_symbol_map, AttemptState::Pending)
        });
        if !should_attempt {
            return;
        }
        self.image_state_mut(path).memory_symbol_map = AttemptState::Complete;
        match self.recover_symbol_map_from_memory(path, recovery_header_avma(image_base)) {
            Ok(Some(map)) => {
                tracing::debug!(
                    target: "chronon::native::symbols",
                    module = %path.display(),
                    "loaded debug file via build ID recovered from mapped memory"
                );
                // Recovered from this process's memory, so it is not shareable
                // with symbolizers for other processes.
                self.image_state_mut(path).symbol_map.store(Rc::new(map));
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
        self.image_state_mut(path).symbol_map.store_failure();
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
