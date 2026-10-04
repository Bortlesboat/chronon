//! Mach-O and dyld shared-cache symbol loading.

use super::{
    build_native_symbol, with_path_suffix, PlatformBackend, ResolvedImage, SymbolizationBackend,
    SymbolizerWrapper, SymbolsRc,
};
use crate::macos::map_file_readonly;
use crate::{NativeSymbolizationMode, SourceLocation};
use memmap2::Mmap;
use object::{Object, ObjectSegment};
use rustc_hash::FxHashSet as HashSet;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::path::{Path, PathBuf};
use wholesym::LookupAddress;

/// A symbol table for a single module (macOS)
pub(super) struct SymbolTable {
    /// Sorted list of function ranges in relative-address space.
    pub(super) symbols: Box<[SymbolEntry]>,
}

pub(super) struct SymbolEntry {
    pub(super) start: u64,
    pub(super) end: Option<u64>,
    pub(super) name: String,
}

pub(super) struct DyldSharedCacheData {
    path: PathBuf,
    root: Mmap,
    subcaches: Box<[Mmap]>,
}

impl DyldSharedCacheData {
    fn load(path: PathBuf) -> Option<Self> {
        let root = map_file_readonly(&path).ok()?;
        let subcaches = load_dyld_subcaches(&path, &root)?;
        Some(Self {
            root,
            subcaches,
            path,
        })
    }

    fn load_symbol_table(&self, module_path: &str) -> Option<SymbolTable> {
        let subcaches: Vec<&[u8]> = self.subcaches.iter().map(|mmap| &mmap[..]).collect();
        let cache = object::read::macho::DyldCache::<object::Endianness, _>::parse(
            &self.root[..],
            &subcaches,
        )
        .ok()?;
        let image = cache
            .images()
            .find(|image| image.path() == Ok(module_path))?;
        let object = image.parse_object().ok()?;
        let (data, header_offset) = image.image_data_and_offset().ok()?;
        let linkedit = object
            .segments()
            .find(|segment| segment.name() == Ok(Some("__LINKEDIT")))?;
        let (linkedit_data, _) = cache.data_and_offset_for_address(linkedit.address())?;
        let image_base = get_image_base(&object);
        let sym_table = build_symbol_table(
            &object,
            image_base,
            MachOData {
                linkedit_data,
                ..MachOData::new(data, header_offset, object.is_64())
            },
        );
        (!sym_table.symbols.is_empty()).then_some(sym_table)
    }
}

impl SymbolTable {
    fn new() -> Self {
        Self {
            symbols: Box::default(),
        }
    }

    pub(super) fn lookup(&self, addr: u64) -> Option<&str> {
        if self.symbols.is_empty() {
            return None;
        }

        match self
            .symbols
            .binary_search_by_key(&addr, |entry| entry.start)
        {
            Ok(idx) => self.symbols[idx]
                .contains(addr)
                .then_some(self.symbols[idx].name.as_str()),
            Err(idx) => {
                if idx > 0 {
                    let entry = &self.symbols[idx - 1];
                    entry.contains(addr).then_some(entry.name.as_str())
                } else {
                    None
                }
            }
        }
    }
}

impl SymbolEntry {
    fn contains(&self, addr: u64) -> bool {
        match self.end {
            Some(end) => addr >= self.start && addr < end,
            None => addr >= self.start,
        }
    }
}

struct MachOData<'a> {
    header_data: &'a [u8],
    linkedit_data: &'a [u8],
    header_offset: u64,
    is_64: bool,
}

impl<'a> MachOData<'a> {
    fn new(header_data: &'a [u8], header_offset: u64, is_64: bool) -> Self {
        Self {
            header_data,
            linkedit_data: header_data,
            header_offset,
            is_64,
        }
    }

