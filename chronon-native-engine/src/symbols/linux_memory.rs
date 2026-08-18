//! Symbol recovery for deleted Linux mappings.

use super::linux_backend::recovery_header_avma;
use super::SymbolizerWrapper;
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
    pub(super) start: A,
    pub(super) end: A,
    pub(super) name_start: u32,
    pub(super) name_len: u32,
}

#[cfg(target_os = "linux")]
pub(super) type MemSymEntry = SymEntry<u32>;

#[cfg(target_os = "linux")]
pub(super) trait SymAddr: Copy + Ord + Into<u64> {
    fn next(self) -> Self;
}

#[cfg(target_os = "linux")]
impl SymAddr for u32 {
    fn next(self) -> Self {
        self.saturating_add(1)
    }
}

#[cfg(target_os = "linux")]
impl SymAddr for u64 {
    fn next(self) -> Self {
        self.saturating_add(1)
    }
}

#[cfg(target_os = "linux")]
impl<A> SymEntry<A>
where
    A: SymAddr + TryFrom<u64>,
{
    fn new(start: u64, end: u64, name: Range<u32>) -> Option<Self> {
        let compact_start = A::try_from(start).ok()?;
        A::try_from(start.saturating_add(1)).ok()?;
        Some(Self {
            start: compact_start,
            end: A::try_from(end).ok()?,
            name_start: name.start,
            name_len: name.end.checked_sub(name.start)?,
        })
    }
}

#[cfg(target_os = "linux")]
fn addresses_fit_compact(funcs: &[(u64, u64, &str)]) -> bool {
    funcs
        .iter()
        .all(|&(start, end, _)| SymEntry::<u32>::new(start, end, 0..0).is_some())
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

    pub(super) fn get(&self, name_start: u32, name_len: u32) -> Option<&str> {
        std::str::from_utf8(name_bytes(self.store(), name_start, name_len)?).ok()
    }
}

#[cfg(target_os = "linux")]
fn name_bytes(store: &[u8], name_start: u32, name_len: u32) -> Option<&[u8]> {
    let start = name_start as usize;
    store.get(start..start.checked_add(name_len as usize)?)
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

    pub(super) fn from_entries(mut funcs: Vec<(u64, u64, &str)>) -> Option<Self> {
        canonicalize_functions(&mut funcs)?;
        let name_bytes = funcs
            .iter()
            .try_fold(0usize, |total, entry| total.checked_add(entry.2.len()))?;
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
                    .map(|e| (e.start.into(), names.get(e.name_start, e.name_len))),
            ),
            SymEntries::Wide(funcs) => Box::new(
                funcs
                    .iter()
                    .map(|e| (e.start, names.get(e.name_start, e.name_len))),
            ),
        }
    }

    #[cfg(test)]
    pub(super) fn is_compact(&self) -> bool {
        matches!(self.funcs, SymEntries::Compact(_))
    }
}

#[cfg(target_os = "linux")]
fn canonicalize_functions(funcs: &mut Vec<(u64, u64, &str)>) -> Option<()> {
    if funcs.is_empty() {
        return None;
    }
    funcs.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(b.2)));
    funcs.dedup_by_key(|entry| entry.0);
    for i in 0..funcs.len() {
        if funcs[i].1 <= funcs[i].0 {
            let floor = funcs[i].0.saturating_add(1);
            let next = funcs.get(i + 1).map_or(floor, |entry| entry.0);
            funcs[i].1 = next.max(floor);
        }
    }
    Some(())
}

#[cfg(target_os = "linux")]
fn copied_entries<A>(funcs: &[(u64, u64, &str)], names: &mut String) -> Option<Vec<SymEntry<A>>>
where
    A: SymAddr + TryFrom<u64>,
{
    let mut entries = Vec::with_capacity(funcs.len());
    for &(start, end, name) in funcs {
        let name_start = u32::try_from(names.len()).ok()?;
        names.push_str(name);
        let name_end = u32::try_from(names.len()).ok()?;
        entries.push(SymEntry::new(start, end, name_start..name_end)?);
    }
    Some(entries)
}

