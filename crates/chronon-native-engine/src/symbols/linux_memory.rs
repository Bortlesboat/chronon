//! Symbol recovery for deleted Linux mappings.

use super::linux_backend::{
    find_linux_debug_file_for_build_id, gnu_debuglink_file, read_linux_build_id,
    recovery_header_avma,
};
use super::{AttemptState, CapturedBuildId, LoadState, ResolvedImage, SymbolizerWrapper};
use crate::linux::MappingBacking;
use crate::{ModuleImageBase, NativeSymbolizationMode};
use memmap2::Mmap;
use object::Object;
use rustc_hash::FxHashSet;
use std::ops::Range;
use std::path::Path;
use std::rc::Rc;
use wholesym::SymbolMap as WholeSymbolMap;

pub(super) struct MemSymTable {
    pub(super) funcs: SymEntries,
    pub(super) names: SymbolNames,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct MappedBuildId {
    bytes: Rc<[u8]>,
    little_endian: bool,
}

#[cfg(test)]
impl MappedBuildId {
    pub(super) fn ptr_eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.bytes, &other.bytes)
    }
}

pub(super) enum SymEntries {
    /// Ranges fit in the low 4 GiB of image-relative address space.
    Compact(Box<[MemSymEntry]>),
    /// At least one range needs a 64-bit image-relative address.
    Wide(Box<[SymEntry<u64>]>),
}

/// A half-open function range and a byte range in the name store.
pub(super) struct SymEntry<A> {
    pub(super) address: Range<A>,
    pub(super) name: Range<u32>,
}

pub(super) struct ElfFunction<'a> {
    address: Range<u64>,
    name: &'a str,
}

pub(super) type MemSymEntry = SymEntry<u32>;

/// Address width accepted by the compact and wide symbol tables.
pub(super) trait SymAddr: Copy + Ord + Into<u64> {
    /// Return the next representable address, saturating at the maximum.
    fn next(self) -> Self;
}

impl SymAddr for u32 {
    fn next(self) -> Self {
        self.saturating_add(1)
    }
}

impl SymAddr for u64 {
    fn next(self) -> Self {
        self.saturating_add(1)
    }
}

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

pub(super) enum SymbolNames {
    /// Names point into the mapped ELF file.
    Mapped(Mmap),
    /// Names were copied while merging or recovering tables.
    Owned(Box<str>),
}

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

fn name_bytes<'a>(store: &'a [u8], name: &Range<u32>) -> Option<&'a [u8]> {
    store.get(name.start as usize..name.end as usize)
}

pub(super) fn symbol_name_offset(data: &[u8], name: &str) -> Option<Range<u32>> {
    let base = data.as_ptr() as usize;
    let start = (name.as_ptr() as usize).checked_sub(base)?;
    let end = start.checked_add(name.len())?;
    if end > data.len() {
        return None;
    }
    Some(u32::try_from(start).ok()?..u32::try_from(end).ok()?)
}