    fn get_function_starts(&self) -> Option<Box<[u64]>> {
        let data = self.function_start_data()?;
        let mut function_starts = Vec::new();
        let mut previous = 0u64;
        let mut bytes = data;

        // LC_FUNCTION_STARTS stores cumulative image-relative deltas.
        // A malformed tail leaves the valid prefix available as boundaries.
        while let Some((delta, rest)) = read_uleb128(bytes) {
            if delta == 0 {
                break;
            }
            previous = previous.checked_add(delta)?;
            function_starts.push(previous);
            bytes = rest;
        }

        Some(function_starts.into_boxed_slice())
    }

    fn function_start_data(&self) -> Option<&'a [u8]> {
        use object::macho::{MachHeader32, MachHeader64};
        use object::read::macho::MachHeader;
        use object::Endianness;

        if self.is_64 {
            let header =
                MachHeader64::<Endianness>::parse(self.header_data, self.header_offset).ok()?;
            extract_function_start_data(
                header,
                self.header_data,
                self.header_offset,
                self.linkedit_data,
            )
        } else {
            let header =
                MachHeader32::<Endianness>::parse(self.header_data, self.header_offset).ok()?;
            extract_function_start_data(
                header,
                self.header_data,
                self.header_offset,
                self.linkedit_data,
            )
        }
    }
}

fn extract_function_start_data<'a, H: object::read::macho::MachHeader>(
    header: &H,
    header_data: &'a [u8],
    header_offset: u64,
    linkedit_data: &'a [u8],
) -> Option<&'a [u8]> {
    use object::macho::{LinkeditDataCommand, LC_FUNCTION_STARTS};

    let endian = header.endian().ok()?;
    let mut commands = header
        .load_commands(endian, header_data, header_offset)
        .ok()?;
    while let Ok(Some(command)) = commands.next() {
        if command.cmd() == LC_FUNCTION_STARTS {
            let command: &LinkeditDataCommand<_> = command.data().ok()?;
            let offset: u64 = command.dataoff.get(endian).into();
            let size: u64 = command.datasize.get(endian).into();
            let end = offset.checked_add(size)?;
            return linkedit_data.get(offset as usize..end as usize);
        }
    }
    None
}

fn read_uleb128(mut bytes: &[u8]) -> Option<(u64, &[u8])> {
    const CONTINUATION_BIT: u8 = 1 << 7;

    let mut result = 0u64;
    let mut shift = 0u32;

    while !bytes.is_empty() {
        let byte = bytes[0];
        bytes = &bytes[1..];
        if shift == 63 && byte != 0x00 && byte != 0x01 {
            return None;
        }

        result |= u64::from(byte & !CONTINUATION_BIT) << shift;
        if byte & CONTINUATION_BIT == 0 {
            return Some((result, bytes));
        }
        shift += 7;
    }

    None
}

impl SymbolizerWrapper {
    fn dyld_shared_caches(&mut self) -> &[DyldSharedCacheData] {
        let caches = self.dyld_shared_caches.get_or_insert_with(|| {
            dyld_shared_cache_candidate_paths()
                .filter_map(DyldSharedCacheData::load)
                .collect::<Vec<_>>()
                .into_boxed_slice()
        });
        &caches[..]
    }

    pub(super) fn ensure_symbol_table_loaded(&mut self, path: &Path, image_path: &Path) {
        let loaded = self
            .image_states
            .get(path)
            .is_some_and(|state| state.symbol_table.is_some());
        if loaded {
            return;
        }
        let symbol_table = self.load_symbol_table_for_module(image_path);
        self.update_image_state(path, |state| {
            state.symbol_table = Some(symbol_table);
        });
    }

    fn load_symbol_table_for_module(&mut self, module_path: &Path) -> SymbolTable {
        if is_macos_system_library(module_path) {
            if let Some(sym_table) =
                load_symbols_from_dyld_shared_cache(module_path, self.dyld_shared_caches())
            {
                return sym_table;
            }
        }

        load_symbols_from_file(module_path)
    }
}

pub(super) fn is_macos_system_library(path: &Path) -> bool {
    let path = path.to_string_lossy();
    path.starts_with("/usr/") || path.starts_with("/System/")
}