#[cfg(target_os = "linux")]
fn sorted_entries<A: SymAddr>(
    names: &[u8],
    mut funcs: Vec<SymEntry<A>>,
) -> Option<Box<[SymEntry<A>]>> {
    if funcs.is_empty() {
        return None;
    }
    let name = |entry: &SymEntry<A>| name_bytes(names, entry.name_start, entry.name_len);
    funcs.sort_unstable_by(|a, b| a.start.cmp(&b.start).then_with(|| name(a).cmp(&name(b))));
    funcs.dedup_by_key(|entry| entry.start);
    for i in 0..funcs.len() {
        if funcs[i].end <= funcs[i].start {
            let floor = funcs[i].start.next();
            let next = funcs.get(i + 1).map_or(floor, |e| e.start);
            funcs[i].end = next.max(floor);
        }
    }
    Some(funcs.into_boxed_slice())
}

#[cfg(target_os = "linux")]
fn lookup_entry<'names, A: SymAddr>(
    funcs: &[SymEntry<A>],
    names: &'names SymbolNames,
    svma: u64,
) -> Option<&'names str> {
    let idx = funcs
        .partition_point(|entry| entry.start.into() <= svma)
        .checked_sub(1)?;
    let entry = &funcs[idx];
    if svma < entry.start.into() || svma >= entry.end.into() {
        return None;
    }
    names.get(entry.name_start, entry.name_len)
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
fn visit_elf_functions<'data>(
    object: &object::File<'data>,
    scope: ElfSymbolScope,
    mut visit: impl FnMut((u64, u64, &'data str)) -> Option<()>,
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
fn collect_borrowed_elf_entries<'data, A>(
    object: &object::File<'data>,
    scope: ElfSymbolScope,
    data: &[u8],
    capacity: usize,
) -> Option<Vec<SymEntry<A>>>
where
    A: SymAddr + TryFrom<u64>,
{
    let mut entries = Vec::with_capacity(capacity);
    visit_elf_functions(object, scope, |(start, end, name)| {
        entries.push(SymEntry::new(start, end, symbol_name_offset(data, name)?)?);
        Some(())
    })?;
    Some(entries)
}

#[cfg(target_os = "linux")]
fn collect_elf_functions<'data>(
    object: &object::File<'data>,
    scope: ElfSymbolScope,
    capacity: usize,
) -> Option<Vec<(u64, u64, &'data str)>> {
    let mut funcs = Vec::with_capacity(capacity);
    visit_elf_functions(object, scope, |entry| {
        funcs.push(entry);
        Some(())
    })?;
    Some(funcs)
}

#[cfg(target_os = "linux")]
pub(super) fn elf_function_table(path: &Path, scope: ElfSymbolScope) -> Option<MemSymTable> {
    let file = std::fs::File::open(path).ok()?;
    // SAFETY: same contract as `with_elf_object`: module files are mapped
    // read-only and are not expected to be truncated while profiling.
    let mmap = unsafe { memmap2::MmapOptions::new().map(&file) }.ok()?;
    let object = object::File::parse(&mmap[..]).ok()?;
    let dynamic_capacity = object.dynamic_symbols().size_hint().0;
    let capacity = match scope {
        ElfSymbolScope::Dynamic => dynamic_capacity,
        ElfSymbolScope::All => object.symbols().size_hint().0.max(dynamic_capacity),
    };
    let entries = collect_borrowed_elf_entries::<u32>(&object, scope, &mmap, capacity)
        .and_then(|entries| sorted_entries(&mmap, entries))
        .map(SymEntries::Compact)
        .or_else(|| {
            collect_borrowed_elf_entries::<u64>(&object, scope, &mmap, capacity)
                .and_then(|entries| sorted_entries(&mmap, entries))
                .map(SymEntries::Wide)
        });
    match entries {
        Some(entries) => {
            drop(object);
            Some(MemSymTable {
                funcs: entries,
                names: SymbolNames::Mapped(mmap),
            })
        }
        None => MemSymTable::from_entries(collect_elf_functions(&object, scope, capacity)?),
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