impl MemSymTable {
    pub(super) fn build(symbols: &crate::linux::elf_loader::MemFuncSyms) -> Option<Self> {
        let crate::linux::elf_loader::MemFuncSyms {
            funcs,
            names: source_names,
        } = symbols;
        let funcs = funcs
            .iter()
            .map(|function| {
                Some(ElfFunction {
                    address: function.address.clone(),
                    name: std::str::from_utf8(name_bytes(source_names, &function.name)?).ok()?,
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Self::from_functions(funcs)
    }

    fn from_functions(mut funcs: Vec<ElfFunction<'_>>) -> Option<Self> {
        canonicalize_address_ranges(
            &mut funcs,
            |function| &function.address,
            |function| &mut function.address,
            |a, b| a.name.cmp(b.name),
        )?;
        let (name_bytes, compact) =
            funcs
                .iter()
                .try_fold((0usize, true), |(name_bytes, compact), function| {
                    Some((
                        name_bytes.checked_add(function.name.len())?,
                        compact && SymEntry::<u32>::new(function.address.clone(), 0..0).is_some(),
                    ))
                })?;
        let mut names = String::with_capacity(name_bytes);
        let funcs = if compact {
            SymEntries::Compact(function_entries::<u32>(funcs, &mut names)?.into_boxed_slice())
        } else {
            SymEntries::Wide(function_entries::<u64>(funcs, &mut names)?.into_boxed_slice())
        };
        Some(Self {
            funcs,
            names: SymbolNames::Owned(names.into_boxed_str()),
        })
    }

    pub(super) fn merge(mut tables: Vec<Self>) -> Option<Self> {
        if tables.len() == 1 {
            return tables.pop();
        }
        // A function from an earlier table wins when several tables use its start.
        let mut starts: FxHashSet<_> = tables
            .first()?
            .functions()
            .map(|function| function.address.start)
            .collect();
        if tables[1..]
            .iter()
            .flat_map(Self::functions)
            .all(|function| starts.contains(&function.address.start))
        {
            return tables.into_iter().next();
        }
        let functions = tables[0]
            .functions()
            .chain(
                tables[1..]
                    .iter()
                    .flat_map(Self::functions)
                    .filter(|function| starts.insert(function.address.start)),
            )
            .collect();
        Self::from_functions(functions)
    }

    fn functions(&self) -> Box<dyn Iterator<Item = ElfFunction<'_>> + '_> {
        let names = &self.names;
        match &self.funcs {
            SymEntries::Compact(funcs) => Box::new(funcs.iter().filter_map(|entry| {
                Some(ElfFunction {
                    address: entry.address.start.into()..entry.address.end.into(),
                    name: names.get(&entry.name)?,
                })
            })),
            SymEntries::Wide(funcs) => Box::new(funcs.iter().filter_map(|entry| {
                Some(ElfFunction {
                    address: entry.address.clone(),
                    name: names.get(&entry.name)?,
                })
            })),
        }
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
    pub(super) fn entries(&self) -> Box<dyn Iterator<Item = (u64, &str)> + '_> {
        Box::new(
            self.functions()
                .map(|function| (function.address.start, function.name)),
        )
    }

    #[cfg(test)]
    pub(super) fn is_compact(&self) -> bool {
        matches!(self.funcs, SymEntries::Compact(_))
    }
}

fn canonicalize_address_ranges<T, A>(
    entries: &mut Vec<T>,
    address: impl Fn(&T) -> &Range<A>,
    address_mut: impl Fn(&mut T) -> &mut Range<A>,
    tie_break: impl Fn(&T, &T) -> std::cmp::Ordering,
) -> Option<()>
where
    A: SymAddr,
{
    if entries.is_empty() {
        return None;
    }
    entries.sort_unstable_by(|a, b| {
        address(a)
            .start
            .cmp(&address(b).start)
            .then_with(|| tie_break(a, b))
    });
    // One start must map to one name so lookup can use a binary partition.
    entries.dedup_by_key(|entry| address(entry).start);
    for index in 0..entries.len() {
        let current = address(&entries[index]);
        if current.end <= current.start {
            // Give zero-sized symbols the range up to the next symbol, or one byte.
            let floor = current.start.next();
            let next = entries
                .get(index + 1)
                .map_or(floor, |entry| address(entry).start);
            address_mut(&mut entries[index]).end = next.max(floor);
        }
    }
    Some(())
}

fn function_entries<A>(funcs: Vec<ElfFunction<'_>>, names: &mut String) -> Option<Vec<SymEntry<A>>>
where
    A: SymAddr + TryFrom<u64>,
{
    let mut entries = Vec::with_capacity(funcs.len());
    for function in funcs {
        let name_start = u32::try_from(names.len()).ok()?;
        names.push_str(function.name);
        let name_end = u32::try_from(names.len()).ok()?;
        entries.push(SymEntry::new(function.address, name_start..name_end)?);
    }
    Some(entries)
}

fn lookup_entry<'names, A: SymAddr>(
    funcs: &[SymEntry<A>],
    names: &'names SymbolNames,
    svma: u64,
) -> Option<&'names str> {
    let idx = funcs
        .partition_point(|entry| entry.address.start.into() <= svma)
        .checked_sub(1)?;
    let entry = &funcs[idx];
    let range = entry.address.start.into()..entry.address.end.into();
    if !range.contains(&svma) {
        return None;
    }
    names.get(&entry.name)
}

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

#[derive(Clone, Copy)]
pub(super) enum ElfSymbolScope {
    Dynamic,
    All,
}

impl ElfSymbolScope {
    pub(super) fn for_direct_mode(mode: NativeSymbolizationMode) -> Option<Self> {
        match mode {
            NativeSymbolizationMode::Dynsym => Some(Self::Dynamic),
            NativeSymbolizationMode::Functions => Some(Self::All),
            NativeSymbolizationMode::Full => None,
        }
    }
}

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
    // Dynamic symbols are the fallback when the regular table has no functions.
    for entry in object.dynamic_symbols().filter_map(elf_symbol_entry) {
        visit(entry)?;
    }
    Some(())
}

fn borrowed_elf_entries<'data, A>(
    object: &object::File<'data>,
    scope: ElfSymbolScope,
    capacity: usize,
    data: &'data [u8],
) -> Option<Box<[SymEntry<A>]>>
where
    A: SymAddr + TryFrom<u64>,
{
    let mut entries: Vec<SymEntry<A>> = Vec::with_capacity(capacity);
    visit_elf_functions(object, scope, |function| {
        entries.push(SymEntry::new(
            function.address.clone(),
            symbol_name_offset(data, function.name)?,
        )?);
        Some(())
    })?;
    canonicalize_address_ranges(
        &mut entries,
        |entry| &entry.address,
        |entry| &mut entry.address,
        |a, b| name_bytes(data, &a.name).cmp(&name_bytes(data, &b.name)),
    )?;
    Some(entries.into_boxed_slice())
}

fn collect_elf_functions<'data>(
    object: &object::File<'data>,
    scope: ElfSymbolScope,
    capacity: usize,
) -> Option<Vec<ElfFunction<'data>>> {
    let mut functions = Vec::with_capacity(capacity);
    visit_elf_functions(object, scope, |function| {
        functions.push(function);
        Some(())
    })?;
    Some(functions)
}