fn dyld_shared_cache_candidate_paths() -> impl Iterator<Item = PathBuf> {
    #[cfg(target_arch = "aarch64")]
    const ARCHES: &[&str] = &["arm64e", "arm64"];
    #[cfg(target_arch = "x86_64")]
    const ARCHES: &[&str] = &["x86_64h", "x86_64"];

    // Prefer the Cryptex cache, then try the system cache path.
    [
        "/System/Volumes/Preboot/Cryptexes/OS/System/Library/dyld",
        "/System/Library/dyld",
    ]
    .into_iter()
    .flat_map(|dir| {
        ARCHES
            .iter()
            .map(move |arch| PathBuf::from(format!("{dir}/dyld_shared_cache_{arch}")))
    })
}

fn load_dyld_subcaches(root_path: &Path, root: &[u8]) -> Option<Box<[Mmap]>> {
    // Modern caches declare suffixes such as .02.dylddata and .04.dyldlinkedit.
    // Read the header rather than guessing numbered filenames. The parser also
    // requires every subcache in its declared order, including .symbols if used.
    let suffixes =
        object::read::macho::DyldCache::<object::Endianness, _>::subcache_suffixes(root).ok()?;
    suffixes
        .iter()
        .map(|suffix| map_file_readonly(&with_path_suffix(root_path, suffix)).ok())
        .collect::<Option<Vec<_>>>()
        .map(Vec::into_boxed_slice)
}

fn load_symbols_from_dyld_shared_cache(
    module_path: &Path,
    dyld_shared_caches: &[DyldSharedCacheData],
) -> Option<SymbolTable> {
    let module_path = module_path.to_str()?;

    for cache in dyld_shared_caches {
        if let Some(sym_table) = cache.load_symbol_table(module_path) {
            tracing::debug!(name: "Symbols loaded", target: "chronon_native_engine::symbols",
                module = module_path,
                cache = %cache.path.display(),
                count = sym_table.symbols.len(),
                "Loaded symbols from dyld shared cache"
            );
            return Some(sym_table);
        }
    }

    None
}

fn insert_symbol_name(symbols: &mut BTreeMap<u64, String>, addr: u64, name: &str) {
    let name = name.strip_prefix('_').unwrap_or(name);
    symbols.entry(addr).or_insert_with(|| name.to_string());
}

fn next_boundary_after(boundaries: &BTreeSet<u64>, start: u64) -> Option<u64> {
    boundaries
        .range((Bound::Excluded(start), Bound::Unbounded))
        .next()
        .copied()
}

/// Build lookup ranges from Mach-O symbols, exports, and function starts.
fn build_symbol_table(
    obj: &object::File<'_>,
    image_base: u64,
    macho_data: MachOData<'_>,
) -> SymbolTable {
    use object::{
        ExportTarget, ObjectSection, ObjectSymbol, SectionFlags, SectionKind, SymbolKind,
    };

    let executable_sections: HashSet<_> = obj
        .sections()
        .filter_map(|section| match (section.kind(), section.flags()) {
            (SectionKind::Text, _) => Some(section.index()),
            (SectionKind::UninitializedData, SectionFlags::Elf { sh_flags, .. })
                if sh_flags.intersects(object::elf::SHF_EXECINSTR) =>
            {
                Some(section.index())
            }
            _ => None,
        })
        .collect();

    // Symbols and exports provide names. All known starts and section ends
    // provide the upper bounds, including unnamed LC_FUNCTION_STARTS entries.
    let mut symbols_by_start = BTreeMap::<u64, String>::new();
    let mut boundaries = BTreeSet::<u64>::new();

    for symbol in obj.symbols().chain(obj.dynamic_symbols()) {
        if symbol.address() == 0 {
            continue;
        }
        match symbol.kind() {
            SymbolKind::Text => {}
            SymbolKind::Label if symbol.size() != 0 => {}
            _ => continue,
        }
        if !matches!(symbol.section_index(), Some(idx) if executable_sections.contains(&idx)) {
            continue;
        }

        let Some(start) = symbol.address().checked_sub(image_base) else {
            continue;
        };
        boundaries.insert(start);
        if let Some(end) = start.checked_add(symbol.size()) {
            if symbol.size() != 0 {
                boundaries.insert(end);
            }
        }

        if let Ok(name) = symbol.name() {
            insert_symbol_name(&mut symbols_by_start, start, name);
        }
    }

    if let Ok(exports) = obj.exports() {
        for export in exports.flatten() {
            let ExportTarget::Address { address } = export.target() else {
                continue;
            };
            let Some(start) = address.checked_sub(image_base) else {
                continue;
            };
            boundaries.insert(start);
            let export_name = export.name();
            let Some(name) = export_name.name() else {
                continue;
            };
            let name = String::from_utf8_lossy(name);
            insert_symbol_name(&mut symbols_by_start, start, &name);
        }
    }

    if let Some(function_starts) = macho_data.get_function_starts() {
        boundaries.extend(function_starts.iter().copied());
    }

    boundaries.extend(obj.sections().filter_map(|section| {
        (section.kind() == SectionKind::Text)
            .then(|| {
                section
                    .address()
                    .checked_add(section.size())?
                    .checked_sub(image_base)
            })
            .flatten()
    }));

    SymbolTable {
        symbols: symbols_by_start
            .into_iter()
            .map(|(start, name)| SymbolEntry {
                start,
                end: next_boundary_after(&boundaries, start),
                name,
            })
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    }
}