#[cfg(test)]
pub(super) fn elf_function_table(path: &Path, scope: ElfSymbolScope) -> Option<MemSymTable> {
    elf_function_table_for_image(path, scope, None)
}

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
    let entries = borrowed_elf_entries::<u32>(&object, scope, capacity, &mmap)
        .map(SymEntries::Compact)
        .or_else(|| {
            borrowed_elf_entries::<u64>(&object, scope, capacity, &mmap).map(SymEntries::Wide)
        });
    match entries {
        Some(entries) => {
            drop(object);
            Some(MemSymTable {
                funcs: entries,
                names: SymbolNames::Mapped(mmap),
            })
        }
        None => MemSymTable::from_functions(collect_elf_functions(&object, scope, capacity)?),
    }
}

impl SymbolizerWrapper {
    fn image_build_id(&mut self, image: &ResolvedImage<'_>) -> Option<MappedBuildId> {
        match &image.captured_build_id {
            CapturedBuildId::Present {
                bytes,
                little_endian,
            } => Some(MappedBuildId {
                bytes: Rc::from(bytes.as_ref()),
                little_endian: *little_endian,
            }),
            CapturedBuildId::Missing => None,
            CapturedBuildId::Uncaptured => self.mapped_build_id(image.path, image.image_base),
        }
    }

    fn mapped_image_matches_capture(&self, image: &ResolvedImage<'_>) -> bool {
        match &image.captured_build_id {
            CapturedBuildId::Uncaptured => true,
            CapturedBuildId::Missing => false,
            CapturedBuildId::Present { bytes, .. } => {
                crate::linux::elf_loader::load_build_id_from_memory(
                    &self.process,
                    recovery_header_avma(image.image_base),
                )
                .ok()
                .is_some_and(|current| current.bytes.as_slice() == bytes.as_ref())
            }
        }
    }

    pub(super) fn mapped_build_id(
        &mut self,
        path: &Path,
        image_base: ModuleImageBase,
    ) -> Option<MappedBuildId> {
        let attempted = self
            .image_states
            .get(path)
            .is_some_and(|state| state.mapped_build_id.is_attempted());
        if !attempted {
            let build_id = crate::linux::elf_loader::load_build_id_from_memory(
                &self.process,
                recovery_header_avma(image_base),
            )
            .ok()
            .map(|build_id| MappedBuildId {
                bytes: build_id.bytes.into(),
                little_endian: build_id.little_endian,
            });
            self.update_image_state(path, |state| {
                state.mapped_build_id.store_option(build_id);
            });
        }
        self.image_states.get(path)?.mapped_build_id.get().cloned()
    }

    pub(super) fn expected_build_id(&mut self, image: &ResolvedImage<'_>) -> Option<Rc<[u8]>> {
        // Process memory is authoritative for a deleted or possibly replaced image.
        if image.process_memory_allowed() {
            self.image_build_id(image)
                .map(|build_id| build_id.bytes)
                .or_else(|| {
                    image
                        .image_path()
                        .filter(|_| {
                            image.backing == MappingBacking::Linked && image.disk_path_allowed()
                        })
                        .and_then(read_linux_build_id)
                })
        } else {
            image
                .image_path()
                .filter(|_| image.disk_path_allowed())
                .and_then(read_linux_build_id)
        }
    }

    pub(super) fn lookup_function_symbol(
        &mut self,
        image: &ResolvedImage,
        scope: ElfSymbolScope,
    ) -> Option<String> {
        self.ensure_function_symbols_loaded(image, scope);
        self.image_states
            .get(image.path)?
            .function_symbols
            .get()?
            .lookup(image.svma)
            .map(wholesym::samply_symbols::demangle_any)
    }

    /// Load the image's fallback function table once for the requested scope.
    pub(super) fn ensure_function_symbols_loaded(
        &mut self,
        image: &ResolvedImage,
        scope: ElfSymbolScope,
    ) {
        let path = image.path;
        if self
            .image_states
            .get(path)
            .is_some_and(|state| state.function_symbols.is_attempted())
        {
            return;
        }

        let image_path = image.image_path();
        let image_base = image.image_base;
        let backing = image.backing;
        let allow_logical_path = image.logical_path_allowed();
        let allow_process_memory = image.process_memory_allowed();
        let expected_build_id = self.expected_build_id(image);
        let mut symbol_tables = Vec::new();
        let mut build_id_debug_file = None;
        // Keep this order. `merge` gives an earlier table priority at equal starts.
        if matches!(scope, ElfSymbolScope::All) {
            if let Some(build_id) = &expected_build_id {
                if let Some(debug_file) =
                    find_linux_debug_file_for_build_id(build_id, &self.local_debug_dirs)
                {
                    if let Some(symbols) =
                        elf_function_table_for_image(&debug_file, scope, Some(build_id))
                    {
                        symbol_tables.push(symbols);
                    }
                    build_id_debug_file = Some(debug_file);
                }
            }
            if let Some(image_path) = image_path.filter(|_| {
                backing == MappingBacking::Linked && allow_logical_path && image.disk_path_allowed()
            }) {
                if let Some(debug_file) = gnu_debuglink_file(path, image_path).map(|file| file.path)
                {
                    if build_id_debug_file.as_ref() != Some(&debug_file) {
                        if let Some(symbols) =
                            elf_function_table_for_image(&debug_file, scope, None)
                        {
                            symbol_tables.push(symbols);
                        }
                    }
                }
            }
        }
        let loaded_detached = !symbol_tables.is_empty();
        let disk_symbols = image_path
            .filter(|_| {
                image.disk_path_allowed()
                    && (backing == MappingBacking::Linked || !allow_process_memory)
            })
            .and_then(|image_path| {
                elf_function_table_for_image(image_path, scope, expected_build_id.as_deref())
            });
        let loaded_disk = disk_symbols.is_some();
        symbol_tables.extend(disk_symbols);
        let use_mapped_image =
            allow_process_memory && (backing == MappingBacking::Deleted || !loaded_disk);
        let mapped_symbols = if !use_mapped_image {
            None
        } else if let Some(symbols) = &image.captured_memory_symbols {
            MemSymTable::build(symbols)
        } else if self.mapped_image_matches_capture(image) {
            // TODO: Deferred symbolization can reach this after `dlclose`,
            // `exec`, or process exit removes a deleted mapping. Live memory
            // recovery cannot resolve those late samples.
            match crate::linux::elf_loader::load_dynamic_symbols_from_memory(
                &self.process,
                recovery_header_avma(image_base),
            ) {
                Ok(symbols) if self.mapped_image_matches_capture(image) => {
                    MemSymTable::build(&symbols)
                }
                Ok(_) => None,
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
        } else {
            None
        };
        let loaded_mapped = mapped_symbols.is_some();
        symbol_tables.extend(mapped_symbols);
        let symbols = MemSymTable::merge(symbol_tables);
        if loaded_mapped && !loaded_detached {
            tracing::debug!(
                target: "chronon::native::symbols",
                module = %path.display(),
                "recovered exported symbols from mapped .dynsym"
            );
        }
        self.update_image_state(path, |state| {
            state.function_symbols.store_option(symbols);
        });
    }

    /// Recover a deleted image's symbol map from target memory at most once.
    pub(super) fn ensure_memory_symbol_map(&mut self, image: &ResolvedImage<'_>) {
        let path = image.path;
        if self.image_states.get(path).is_some_and(|state| {
            state.symbol_map.get().is_some()
                || matches!(state.memory_symbol_map, AttemptState::Complete)
        }) {
            return;
        }
        let image_path = image.image_path();
        let backing = image.backing;
        let allow_logical_path = image.logical_path_allowed();
        let allow_process_memory = image.process_memory_allowed();
        if allow_process_memory && backing == MappingBacking::Deleted {
            let local_debug_file = self.image_build_id(image).and_then(|build_id| {
                find_linux_debug_file_for_build_id(&build_id.bytes, &self.local_debug_dirs)
            });
            if let Some(debug_file) = local_debug_file {
                self.load_symbol_map_from_path(path, &debug_file);
                if self
                    .image_states
                    .get(path)
                    .is_some_and(|state| state.symbol_map.get().is_some())
                {
                    return;
                }
            }
        }
        if let Some(image_path) = image_path.filter(|_| {
            image.disk_path_allowed()
                && (backing == MappingBacking::Linked || !allow_process_memory)
        }) {
            let expected_build_id = self.expected_build_id(image);
            let path_matches = || {
                expected_build_id.as_ref().is_none_or(|expected| {
                    read_linux_build_id(image_path).as_deref() == Some(expected.as_ref())
                })
            };
            if path_matches() {
                self.ensure_symbol_map_loaded(path, image_path, allow_logical_path);
            }
            let loaded = self
                .image_states
                .get(path)
                .is_some_and(|state| state.symbol_map.get().is_some());
            // Recheck after loading in case the path was replaced while wholesym opened it.
            if loaded && path_matches() {
                return;
            }
            if loaded {
                self.update_image_state(path, |state| {
                    state.symbol_map = LoadState::Unloaded;
                });
            }
        }
        if allow_process_memory && self.mapped_image_matches_capture(image) {
            self.ensure_memory_symbol_map_loaded(
                image,
                allow_logical_path && image.disk_path_allowed(),
            );
        } else {
            self.update_image_state(path, |state| {
                state.memory_symbol_map = AttemptState::Complete;
            });
        }
    }

    fn ensure_memory_symbol_map_loaded(
        &mut self,
        image: &ResolvedImage<'_>,
        allow_logical_path: bool,
    ) {
        let path = image.path;
        let should_attempt = self.image_states.get(path).is_none_or(|state| {
            state.symbol_map.get().is_none()
                && matches!(state.memory_symbol_map, AttemptState::Pending)
        });
        if !should_attempt {
            return;
        }
        self.update_image_state(path, |state| {
            state.memory_symbol_map = AttemptState::Complete;
        });
        let Some(build_id) = self.image_build_id(image) else {
            self.fail_symbol_map(path);
            return;
        };
        match self.recover_symbol_map_from_memory(path, &build_id, allow_logical_path) {
            Ok(Some(map)) => {
                tracing::debug!(
                    target: "chronon::native::symbols",
                    module = %path.display(),
                    "loaded debug file via build ID recovered from mapped memory"
                );
                // Recovered from this process's memory, so it is not shareable
                // with symbolizers for other processes.
                self.update_image_state(path, |state| {
                    state.symbol_map.store(Rc::new(map));
                });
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

    fn fail_symbol_map(&mut self, path: &Path) {
        self.update_image_state(path, |state| {
            state.symbol_map.store_failure();
        });
    }

    /// Recover a module's build ID from memory and ask wholesym for the matching
    /// debug file. Registers `LibraryInfo` first so debuginfod/`.build-id`
    /// lookups can use the build ID.
    fn recover_symbol_map_from_memory(
        &mut self,
        path: &Path,
        build_id: &MappedBuildId,
        allow_logical_path: bool,
    ) -> crate::Result<Option<WholeSymbolMap>> {
        use wholesym::samply_symbols::DebugIdExt;
        use wholesym::{debugid::DebugId, CodeId, ElfBuildId, LibraryInfo};

        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            return Ok(None);
        };
        let name = name.to_owned();
        let debug_id = DebugId::from_identifier(&build_id.bytes, build_id.little_endian);
        let path_str = allow_logical_path
            .then_some(path)
            .and_then(Path::to_str)
            .map(ToOwned::to_owned);

        let runtime = Rc::clone(&self.runtime);
        let symbol_manager = self.ensure_symbol_manager();
        symbol_manager.add_known_library(LibraryInfo {
            debug_name: Some(name.clone()),
            debug_id: Some(debug_id),
            debug_path: path_str.clone(),
            name: Some(name.clone()),
            code_id: Some(CodeId::ElfBuildId(ElfBuildId::from_bytes(&build_id.bytes))),
            path: path_str,
            arch: None,
        });
        let symbol_map = runtime
            .block_on(symbol_manager.load_symbol_map(&name, debug_id))
            .map_err(|source| crate::Error::SymbolManager {
                operation: "load recovered symbol map",
                path: path.to_path_buf(),
                source: Box::new(source),
            })?;
        Ok(Some(symbol_map))
    }
}