/// Load symbols from a file, handling both regular Mach-O and fat (universal) binaries.
fn load_symbols_from_file(path: &Path) -> SymbolTable {
    use object::{FileKind, Object};

    let mmap = match map_file_readonly(path) {
        Ok(mmap) => mmap,
        Err(e) => {
            tracing::debug!(name: "Binary read failed", target: "chronon_native_engine::symbols",
                "Failed to read {}: {}",
                path.display(),
                e
            );
            return SymbolTable::new();
        }
    };

    // Detect file kind to handle fat binaries
    let kind = match FileKind::parse(&mmap[..]) {
        Ok(k) => k,
        Err(e) => {
            tracing::debug!(name: "File kind detection failed", target: "chronon_native_engine::symbols", "Failed to detect file kind for {}: {}", path.display(), e);
            return SymbolTable::new();
        }
    };

    let obj_data: &[u8] = match kind {
        FileKind::MachOFat32 | FileKind::MachOFat64 => {
            // Fat binary - extract the native architecture slice
            match crate::macos::native_macho_slice(&mmap[..]) {
                Ok(Some(slice)) => slice,
                Ok(None) => {
                    tracing::debug!(name: "Fat binary arch mismatch", target: "chronon_native_engine::symbols", "No matching architecture in fat binary: {}", path.display());
                    return SymbolTable::new();
                }
                Err(error) => {
                    tracing::debug!(name: "Fat binary parse failed", target: "chronon_native_engine::symbols", module = %path.display(), error = %error);
                    return SymbolTable::new();
                }
            }
        }
        _ => &mmap[..],
    };

    match object::File::parse(obj_data) {
        Ok(obj) => {
            let image_base = get_image_base(&obj);
            let sym_table =
                build_symbol_table(&obj, image_base, MachOData::new(obj_data, 0, obj.is_64()));
            tracing::debug!(name: "Symbols loaded", target: "chronon_native_engine::symbols",
                "Loaded {} symbols from {} (image_base=0x{:x})",
                sym_table.symbols.len(),
                path.display(),
                image_base
            );
            for (i, entry) in sym_table.symbols.iter().take(5).enumerate() {
                tracing::trace!(name: "Symbol entry", target: "chronon_native_engine::symbols",
                    "  Symbol {}: 0x{:x}-{:?} {}",
                    i,
                    entry.start,
                    entry.end,
                    entry.name
                );
            }
            sym_table
        }
        Err(e) => {
            tracing::debug!(name: "Mach-O parse failed", target: "chronon_native_engine::symbols",
                "Failed to parse {}: {}",
                path.display(),
                e
            );
            SymbolTable::new()
        }
    }
}

/// Get the image base address for relative address calculation.
/// For Mach-O, this is typically the __TEXT segment's vmaddr.
/// Returns the `__TEXT` VM address, or zero when the segment is absent.
fn get_image_base(obj: &object::File<'_>) -> u64 {
    use object::{Object, ObjectSegment};

    // For Mach-O, find the __TEXT segment's vmaddr
    for segment in obj.segments() {
        if let Ok(Some(name)) = segment.name() {
            if name == "__TEXT" {
                return segment.address();
            }
        }
    }

    // Fallback: use 0 (symbols are already absolute)
    0
}

impl SymbolizationBackend for PlatformBackend {
    const EXECUTABLE_ONLY: bool = false;
    const CACHE_MISSING_IMAGE_BASE: bool = true;

    fn resolve(symbolizer: &mut SymbolizerWrapper, image: &ResolvedImage) -> SymbolsRc {
        // Full mode uses wholesym for non-system images so it can return lines and inlines.
        if symbolizer.symbolization_mode == NativeSymbolizationMode::Full
            && !is_macos_system_library(image.path)
        {
            if let Ok(relative_lookup) = u32::try_from(image.module_offset) {
                if let Some(symbols) = symbolizer
                    .symbolize_with_wholesym(image, LookupAddress::Relative(relative_lookup))
                {
                    return symbols.into();
                }
            }
        }

        // The compact table is the fallback and the only path for system cache images.
        let Some(image_path) = image.image_path() else {
            return SymbolsRc::default();
        };
        symbolizer.ensure_symbol_table_loaded(image.path, image_path);

        symbolizer
            .image_states
            .get(image.path)
            .and_then(|state| state.symbol_table.as_ref())
            .and_then(|table| table.lookup(image.module_offset))
            .map(|name| {
                build_native_symbol(
                    name,
                    SourceLocation::default(),
                    &image.module_name,
                    image.module_offset,
                    image.is_python_runtime,
                )
                .into()
            })
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CStr;

    #[test]
    fn function_starts_come_from_the_linkedit_subcache() {
        let mut header = vec![0u8; 96];
        for (offset, value) in [
            (0, object::macho::MH_MAGIC_64),
            (16, 1),
            (20, 16),
            (32, object::macho::LC_FUNCTION_STARTS.0),
            (36, 16),
            (40, 64),
            (44, 3),
        ] {
            header[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        header[64..67].copy_from_slice(&[32, 32, 0]);
        let mut linkedit = vec![0u8; 96];
        linkedit[64..67].copy_from_slice(&[4, 8, 0]);
        let macho = MachOData {
            linkedit_data: &linkedit,
            ..MachOData::new(&header, 0, true)
        };
        assert_eq!(&*macho.get_function_starts().unwrap(), &[4, 12]);
    }

    #[test]
    fn system_symbols_match_loaded_functions() {
        let mut symbolizer = SymbolizerWrapper::new(std::process::id()).unwrap();
        for name in [
            c"__semwait_signal",
            c"write",
            c"nanosleep",
            c"usleep",
            c"mach_vm_protect",
            c"__psynch_mutexwait",
            c"pthread_attr_setguardsize",
            c"pthread_mutex_lock",
        ] {
            // SAFETY: these exported functions are looked up but never called.
            // dladdr initializes info for a valid address in a loaded image.
            let (address, info) = unsafe {
                let address = libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr());
                assert!(!address.is_null(), "missing {name:?}");
                let mut info = std::mem::zeroed::<libc::Dl_info>();
                assert_ne!(libc::dladdr(address, &mut info), 0);
                (address as u64, info)
            };
            // SAFETY: successful dladdr provides a NUL-terminated image path.
            let path = unsafe { CStr::from_ptr(info.dli_fname) }.to_str().unwrap();
            let table = symbolizer.load_symbol_table_for_module(Path::new(path));
            let offset = address - info.dli_fbase as u64;
            let expected = name.to_str().unwrap();
            assert_eq!(table.lookup(offset), Some(expected), "{path}+{offset:#x}");
            assert_eq!(
                table.lookup(offset + 4),
                Some(expected),
                "{path}+{:#x}",
                offset + 4
            );
        }
    }
}
