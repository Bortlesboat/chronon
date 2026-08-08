//! Native stack frame symbolization.
//!
//! This module provides address-to-symbol resolution for native stack frames.
//! It handles caching and batch symbolization.

use crate::{ModuleImageBase, NativeSymbol, NativeSymbolFlags, NativeSymbolRef, SourceLocation};

#[cfg(target_os = "linux")]
use crate::linux::ModuleInfo as LinuxModuleInfo;
#[cfg(target_os = "macos")]
use crate::macos::map_file_readonly;
#[cfg(target_os = "macos")]
use crate::macos::ModuleInfo as MacOSModuleInfo;
#[cfg(target_os = "macos")]
use memmap2::Mmap;
#[cfg(target_os = "macos")]
use object::Object;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use tokio::runtime::{Builder as TokioRuntimeBuilder, Runtime as TokioRuntime};
#[cfg(target_os = "linux")]
use wholesym::CodeId;
#[cfg(target_os = "macos")]
use wholesym::MultiArchDisambiguator;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use wholesym::{
    AddressInfo, LookupAddress, SymbolManager, SymbolManagerConfig, SymbolMap as WholeSymbolMap,
};

use rustc_hash::FxHashMap as HashMap;
#[cfg(target_os = "macos")]
use rustc_hash::FxHashSet as HashSet;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::cell::RefCell;
use std::collections::BTreeMap;
#[cfg(target_os = "macos")]
use std::collections::BTreeSet;
#[cfg(target_os = "macos")]
use std::ops::Bound;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::time::Instant;

/// Module information for symbolization.
///
/// Each `SymModule` represents a single memory mapping with a mapping-specific
/// `avma_range` and an optional resolved image base.
/// Symbolization computes the address form required by the active backend from
/// that shared image base (`SVMA` on Linux, `Relative` on macOS). Unresolved
/// mappings are skipped.
#[derive(Clone)]
pub struct SymModule {
    path: PathBuf,
    avma_range: Range<u64>,
    image_base: Option<ModuleImageBase>,
    /// Whether this mapping has executable permissions.
    /// Non-executable mappings (data sections) should not be symbolized.
    is_executable: bool,
    /// Whether this module is the Python runtime binary/shared library.
    is_python_runtime: bool,
}

impl SymModule {
    #[must_use]
    pub fn new(
        path: PathBuf,
        avma_range: Range<u64>,
        image_base: Option<(u64, u64)>,
        is_executable: bool,
        is_python_runtime: bool,
    ) -> Self {
        Self {
            path,
            avma_range,
            image_base: image_base.map(|(avma, svma)| ModuleImageBase::new(avma, svma)),
            is_executable,
            is_python_runtime,
        }
    }
}

#[cfg(target_os = "linux")]
impl From<&LinuxModuleInfo> for SymModule {
    fn from(module: &LinuxModuleInfo) -> Self {
        Self {
            path: module.path.clone(),
            avma_range: module.avma_range.clone(),
            image_base: module.image_base,
            is_executable: module.is_executable,
            is_python_runtime: module.is_python,
        }
    }
}

#[cfg(target_os = "macos")]
impl From<&MacOSModuleInfo> for SymModule {
    fn from(module: &MacOSModuleInfo) -> Self {
        Self {
            path: module.path.clone(),
            avma_range: module.avma_range.clone(),
            image_base: Some(ModuleImageBase::new(module.base_avma, module.base_svma())),
            is_executable: true,
            is_python_runtime: module.is_python,
        }
    }
}

#[derive(PartialEq)]
struct MappingLayout {
    avma_range: Range<u64>,
    image_base: Option<ModuleImageBase>,
    is_executable: bool,
    is_python_runtime: bool,
}

impl From<&SymModule> for MappingLayout {
    fn from(module: &SymModule) -> Self {
        Self {
            avma_range: module.avma_range.clone(),
            image_base: module.image_base,
            is_executable: module.is_executable,
            is_python_runtime: module.is_python_runtime,
        }
    }
}

fn image_layouts(modules: &[SymModule]) -> HashMap<&Path, Vec<MappingLayout>> {
    let mut layouts = HashMap::default();
    for module in modules {
        layouts
            .entry(module.path.as_path())
            .or_insert_with(Vec::new)
            .push(MappingLayout::from(module));
    }
    layouts
}

fn stale_image_paths(old: &[SymModule], new: &[SymModule]) -> Vec<PathBuf> {
    let old_layouts = image_layouts(old);
    let new_layouts = image_layouts(new);
    old_layouts
        .into_iter()
        .filter_map(|(path, old_layout)| {
            (new_layouts.get(path) != Some(&old_layout)).then(|| path.to_path_buf())
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct MappingId(usize);

struct ModuleAddressIndexEntry {
    start: u64,
    end: u64,
    max_end: u64,
    mapping: MappingId,
}

fn build_module_address_index(modules: &[SymModule]) -> Box<[ModuleAddressIndexEntry]> {
    let mut index: Vec<_> = modules
        .iter()
        .enumerate()
        .map(|(module_index, module)| ModuleAddressIndexEntry {
            start: module.avma_range.start,
            end: module.avma_range.end,
            max_end: module.avma_range.end,
            mapping: MappingId(module_index),
        })
        .collect();
    index.sort_by_key(|entry| entry.start);
    let mut max_end = 0;
    for entry in &mut index {
        max_end = max_end.max(entry.end);
        entry.max_end = max_end;
    }
    index.into_boxed_slice()
}

/// Cached symbol list; each symbol is reference-counted for cheap frame attachment.
pub type SymbolsRc = Rc<[NativeSymbolRef]>;

fn symbols_rc(symbols: Vec<NativeSymbol>) -> SymbolsRc {
    Rc::from(
        symbols
            .into_iter()
            .map(Rc::new)
            .collect::<Box<[NativeSymbolRef]>>(),
    )
}

fn empty_symbols_rc(empty: &mut Option<SymbolsRc>) -> SymbolsRc {
    Rc::clone(empty.get_or_insert_with(|| symbols_rc(Vec::new())))
}

/// Symbols that indicate the Python eval loop.
///
/// Different symbol sources disagree on whether the leading Mach-O underscore
/// is present, so we accept both spellings.
const EVAL_FRAME_SYMBOLS: &[&str] = &[
    "_PyEval_EvalFrameDefault",
    "PyEval_EvalFrameDefault",
    "PyEval_EvalFrameEx",
];

#[inline]
fn is_eval_frame(func_name: &str) -> bool {
    if EVAL_FRAME_SYMBOLS.iter().any(|sym| func_name.contains(sym)) {
        return true;
    }
    // CPython 3.14's tail-call interpreter symbols commonly carry an LLVM
    // suffix (for example `_TAIL_CALL_RESUME.llvm.123`).  CPython 3.15 also
    // emits the same opcode handlers without that suffix.  Both forms are eval
    // frames: a tail-call handler occupies the native slot corresponding to a
    // Python frame group.
    func_name.starts_with("_TAIL_CALL_") || func_name.starts_with("TAIL_CALL_")
}

/// Standard system debug directory on Linux.
#[cfg(target_os = "linux")]
const DEFAULT_DEBUG_DIR: &str = "/usr/lib/debug";

/// Parse debug directories from environment.
/// Priority: `CHRONON_DEBUG_DIRS` (runtime) > `CHRONON_DEFAULT_DEBUG_DIRS` (build-time) > /usr/lib/debug
#[cfg(target_os = "linux")]
fn parse_debug_dirs() -> Vec<PathBuf> {
    let dirs_str = std::env::var("CHRONON_DEBUG_DIRS")
        .ok()
        .or_else(|| option_env!("CHRONON_DEFAULT_DEBUG_DIRS").map(String::from));

    let dirs: Vec<PathBuf> = match dirs_str {
        Some(s) if !s.is_empty() => s
            .split(':')
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .collect(),
        _ => {
            // Use default system debug directory
            let default_dir = PathBuf::from(DEFAULT_DEBUG_DIR);
            if default_dir.exists() {
                vec![default_dir]
            } else {
                Vec::new()
            }
        }
    };

    if !dirs.is_empty() {
        tracing::trace!(name: "Local debug dirs", "Using {} local debug directories", dirs.len());
    }
    dirs
}

/// Look up a debug file in local .build-id directories.
///
/// Returns a concrete debug file path if one of the configured roots contains
/// a `.build-id/<xx>/<rest>.debug` entry for the build ID.
#[cfg(target_os = "linux")]
fn lookup_local_debug_file(build_id: &str, search_dirs: &[PathBuf]) -> Option<PathBuf> {
    let expected_relative_path = standard_build_id_debug_path(build_id)?;

    tracing::trace!(
        name: "Debug file search",
        "Looking up build-id {} in {} local directories",
        build_id,
        search_dirs.len()
    );

    for base_dir in search_dirs {
        let path = base_dir.join(
            expected_relative_path
                .strip_prefix(DEFAULT_DEBUG_DIR)
                .unwrap_or(&expected_relative_path),
        );
        tracing::trace!(name: "Local debug path", "Trying local debug path: {}", path.display());

        match std::fs::metadata(&path) {
            Ok(meta) if meta.is_file() && meta.len() > 0 => {
                tracing::trace!(name: "Local debug found", "Found local debug file: {}", path.display());
                return Some(path);
            }
            Ok(meta) if meta.len() == 0 => {
                tracing::trace!(
                    name: "Local debug empty",
                    "Skipping empty debug file: {} (likely stale cache entry)",
                    path.display()
                );
            }
            _ => {}
        }
    }
    tracing::trace!(name: "Local debug not found", "No local debug file found for build-id {}", build_id);
    None
}

#[cfg(target_os = "linux")]
fn standard_build_id_debug_path(build_id: &str) -> Option<PathBuf> {
    if build_id.len() <= 2 {
        return None;
    }
    let (dir_part, file_part) = build_id.split_at(2);
    Some(
        PathBuf::from(DEFAULT_DEBUG_DIR)
            .join(".build-id")
            .join(dir_part)
            .join(format!("{file_part}.debug")),
    )
}

#[cfg(target_os = "linux")]
fn default_debuginfod_cache_dir() -> PathBuf {
    if let Some(path) = std::env::var_os("CHRONON_DEBUGINFOD_CACHE_DIR") {
        return PathBuf::from(path);
    }
    if let Some(path) = std::env::var_os("XDG_CACHE_HOME") {
        return PathBuf::from(path).join("chronon").join("debuginfod");
    }
    if let Some(path) = std::env::var_os("HOME") {
        return PathBuf::from(path)
            .join(".cache")
            .join("chronon")
            .join("debuginfod");
    }
    std::env::temp_dir().join("chronon-debuginfod")
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn build_symbol_manager_config(
    debug_dirs: &[PathBuf],
    redirect_paths: &[(PathBuf, PathBuf)],
) -> SymbolManagerConfig {
    let mut config = SymbolManagerConfig::new();

    #[cfg(target_os = "linux")]
    {
        for (source, dest) in redirect_paths {
            config = config.redirect_path_for_testing(source.clone(), dest.clone());
        }
        for dir in debug_dirs {
            config = config.extra_symbol_directory(dir.clone());
        }
        if std::env::var_os("DEBUGINFOD_URLS").is_some() {
            let cache_dir = default_debuginfod_cache_dir();
            config = config
                .use_debuginfod(true)
                .debuginfod_cache_dir_if_not_installed(cache_dir);
        }
    }

    #[cfg(target_os = "macos")]
    {
        let _ = debug_dirs;
        let _ = redirect_paths;
        config = config.use_spotlight(true);
    }

    config
}

#[cfg(target_os = "linux")]
fn discover_linux_debug_file_redirect(
    runtime: &TokioRuntime,
    path: &Path,
    debug_dirs: &[PathBuf],
) -> Option<(PathBuf, PathBuf)> {
    if debug_dirs.is_empty() {
        return None;
    }

    let library_info =
        match runtime.block_on(SymbolManager::library_info_for_binary_at_path(path, None)) {
            Ok(info) => info,
            Err(err) => {
                tracing::trace!(
                    name: "wholesym library info failed",
                    module = %path.display(),
                    error = %err,
                    "Skipping custom debug-dir redirect discovery"
                );
                return None;
            }
        };

    let build_id = linux_build_id_string(&library_info)?;
    let standard_path = standard_build_id_debug_path(&build_id)?;
    let actual_path = lookup_local_debug_file(&build_id, debug_dirs)?;
    (actual_path != standard_path).then_some((standard_path, actual_path))
}

#[cfg(target_os = "linux")]
fn linux_build_id_string(info: &wholesym::LibraryInfo) -> Option<String> {
    match &info.code_id {
        Some(CodeId::ElfBuildId(build_id)) => Some(build_id.to_string()),
        _ => None,
    }
}

/// AVMA of a module's ELF header. The header lives at file offset 0,
/// covered by the first PT_LOAD whose `p_vaddr` equals `image_base.svma`,
/// so the runtime address of that SVMA (`image_base.avma`) IS the header
/// AVMA. Holds for both PIE (`svma == 0`) and non-PIE (`svma == p_vaddr`).
#[cfg(target_os = "linux")]
fn recovery_header_avma(image_base: ModuleImageBase) -> u64 {
    image_base.avma
}

/// Identity of an on-disk image, so two processes only share a cached symbol
/// map when they really mapped the same bytes. A rebuilt or replaced file gets
/// a different key and is loaded fresh.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Debug, PartialEq, Eq, Hash)]
struct ImageKey {
    /// Kept alongside the inode because wholesym resolves `.gnu_debuglink`
    /// relative to the image's directory, so two paths to one inode can
    /// legitimately load different debug files.
    path: PathBuf,
    dev: u64,
    inode: u64,
    size: u64,
    mtime: (i64, i64),
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl ImageKey {
    fn for_path(path: &Path) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(path).ok()?;
        Some(Self {
            path: path.to_path_buf(),
            dev: meta.dev(),
            inode: meta.ino(),
            size: meta.size(),
            mtime: (meta.mtime(), meta.mtime_nsec()),
        })
    }

    fn matches_path_metadata(&self, path: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        let Ok(meta) = std::fs::metadata(path) else {
            return false;
        };
        self.path == path
            && self.dev == meta.dev()
            && self.inode == meta.ino()
            && self.size == meta.size()
            && self.mtime == (meta.mtime(), meta.mtime_nsec())
    }
}

/// Debug info that depends only on the file on disk, so it can be shared by
/// every process that maps the same image.
///
/// Loading a `SymbolMap` is what makes symbolization expensive: it parses and
/// memory-maps the module's debug info. Without sharing, profiling N processes
/// that all run the same interpreter loads N identical copies, and peak memory
/// grows with the process count rather than with the amount of data collected.
/// Entries hold [`Weak`] references so the cache only shares maps that some
/// symbolizer is still using: once every holder drops an image it is freed
/// exactly as it was before sharing.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Default)]
struct SharedSymbolMapCache {
    maps: HashMap<ImageKey, LoadState<Weak<WholeSymbolMap>>>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl SharedSymbolMapCache {
    #[cfg(test)]
    fn live_len(&self) -> usize {
        self.maps
            .values()
            .filter(|state| match state {
                LoadState::Loaded(weak) => weak.strong_count() > 0,
                LoadState::Unloaded | LoadState::Failed => false,
            })
            .count()
    }

    fn take_cached(&mut self, key: &ImageKey) -> LoadState<Rc<WholeSymbolMap>> {
        match self.maps.get(key) {
            Some(LoadState::Loaded(weak)) => match weak.upgrade() {
                Some(map) => LoadState::Loaded(map),
                None => {
                    self.maps.remove(key);
                    LoadState::Unloaded
                }
            },
            Some(LoadState::Failed) => LoadState::Failed,
            Some(LoadState::Unloaded) | None => LoadState::Unloaded,
        }
    }

    fn store(&mut self, key: ImageKey, state: &LoadState<Rc<WholeSymbolMap>>) {
        self.maps.insert(key, state.downgrade());
    }
}

/// Cloneable handle to symbol maps shared by several `SymbolizerWrapper`s.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Clone, Default)]
pub struct SharedSymbolMaps(Rc<RefCell<SharedSymbolMapCache>>);

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl SharedSymbolMaps {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of images still held by at least one symbolizer.
    #[cfg(test)]
    fn live_len(&self) -> usize {
        self.0.borrow().live_len()
    }

    /// Cached outcome for `key`, dropping entries whose map has already been
    /// released by every symbolizer that held it. `Unloaded` means "not
    /// cached", so the caller can hand the result straight to `ImageState`.
    fn take_cached(&self, key: &ImageKey) -> LoadState<Rc<WholeSymbolMap>> {
        self.0.borrow_mut().take_cached(key)
    }

    fn store(&self, key: ImageKey, state: &LoadState<Rc<WholeSymbolMap>>) {
        self.0.borrow_mut().store(key, state);
    }
}

/// Wrapper around symbolization with caching.
///
/// Note: NOT thread-safe. Each thread needs its own `SymbolizerWrapper` instance.
pub struct SymbolizerWrapper {
    /// Loaded modules for symbolization
    modules: Vec<SymModule>,

    /// Sorted by `start`, with prefix maximum ends for overlap-safe lookup.
    module_address_index: Box<[ModuleAddressIndexEntry]>,

    /// Per-image state owns the strong symbol entries indexed weakly by address.
    image_states: HashMap<PathBuf, ImageState>,
    resolved_symbols_by_address: HashMap<u64, Weak<[NativeSymbolRef]>>,

    /// Whether to include inlined frames
    include_inlines: bool,

    /// Local debug directories for `.build-id` lookup (Linux only).
    #[cfg(target_os = "linux")]
    local_debug_dirs: Box<[PathBuf]>,

    /// Loaded dyld shared cache mmaps reused across system-library lookups.
    #[cfg(target_os = "macos")]
    dyld_shared_caches: Option<Box<[DyldSharedCacheData]>>,

    /// Shared symbol manager used for symbolization.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    symbol_manager: SymbolManager,

    /// Tokio runtime for wholesym async APIs.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    runtime: TokioRuntime,

    /// Profiled process, for memory recovery of deleted modules.
    #[cfg(target_os = "linux")]
    process: chronon_process::LinuxProcess,

    /// Optional cross-process cache of loaded symbol maps. When several
    /// symbolizers profile processes running the same binaries, this keeps one
    /// copy of each image's debug info instead of one per process.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    shared_symbol_maps: Option<SharedSymbolMaps>,
}

#[derive(Default)]
enum LoadState<T> {
    #[default]
    Unloaded,
    Loaded(T),
    Failed,
}

impl<T> LoadState<T> {
    fn is_attempted(&self) -> bool {
        !matches!(self, Self::Unloaded)
    }

    fn get(&self) -> Option<&T> {
        match self {
            Self::Loaded(value) => Some(value),
            Self::Unloaded | Self::Failed => None,
        }
    }

    #[cfg(target_os = "linux")]
    fn store(&mut self, value: T) {
        *self = Self::Loaded(value);
    }

    #[cfg(target_os = "linux")]
    fn store_failure(&mut self) {
        *self = Self::Failed;
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl<T> LoadState<Rc<T>> {
    /// Same outcome, holding the loaded value weakly.
    fn downgrade(&self) -> LoadState<Weak<T>> {
        match self {
            Self::Loaded(value) => LoadState::Loaded(Rc::downgrade(value)),
            Self::Failed => LoadState::Failed,
            Self::Unloaded => LoadState::Unloaded,
        }
    }
}

#[derive(Default)]
struct ImageState {
    symbols: HashMap<u64, SymbolsRc>,
    /// `Rc` so the loaded map can also live in a [`SharedSymbolMaps`] and be
    /// reused by other processes mapping the same image.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    symbol_map: LoadState<Rc<WholeSymbolMap>>,
    #[cfg(target_os = "linux")]
    debug_redirect: Option<(PathBuf, PathBuf)>,
    #[cfg(target_os = "linux")]
    mem_dynsym: LoadState<MemSymTable>,
    #[cfg(target_os = "linux")]
    memory_symbol_map_attempted: bool,
    #[cfg(target_os = "macos")]
    symbol_table: Option<SymbolTable>,
}

/// Memory-recovered `.dynsym` lookup table for a deleted module. SVMA-keyed.
#[cfg(target_os = "linux")]
struct MemSymTable {
    /// `(start_svma, end_svma, name)`, sorted by `start_svma`.
    funcs: Box<[(u64, u64, Rc<str>)]>,
}

#[cfg(target_os = "linux")]
impl MemSymTable {
    fn build(syms: Vec<crate::linux::elf_loader::MemFuncSym>) -> Option<Self> {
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

    fn lookup(&self, svma: u64) -> Option<&Rc<str>> {
        let idx = self
            .funcs
            .partition_point(|entry| entry.0 <= svma)
            .checked_sub(1)?;
        let (start, end, name) = &self.funcs[idx];
        (svma >= *start && svma < *end).then_some(name)
    }
}

/// A symbol table for a single module (macOS)
#[cfg(target_os = "macos")]
struct SymbolTable {
    /// Sorted list of function ranges in relative-address space.
    symbols: Box<[SymbolEntry]>,
}

#[cfg(target_os = "macos")]
struct SymbolEntry {
    start: u64,
    end: Option<u64>,
    name: String,
}

#[cfg(target_os = "macos")]
struct DyldSharedCacheData {
    path: PathBuf,
    root: Mmap,
    subcaches: Box<[Mmap]>,
}

#[cfg(target_os = "macos")]
impl DyldSharedCacheData {
    fn load(path: PathBuf) -> Option<Self> {
        Some(Self {
            root: map_file_readonly(&path).ok()?,
            subcaches: load_dyld_subcaches(&path),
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
        let image_base = get_image_base(&object);
        let sym_table = build_symbol_table(
            &object,
            image_base,
            MachOData::new(data, header_offset, object.is_64()),
        );
        (!sym_table.symbols.is_empty()).then_some(sym_table)
    }
}

#[cfg(target_os = "macos")]
impl SymbolTable {
    fn new() -> Self {
        Self {
            symbols: Box::default(),
        }
    }

    fn lookup(&self, addr: u64) -> Option<&str> {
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

#[cfg(target_os = "macos")]
impl SymbolEntry {
    fn contains(&self, addr: u64) -> bool {
        match self.end {
            Some(end) => addr >= self.start && addr < end,
            None => addr >= self.start,
        }
    }
}

#[cfg(target_os = "macos")]
struct MachOData<'a> {
    data: &'a [u8],
    header_offset: u64,
    is_64: bool,
}

#[cfg(target_os = "macos")]
impl<'a> MachOData<'a> {
    fn new(data: &'a [u8], header_offset: u64, is_64: bool) -> Self {
        Self {
            data,
            header_offset,
            is_64,
        }
    }

    fn get_function_starts(&self) -> Option<Box<[u64]>> {
        let data = self.function_start_data()?;
        let mut function_starts = Vec::new();
        let mut previous = 0u64;
        let mut bytes = data;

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
            let header = MachHeader64::<Endianness>::parse(self.data, self.header_offset).ok()?;
            extract_linkedit_section(header, self.data, self.header_offset)
        } else {
            let header = MachHeader32::<Endianness>::parse(self.data, self.header_offset).ok()?;
            extract_linkedit_section(header, self.data, self.header_offset)
        }
    }
}

#[cfg(target_os = "macos")]
fn extract_linkedit_section<'a, H: object::read::macho::MachHeader>(
    header: &H,
    data: &'a [u8],
    header_offset: u64,
) -> Option<&'a [u8]> {
    use object::macho::{LinkeditDataCommand, LC_FUNCTION_STARTS};

    let endian = header.endian().ok()?;
    let mut commands = header.load_commands(endian, data, header_offset).ok()?;
    while let Ok(Some(command)) = commands.next() {
        if command.cmd() == LC_FUNCTION_STARTS {
            let command: &LinkeditDataCommand<_> = command.data().ok()?;
            let offset: u64 = command.dataoff.get(endian).into();
            let size: u64 = command.datasize.get(endian).into();
            let end = offset.checked_add(size)?;
            return data.get(offset as usize..end as usize);
        }
    }
    None
}

#[cfg(target_os = "macos")]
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

/// Extract a short module name from a path (file name, or full path as fallback).
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn module_name_rc(path: &Path) -> Rc<str> {
    crate::path_to_name(path).into()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn build_native_symbol(
    name: String,
    source: SourceLocation,
    module: &Rc<str>,
    offset: u64,
    is_python_runtime: bool,
) -> NativeSymbol {
    let is_eval_frame = is_python_runtime && is_eval_frame(&name);
    NativeSymbol::with_flags(
        name,
        source,
        Rc::clone(module),
        offset,
        NativeSymbolFlags {
            is_eval_frame,
            is_python_runtime,
        },
    )
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn build_native_symbols_from_wholesym(
    addr_info: AddressInfo,
    symbol_map: &WholeSymbolMap,
    module: &Rc<str>,
    module_offset: u64,
    is_python_runtime: bool,
    include_inlines: bool,
) -> Vec<NativeSymbol> {
    let fallback_name = symbol_map
        .resolve_symbol_name(addr_info.symbol.name)
        .into_owned();
    let fallback_symbol = move |source: SourceLocation| {
        build_native_symbol(
            fallback_name.clone(),
            source,
            module,
            module_offset,
            is_python_runtime,
        )
    };

    let frame_capacity = addr_info.frames.as_ref().map_or(1, |frames| {
        if include_inlines {
            frames.len().max(1)
        } else {
            usize::from(!frames.is_empty())
        }
    });
    let mut symbols = Vec::with_capacity(frame_capacity);
    let mut push_frame_symbol = |frame: wholesym::FrameDebugInfo| {
        let file = frame
            .file_path
            .map(|path| symbol_map.resolve_source_file_path(path))
            .map(|path| Rc::<str>::from(path.display_path().into_owned()));
        let source = SourceLocation {
            file,
            line: frame.line_number,
            column: frame.column_number,
            function_start_line: frame.function_start_line,
            function_start_column: frame.function_start_column,
        };
        let symbol = match frame.function {
            Some(function) => build_native_symbol(
                symbol_map.resolve_function_name(function).into_owned(),
                source,
                module,
                module_offset,
                is_python_runtime,
            ),
            None => fallback_symbol(source),
        };
        symbols.push(symbol);
    };

    if let Some(frames) = addr_info.frames {
        let mut frames = frames.into_iter();
        if include_inlines {
            for frame in frames {
                push_frame_symbol(frame);
            }
        } else if let Some(frame) = frames.next() {
            push_frame_symbol(frame);
        }
    }

    if symbols.is_empty() {
        symbols.push(fallback_symbol(SourceLocation::default()));
    }
    symbols
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct ResolvedImage {
    path: PathBuf,
    #[cfg(target_os = "linux")]
    image_base: ModuleImageBase,
    #[cfg(target_os = "linux")]
    svma: u64,
    module_offset: u64,
    module_name: Rc<str>,
    is_python_runtime: bool,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
trait SymbolizationBackend {
    const EXECUTABLE_ONLY: bool;
    const CACHE_MISSING_IMAGE_BASE: bool;

    fn resolve(symbolizer: &mut SymbolizerWrapper, image: &ResolvedImage) -> Vec<NativeSymbol>;
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct PlatformBackend;

#[cfg(target_os = "linux")]
impl SymbolizationBackend for PlatformBackend {
    const EXECUTABLE_ONLY: bool = true;
    const CACHE_MISSING_IMAGE_BASE: bool = false;

    fn resolve(symbolizer: &mut SymbolizerWrapper, image: &ResolvedImage) -> Vec<NativeSymbol> {
        symbolizer.ensure_memory_symbol_map(&image.path, image.image_base);
        let mut symbols = symbolizer
            .symbolize_with_wholesym(
                &image.path,
                LookupAddress::Svma(image.svma),
                image.module_offset,
                &image.module_name,
                image.is_python_runtime,
            )
            .unwrap_or_default();

        if symbols.is_empty() {
            if let Some(name) =
                symbolizer.lookup_mem_dynsym(&image.path, image.image_base, image.svma)
            {
                symbols.push(build_native_symbol(
                    name.to_string(),
                    SourceLocation::default(),
                    &image.module_name,
                    image.module_offset,
                    image.is_python_runtime,
                ));
            }
        }
        symbols
    }
}

#[cfg(target_os = "macos")]
impl SymbolizationBackend for PlatformBackend {
    const EXECUTABLE_ONLY: bool = false;
    const CACHE_MISSING_IMAGE_BASE: bool = true;

    fn resolve(symbolizer: &mut SymbolizerWrapper, image: &ResolvedImage) -> Vec<NativeSymbol> {
        if !is_macos_system_library(&image.path) {
            if let Ok(relative_lookup) = u32::try_from(image.module_offset) {
                if let Some(symbols) = symbolizer.symbolize_with_wholesym(
                    &image.path,
                    LookupAddress::Relative(relative_lookup),
                    image.module_offset,
                    &image.module_name,
                    image.is_python_runtime,
                ) {
                    return symbols;
                }
            }
        }

        symbolizer.ensure_symbol_table_loaded(&image.path);

        let mut symbols = Vec::new();
        let name = symbolizer
            .image_states
            .get(&image.path)
            .and_then(|state| state.symbol_table.as_ref())
            .and_then(|table| table.lookup(image.module_offset));
        if let Some(name) = name {
            symbols.push(build_native_symbol(
                name.to_string(),
                SourceLocation::default(),
                &image.module_name,
                image.module_offset,
                image.is_python_runtime,
            ));
        }
        symbols
    }
}

impl SymbolizerWrapper {
    /// Create a new symbolizer for the given process.
    #[cfg(target_os = "linux")]
    pub fn new(pid: u32) -> crate::Result<Self> {
        Self::with_process(chronon_process::LinuxProcess::without_liveness_check(
            pid as i32,
        ))
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn with_process(process: chronon_process::LinuxProcess) -> crate::Result<Self> {
        let runtime = TokioRuntimeBuilder::new_current_thread()
            .enable_all()
            .build()?;
        let local_debug_dirs = parse_debug_dirs();
        let symbol_manager =
            SymbolManager::with_config(build_symbol_manager_config(&local_debug_dirs, &[]));
        let local_debug_dirs = local_debug_dirs.into_boxed_slice();

        Ok(Self {
            modules: Vec::new(),
            module_address_index: Box::default(),
            image_states: HashMap::default(),
            resolved_symbols_by_address: HashMap::default(),
            include_inlines: true,
            local_debug_dirs,
            symbol_manager,
            runtime,
            process,
            shared_symbol_maps: None,
        })
    }

    /// Create a new symbolizer for the given process.
    #[cfg(target_os = "macos")]
    pub fn new(_pid: u32) -> crate::Result<Self> {
        let runtime = TokioRuntimeBuilder::new_current_thread()
            .enable_all()
            .build()?;
        let symbol_manager = SymbolManager::with_config(build_symbol_manager_config(&[], &[]));

        Ok(Self {
            modules: Vec::new(),
            module_address_index: Box::default(),
            image_states: HashMap::default(),
            resolved_symbols_by_address: HashMap::default(),
            include_inlines: true,
            dyld_shared_caches: None,
            symbol_manager,
            runtime,
            shared_symbol_maps: None,
        })
    }

    /// Create a symbolizer that reuses `shared` for loaded symbol maps.
    ///
    /// Pass the same handle to every symbolizer in a profiling session so that
    /// processes running the same binaries load each image's debug info once.
    ///
    /// # Errors
    ///
    /// Returns an error when the underlying symbolizer or its async runtime
    /// cannot be initialized.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn with_shared_symbol_maps(
        pid: u32,
        shared_symbol_maps: SharedSymbolMaps,
    ) -> crate::Result<Self> {
        let mut symbolizer = Self::new(pid)?;
        symbolizer.shared_symbol_maps = Some(shared_symbol_maps);
        Ok(symbolizer)
    }

    /// Enable or disable inline frame expansion
    pub(crate) fn set_include_inlines(&mut self, include: bool) {
        if self.include_inlines == include {
            return;
        }
        self.include_inlines = include;
        self.resolved_symbols_by_address.clear();
        for state in self.image_states.values_mut() {
            state.symbols.clear();
        }
    }

    fn cache_insert(&mut self, addr: u64, path: &Path, value: SymbolsRc) {
        let weak = Rc::downgrade(&value);
        self.image_states
            .entry(path.to_path_buf())
            .or_default()
            .symbols
            .insert(addr, value);
        self.resolved_symbols_by_address.insert(addr, weak);
    }

    fn cached_symbols_by_address(&mut self, addr: u64) -> Option<SymbolsRc> {
        let symbols = self
            .resolved_symbols_by_address
            .get(&addr)
            .and_then(Weak::upgrade);
        if symbols.is_none() {
            self.resolved_symbols_by_address.remove(&addr);
        }
        symbols
    }

    fn evict_path_state(&mut self, path: &Path) -> bool {
        let state = self.image_states.remove(path);
        if let Some(state) = state.as_ref() {
            for address in state.symbols.keys() {
                self.resolved_symbols_by_address.remove(address);
            }
        }
        #[cfg(target_os = "linux")]
        {
            state.is_some_and(|state| state.debug_redirect.is_some())
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = state;
            false
        }
    }

    fn evict_path_states<'a>(&mut self, paths: impl IntoIterator<Item = &'a Path>) {
        let mut rebuild_symbol_manager = false;
        for path in paths {
            rebuild_symbol_manager |= self.evict_path_state(path);
        }
        #[cfg(target_os = "linux")]
        if rebuild_symbol_manager {
            self.rebuild_symbol_manager();
        }
        #[cfg(not(target_os = "linux"))]
        let _ = rebuild_symbol_manager;
    }

    /// Discard all cached symbolization state for the supplied module paths.
    pub(crate) fn invalidate_paths<'a>(&mut self, paths: impl IntoIterator<Item = &'a Path>) {
        self.evict_path_states(paths);
    }

    /// Set modules for symbolization.
    ///
    /// Diffs old vs new module paths to avoid re-loading symbol maps for
    /// modules that haven't changed. Linux debug-file redirects are discovered
    /// lazily during symbol loading.
    pub fn set_modules(&mut self, modules: Vec<SymModule>) {
        let stale_images = stale_image_paths(&self.modules, &modules);
        self.evict_path_states(stale_images.iter().map(PathBuf::as_path));

        self.modules = modules;
        self.rebuild_module_address_index();
    }

    fn symbol_map_attempted(&self, path: &Path) -> bool {
        self.image_states
            .get(path)
            .is_some_and(|state| state.symbol_map.is_attempted())
    }

    fn executable_images(&self) -> BTreeMap<PathBuf, Option<ModuleImageBase>> {
        let mut images = BTreeMap::<PathBuf, Option<ModuleImageBase>>::new();
        for module in self.modules.iter().filter(|module| module.is_executable) {
            let image_base = images.entry(module.path.clone()).or_default();
            if image_base.is_none() {
                *image_base = module.image_base;
            }
        }
        images
    }

    /// Load symbol data for every mapped executable image. Address lookup stays
    /// lazy; only the expensive per-image parsing is done up front.
    pub(crate) fn prepare(&mut self) {
        let images = self.executable_images();
        let started_at = Instant::now();
        let image_count = images.len();

        #[cfg(target_os = "linux")]
        {
            let (file_images, memory_images): (Vec<_>, Vec<_>) =
                images.into_iter().partition(|(path, _)| path.exists());
            let unloaded_file_paths: Vec<PathBuf> = file_images
                .into_iter()
                .map(|(path, _)| path)
                .filter(|path| !self.symbol_map_attempted(path))
                .collect();

            self.prefetch_linux_debug_redirects(&unloaded_file_paths);
            for path in unloaded_file_paths {
                self.ensure_symbol_map_loaded_after_prefetch(&path);
            }

            for (path, image_base) in memory_images {
                let Some(image_base) = image_base else {
                    continue;
                };
                self.ensure_memory_symbol_map_loaded(&path, image_base);
                self.ensure_mem_dynsym_loaded_from_memory(&path, image_base);
            }
        }

        #[cfg(target_os = "macos")]
        for (path, _) in images {
            if is_macos_system_library(&path) {
                self.ensure_symbol_table_loaded(&path);
            } else {
                self.ensure_symbol_map_loaded_after_prefetch(&path);
            }
        }

        tracing::debug!(
            target: "chronon::native::symbols",
            image_count,
            elapsed_ms = started_at.elapsed().as_millis(),
            "native symbol metadata warmup completed"
        );
    }

    pub(crate) fn update_modules_for_path(&mut self, path: &Path, modules: Box<[SymModule]>) {
        let unchanged = self
            .modules
            .iter()
            .filter(|module| module.path == path)
            .map(MappingLayout::from)
            .eq(modules.iter().map(MappingLayout::from));
        if unchanged {
            return;
        }

        self.evict_path_states(std::iter::once(path));

        self.modules.retain(|module| module.path != path);
        self.modules.extend(modules.into_vec());
        self.rebuild_module_address_index();
    }

    fn rebuild_module_address_index(&mut self) {
        self.module_address_index = build_module_address_index(&self.modules);
    }

    fn find_mapping(&self, addr: u64, executable_only: bool) -> Option<MappingId> {
        let mut idx = self
            .module_address_index
            .partition_point(|entry| entry.start <= addr);

        while idx > 0 {
            idx -= 1;
            let entry = &self.module_address_index[idx];
            if addr < entry.end {
                let module = &self.modules[entry.mapping.0];
                if !executable_only || module.is_executable {
                    return Some(entry.mapping);
                }
            }
            if idx == 0 || self.module_address_index[idx - 1].max_end <= addr {
                break;
            }
        }

        None
    }

    #[cfg(target_os = "linux")]
    fn rebuild_symbol_manager(&mut self) {
        let all_redirects: Vec<(PathBuf, PathBuf)> = self
            .image_states
            .values()
            .filter_map(|state| state.debug_redirect.clone())
            .collect();
        self.symbol_manager = SymbolManager::with_config(build_symbol_manager_config(
            &self.local_debug_dirs,
            &all_redirects,
        ));
    }

    /// Look up `svma` in the memory-recovered `.dynsym` for a deleted module,
    /// building the table on first miss. No-op when the file still exists.
    #[cfg(target_os = "linux")]
    fn lookup_mem_dynsym(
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
    fn mem_dynsym_attempted(&self, path: &Path) -> bool {
        self.image_states
            .get(path)
            .is_some_and(|state| state.mem_dynsym.is_attempted())
    }

    #[cfg(target_os = "linux")]
    fn ensure_mem_dynsym_loaded(&mut self, path: &Path, image_base: ModuleImageBase) {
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
    fn ensure_mem_dynsym_loaded_from_memory(&mut self, path: &Path, image_base: ModuleImageBase) {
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
    fn ensure_memory_symbol_map(&mut self, path: &Path, image_base: ModuleImageBase) {
        if path.exists() {
            return;
        }
        self.ensure_memory_symbol_map_loaded(path, image_base);
    }

    #[cfg(target_os = "linux")]
    fn ensure_memory_symbol_map_loaded(&mut self, path: &Path, image_base: ModuleImageBase) {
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
    fn recover_symbol_map_from_memory(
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

    /// Resolve a batch of instruction addresses into a caller-owned buffer.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn symbolize_batch_into(&mut self, addrs: &[u64], results: &mut Vec<SymbolsRc>) {
        self.symbolize_batch_with::<PlatformBackend>(addrs, results);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn symbolize_batch_with<B: SymbolizationBackend>(
        &mut self,
        addrs: &[u64],
        results: &mut Vec<SymbolsRc>,
    ) {
        results.clear();
        if addrs.is_empty() {
            return;
        }

        results.reserve(addrs.len());
        let mut empty = None;

        for &addr in addrs {
            if let Some(cached) = self.cached_symbols_by_address(addr) {
                results.push(cached);
                continue;
            }

            let Some(mapping) = self.find_mapping(addr, B::EXECUTABLE_ONLY) else {
                results.push(empty_symbols_rc(&mut empty));
                continue;
            };
            let path = self.modules[mapping.0].path.clone();
            let module = &self.modules[mapping.0];
            let is_python_runtime = module.is_python_runtime;
            let Some(image_base) = module.image_base else {
                let symbols = empty_symbols_rc(&mut empty);
                if B::CACHE_MISSING_IMAGE_BASE {
                    self.cache_insert(addr, &path, Rc::clone(&symbols));
                }
                results.push(symbols);
                continue;
            };

            let Some(module_offset) = image_base.relative_address(addr) else {
                results.push(empty_symbols_rc(&mut empty));
                continue;
            };
            #[cfg(target_os = "linux")]
            let Some(svma) = image_base.svma_for_avma(addr) else {
                results.push(empty_symbols_rc(&mut empty));
                continue;
            };

            let image = ResolvedImage {
                path,
                #[cfg(target_os = "linux")]
                image_base,
                #[cfg(target_os = "linux")]
                svma,
                module_offset,
                module_name: module_name_rc(&module.path),
                is_python_runtime,
            };
            let symbols_rc = symbols_rc(B::resolve(self, &image));
            self.cache_insert(addr, &image.path, Rc::clone(&symbols_rc));
            results.push(symbols_rc);
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn symbolize_with_wholesym(
        &mut self,
        path: &Path,
        lookup_address: LookupAddress,
        module_offset: u64,
        module_rc: &Rc<str>,
        is_python_runtime: bool,
    ) -> Option<Vec<NativeSymbol>> {
        self.ensure_symbol_map_loaded(path);
        let symbol_map = self.image_states.get(path)?.symbol_map.get()?;
        let addr_info = self.runtime.block_on(symbol_map.lookup(lookup_address))?;
        Some(build_native_symbols_from_wholesym(
            addr_info,
            symbol_map,
            module_rc,
            module_offset,
            is_python_runtime,
            self.include_inlines,
        ))
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn ensure_symbol_map_loaded(&mut self, path: &Path) {
        if self.symbol_map_attempted(path) {
            return;
        }

        #[cfg(target_os = "linux")]
        self.prefetch_linux_debug_redirects([path]);

        self.ensure_symbol_map_loaded_after_prefetch(path);
    }

    fn ensure_symbol_map_loaded_after_prefetch(&mut self, path: &Path) {
        if self.symbol_map_attempted(path) {
            return;
        }

        let shared = self
            .shared_symbol_maps
            .clone()
            .and_then(|maps| Some((maps, ImageKey::for_path(path)?)));

        if let Some((maps, key)) = &shared {
            let cached = maps.take_cached(key);
            if cached.is_attempted() {
                self.image_states
                    .entry(path.to_path_buf())
                    .or_default()
                    .symbol_map = cached;
                return;
            }
        }

        let started_at = Instant::now();
        #[cfg(target_os = "macos")]
        let disambiguator = Some(MultiArchDisambiguator::BestMatchForNative);
        #[cfg(target_os = "linux")]
        let disambiguator = None;
        let loaded = self.runtime.block_on(
            self.symbol_manager
                .load_symbol_map_for_binary_at_path(path, disambiguator),
        );
        if let Err(err) = &loaded {
            tracing::debug!(
                name: "wholesym load failed",
                module = %path.display(),
                error = %err,
                "wholesym failed to load symbols for module"
            );
        }
        let succeeded = loaded.is_ok();
        let state = self.image_states.entry(path.to_path_buf()).or_default();
        state.symbol_map = match loaded {
            Ok(symbol_map) => LoadState::Loaded(Rc::new(symbol_map)),
            Err(_) => LoadState::Failed,
        };
        if let Some((maps, key)) = shared {
            // Do not publish a map under stale metadata if the image was
            // replaced while wholesym was opening it.
            if key.matches_path_metadata(path) {
                maps.store(key, &state.symbol_map);
            }
        }
        tracing::debug!(
            target: "chronon::native::symbols",
            module = %path.display(),
            elapsed_ms = started_at.elapsed().as_millis(),
            loaded = succeeded,
            "native symbol map load completed"
        );
    }

    /// Discover and cache debug-file redirects for `paths` (skipping ones
    /// already cached); rebuild the `SymbolManager` once if anything new.
    #[cfg(target_os = "linux")]
    pub(crate) fn prefetch_linux_debug_redirects<P>(&mut self, paths: impl IntoIterator<Item = P>)
    where
        P: AsRef<Path>,
    {
        let started_at = Instant::now();
        let mut attempted = 0usize;
        let mut discovered = 0usize;
        for path in paths {
            let path = path.as_ref();
            if self
                .image_states
                .get(path)
                .is_some_and(|state| state.debug_redirect.is_some())
            {
                continue;
            }
            attempted += 1;
            let module_started_at = Instant::now();
            let redirect =
                discover_linux_debug_file_redirect(&self.runtime, path, &self.local_debug_dirs);
            tracing::debug!(
                target: "chronon::native::symbols",
                module = %path.display(),
                elapsed_ms = module_started_at.elapsed().as_millis(),
                found = redirect.is_some(),
                "debug-file redirect discovery completed"
            );
            if let Some(redirect) = redirect {
                self.image_states
                    .entry(path.to_path_buf())
                    .or_default()
                    .debug_redirect = Some(redirect);
                discovered += 1;
            }
        }
        if discovered != 0 {
            self.rebuild_symbol_manager();
        }
        tracing::debug!(
            target: "chronon::native::symbols",
            attempted,
            discovered,
            elapsed_ms = started_at.elapsed().as_millis(),
            "debug-file redirect discovery phase completed"
        );
    }

    #[cfg(target_os = "macos")]
    fn dyld_shared_caches(&mut self) -> &[DyldSharedCacheData] {
        let caches = self.dyld_shared_caches.get_or_insert_with(|| {
            dyld_shared_cache_candidate_paths()
                .filter_map(DyldSharedCacheData::load)
                .collect::<Vec<_>>()
                .into_boxed_slice()
        });
        &caches[..]
    }

    #[cfg(target_os = "macos")]
    fn ensure_symbol_table_loaded(&mut self, path: &Path) {
        let loaded = self
            .image_states
            .get(path)
            .is_some_and(|state| state.symbol_table.is_some());
        if loaded {
            return;
        }
        let symbol_table = self.load_symbol_table_for_module(path);
        self.image_states
            .entry(path.to_path_buf())
            .or_default()
            .symbol_table = Some(symbol_table);
    }

    #[cfg(target_os = "macos")]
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

#[cfg(target_os = "macos")]
fn is_macos_system_library(path: &Path) -> bool {
    let path = path.to_string_lossy();
    path.starts_with("/usr/") || path.starts_with("/System/")
}

#[cfg(target_os = "macos")]
fn dyld_shared_cache_candidate_paths() -> impl Iterator<Item = PathBuf> {
    #[cfg(target_arch = "aarch64")]
    const ARCHES: &[&str] = &["arm64e", "arm64"];
    #[cfg(target_arch = "x86_64")]
    const ARCHES: &[&str] = &["x86_64h", "x86_64"];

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

#[cfg(target_os = "macos")]
fn with_path_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_owned();
    os.push(suffix);
    PathBuf::from(os)
}

#[cfg(target_os = "macos")]
fn load_dyld_subcaches(root_path: &Path) -> Box<[Mmap]> {
    let mut subcaches = Vec::with_capacity(8);

    for index in 1.. {
        let plain = with_path_suffix(root_path, &format!(".{index}"));
        let padded = with_path_suffix(root_path, &format!(".{index:02}"));
        if let Some(mmap) = map_file_readonly(&plain)
            .ok()
            .or_else(|| map_file_readonly(&padded).ok())
        {
            subcaches.push(mmap);
        } else {
            break;
        }
    }

    if let Ok(symbols_cache) = map_file_readonly(&with_path_suffix(root_path, ".symbols")) {
        subcaches.push(symbols_cache);
    }

    subcaches.into_boxed_slice()
}

#[cfg(target_os = "macos")]
fn load_symbols_from_dyld_shared_cache(
    module_path: &Path,
    dyld_shared_caches: &[DyldSharedCacheData],
) -> Option<SymbolTable> {
    let module_path = module_path.to_str()?;

    for cache in dyld_shared_caches {
        if let Some(sym_table) = cache.load_symbol_table(module_path) {
            tracing::debug!(
                name: "Symbols loaded",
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

#[cfg(target_os = "macos")]
fn insert_symbol_name(symbols: &mut BTreeMap<u64, String>, addr: u64, name: &str) {
    let name = name.strip_prefix('_').unwrap_or(name);
    symbols.entry(addr).or_insert_with(|| name.to_string());
}

#[cfg(target_os = "macos")]
fn next_boundary_after(boundaries: &BTreeSet<u64>, start: u64) -> Option<u64> {
    boundaries
        .range((Bound::Excluded(start), Bound::Unbounded))
        .next()
        .copied()
}

#[cfg(target_os = "macos")]
fn build_symbol_table(
    obj: &object::File<'_>,
    image_base: u64,
    macho_data: MachOData<'_>,
) -> SymbolTable {
    use object::{ObjectSection, ObjectSymbol, SectionFlags, SectionKind, SymbolKind};

    let executable_sections: HashSet<_> = obj
        .sections()
        .filter_map(|section| match (section.kind(), section.flags()) {
            (SectionKind::Text, _) => Some(section.index()),
            (SectionKind::UninitializedData, SectionFlags::Elf { sh_flags })
                if sh_flags & u64::from(object::elf::SHF_EXECINSTR) != 0 =>
            {
                Some(section.index())
            }
            _ => None,
        })
        .collect();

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
        for export in exports {
            let Some(start) = export.address().checked_sub(image_base) else {
                continue;
            };
            boundaries.insert(start);
            let name = String::from_utf8_lossy(export.name());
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
#[cfg(target_os = "macos")]
fn load_symbols_from_file(path: &Path) -> SymbolTable {
    use object::{FileKind, Object};

    let mmap = match map_file_readonly(path) {
        Ok(mmap) => mmap,
        Err(e) => {
            tracing::debug!(
                name: "Binary read failed",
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
            tracing::debug!(name: "File kind detection failed", "Failed to detect file kind for {}: {}", path.display(), e);
            return SymbolTable::new();
        }
    };

    let obj_data: &[u8] = match kind {
        FileKind::MachOFat32 | FileKind::MachOFat64 => {
            // Fat binary - extract the native architecture slice
            match crate::macos::native_macho_slice(&mmap[..]) {
                Ok(Some(slice)) => slice,
                Ok(None) => {
                    tracing::debug!(name: "Fat binary arch mismatch", "No matching architecture in fat binary: {}", path.display());
                    return SymbolTable::new();
                }
                Err(error) => {
                    tracing::debug!(name: "Fat binary parse failed", module = %path.display(), error = %error);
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
            tracing::debug!(
                name: "Symbols loaded",
                "Loaded {} symbols from {} (image_base=0x{:x})",
                sym_table.symbols.len(),
                path.display(),
                image_base
            );
            for (i, entry) in sym_table.symbols.iter().take(5).enumerate() {
                tracing::trace!(
                    name: "Symbol entry",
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
            tracing::debug!(
                name: "Mach-O parse failed",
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
#[cfg(target_os = "macos")]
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_eval_frame_tail_call_variants() {
        assert!(is_eval_frame("_TAIL_CALL_BINARY_OP.llvm.1234567890"));
        assert!(is_eval_frame("TAIL_CALL_CALL.llvm.9000656869750701268"));
        assert!(is_eval_frame("_TAIL_CALL_RESUME"));
        assert!(is_eval_frame("TAIL_CALL_CALL"));
        assert!(!is_eval_frame("some_function.llvm.123"));
    }

    #[test]
    fn eval_frame_flag_is_limited_to_python_runtime_modules() {
        let module: Rc<str> = "example.so".into();
        let python_symbol = build_native_symbol(
            "_TAIL_CALL_RESUME".to_owned(),
            SourceLocation::default(),
            &module,
            0,
            true,
        );
        let unrelated_symbol = build_native_symbol(
            "_TAIL_CALL_RESUME".to_owned(),
            SourceLocation::default(),
            &module,
            0,
            false,
        );

        assert!(python_symbol.is_eval_frame);
        assert!(!unrelated_symbol.is_eval_frame);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn recovery_header_avma_returns_image_base_avma_for_pie_and_non_pie() {
        // PIE: base_svma 0, loaded anywhere.
        assert_eq!(
            recovery_header_avma(ModuleImageBase::new(0x7faff0c00000, 0)),
            0x7faff0c00000,
        );
        // Non-PIE ET_EXEC: base_svma is the first PT_LOAD's fixed p_vaddr.
        assert_eq!(
            recovery_header_avma(ModuleImageBase::new(0x400000, 0x400000)),
            0x400000,
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn prepare_caches_memory_backed_source_attempts() -> crate::Result<()> {
        let path = PathBuf::from("/chronon-test/deleted-native-image.so");
        assert!(!path.exists());
        let mut symbolizer = SymbolizerWrapper::new(0)?;
        symbolizer.set_modules(vec![SymModule {
            path: path.clone(),
            avma_range: 0x1000..0x2000,
            image_base: Some(ModuleImageBase::new(0x1000, 0)),
            is_executable: true,
            is_python_runtime: false,
        }]);

        symbolizer.prepare();

        let state = symbolizer.image_states.get(&path).expect("prepared image");
        assert!(state.symbol_map.is_attempted());
        assert!(state.mem_dynsym.is_attempted());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_mem_sym_table_lookup_covers_ranges() {
        use crate::linux::elf_loader::MemFuncSym;
        let mk = |svma_start, size, name: &str| MemFuncSym {
            svma_start,
            size,
            name: name.to_string(),
        };
        // Deliberately unsorted, with one zero-size symbol (`gap`) whose end must
        // be inferred from the next symbol's start.
        let table = MemSymTable::build(vec![
            mk(0x2000, 0x40, "two"),
            mk(0x1000, 0x80, "one"),
            mk(0x1500, 0, "gap"),
        ])
        .expect("non-empty table");

        assert_eq!(table.lookup(0x1000).map(|n| &**n), Some("one"));
        assert_eq!(table.lookup(0x107f).map(|n| &**n), Some("one"));
        assert_eq!(table.lookup(0x1080), None); // past `one`, before `gap`
        assert_eq!(table.lookup(0x1500).map(|n| &**n), Some("gap"));
        // zero-size `gap` is extended up to the next symbol's start (0x2000).
        assert_eq!(table.lookup(0x1fff).map(|n| &**n), Some("gap"));
        assert_eq!(table.lookup(0x2010).map(|n| &**n), Some("two"));
        assert_eq!(table.lookup(0x3000), None); // above everything
        assert!(MemSymTable::build(vec![]).is_none());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn test_sym_module_with_range(path: &str, avma_range: Range<u64>) -> SymModule {
        SymModule {
            path: PathBuf::from(path),
            avma_range,
            image_base: Some(ModuleImageBase::new(0, 0)),
            is_executable: true,
            is_python_runtime: false,
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn shared_symbol_maps_reuse_one_load_across_processes() -> crate::Result<()> {
        // The real binary is a convenient image that is guaranteed to exist and
        // to have something loadable for wholesym.
        let path = std::env::current_exe().expect("test binary path");
        let shared = SharedSymbolMaps::new();

        let mut first = SymbolizerWrapper::with_shared_symbol_maps(0, shared.clone())?;
        first.ensure_symbol_map_loaded(&path);
        let loaded_by_first = first.image_states[&path].symbol_map.get().cloned();

        let mut second = SymbolizerWrapper::with_shared_symbol_maps(0, shared.clone())?;
        second.ensure_symbol_map_loaded(&path);
        let loaded_by_second = second.image_states[&path].symbol_map.get().cloned();

        match (loaded_by_first, loaded_by_second) {
            (Some(a), Some(b)) => {
                assert!(
                    Rc::ptr_eq(&a, &b),
                    "second symbolizer should reuse the first symbolizer's map"
                );
                assert_eq!(shared.live_len(), 1);
            }
            // wholesym could not load this image here; sharing is untestable.
            _ => assert_eq!(shared.live_len(), 0),
        }
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn shared_symbol_maps_release_maps_once_every_holder_drops() -> crate::Result<()> {
        let path = std::env::current_exe().expect("test binary path");
        let shared = SharedSymbolMaps::new();

        let mut symbolizer = SymbolizerWrapper::with_shared_symbol_maps(0, shared.clone())?;
        symbolizer.ensure_symbol_map_loaded(&path);
        drop(symbolizer);

        // Entries are weak, so nothing is retained on the cache's behalf.
        assert_eq!(shared.live_len(), 0);
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn shared_symbol_maps_do_not_alias_distinct_files_at_one_path() {
        let dir = std::env::temp_dir().join(format!("chronon-image-key-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("image");

        std::fs::write(&path, b"first").expect("write");
        let first = ImageKey::for_path(&path).expect("key for first file");
        std::fs::remove_file(&path).expect("remove");
        std::fs::write(&path, b"second-with-different-length").expect("rewrite");
        let second = ImageKey::for_path(&path).expect("key for second file");
        let _ = std::fs::remove_dir_all(&dir);

        assert_ne!(
            first, second,
            "replacing the file at a path must not reuse the cached map"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn module_address_index_handles_overlapping_ranges() -> crate::Result<()> {
        let outer = test_sym_module_with_range("/tmp/outer", 0x1000..0x5000);
        let mut inner = test_sym_module_with_range("/tmp/inner", 0x2000..0x3000);
        inner.is_executable = false;

        let mut symbolizer = SymbolizerWrapper::new(0)?;
        symbolizer.set_modules(vec![outer, inner]);

        assert_eq!(symbolizer.find_mapping(0x2500, false), Some(MappingId(1)));
        assert_eq!(symbolizer.find_mapping(0x2500, true), Some(MappingId(0)));
        assert_eq!(symbolizer.find_mapping(0x4000, false), Some(MappingId(0)));
        assert_eq!(symbolizer.find_mapping(0x5000, false), None);
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    struct TestBackend;

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    impl SymbolizationBackend for TestBackend {
        const EXECUTABLE_ONLY: bool = true;
        const CACHE_MISSING_IMAGE_BASE: bool = false;

        fn resolve(_: &mut SymbolizerWrapper, _: &ResolvedImage) -> Vec<NativeSymbol> {
            Vec::new()
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    struct PanicBackend;

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    impl SymbolizationBackend for PanicBackend {
        const EXECUTABLE_ONLY: bool = true;
        const CACHE_MISSING_IMAGE_BASE: bool = false;

        fn resolve(_: &mut SymbolizerWrapper, _: &ResolvedImage) -> Vec<NativeSymbol> {
            panic!("cached address reached backend")
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn shared_batch_driver_caches_results_in_image_state() -> crate::Result<()> {
        let path = PathBuf::from("/tmp/libcached.so");
        let mut symbolizer = SymbolizerWrapper::new(0)?;
        symbolizer.set_modules(vec![SymModule {
            path: path.clone(),
            avma_range: 0x1000..0x2000,
            image_base: Some(ModuleImageBase::new(0x1000, 0)),
            is_executable: true,
            is_python_runtime: false,
        }]);

        let mut results = Vec::new();
        symbolizer.symbolize_batch_with::<TestBackend>(&[0x1234, 0x1234], &mut results);

        assert_eq!(results.len(), 2);
        assert!(Rc::ptr_eq(&results[0], &results[1]));
        assert_eq!(symbolizer.image_states[&path].symbols.len(), 1);
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn resolved_symbol_cache_bypasses_mapping_and_backend() -> crate::Result<()> {
        let path = PathBuf::from("/tmp/libcached.so");
        let symbols = symbols_rc(Vec::new());
        let mut symbolizer = SymbolizerWrapper::new(0)?;
        symbolizer.cache_insert(0x1234, &path, Rc::clone(&symbols));

        let mut results = Vec::new();
        symbolizer.symbolize_batch_with::<PanicBackend>(&[0x1234], &mut results);

        assert_eq!(results.len(), 1);
        assert!(Rc::ptr_eq(&results[0], &symbols));

        symbolizer.set_include_inlines(false);
        assert!(symbolizer.resolved_symbols_by_address.is_empty());
        assert!(symbolizer.image_states[&path].symbols.is_empty());
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn test_symbol_table_lookup() {
        let table = SymbolTable {
            symbols: vec![
                SymbolEntry {
                    start: 0x1000,
                    end: Some(0x1800),
                    name: "func_a".to_string(),
                },
                SymbolEntry {
                    start: 0x2000,
                    end: Some(0x2800),
                    name: "func_b".to_string(),
                },
                SymbolEntry {
                    start: 0x3000,
                    end: None,
                    name: "func_c".to_string(),
                },
            ]
            .into_boxed_slice(),
        };

        // Exact match
        assert_eq!(table.lookup(0x1000), Some("func_a"));

        // Within func_a's range
        assert_eq!(table.lookup(0x1500), Some("func_a"));

        // Gap between func_a and func_b should not overreach.
        assert_eq!(table.lookup(0x1900), None);

        // Within func_b's range
        assert_eq!(table.lookup(0x2500), Some("func_b"));

        // Before first symbol
        assert_eq!(table.lookup(0x500), None);

        // After last symbol
        assert_eq!(table.lookup(0x4000), Some("func_c"));
    }

    #[test]
    fn test_build_id_path_construction() {
        // Test the hex encoding and path construction logic used by lookup_local_debug_file
        // Build ID: 00db9c4d7f584f8f622578265ba9abd86723710f (20 bytes)
        let build_id: Vec<u8> = vec![
            0x00, 0xdb, 0x9c, 0x4d, 0x7f, 0x58, 0x4f, 0x8f, 0x62, 0x25, 0x78, 0x26, 0x5b, 0xa9,
            0xab, 0xd8, 0x67, 0x23, 0x71, 0x0f,
        ];

        let hex_id: String = build_id.iter().fold(String::new(), |mut s, b| {
            use std::fmt::Write;
            let _ = write!(s, "{b:02x}");
            s
        });
        assert_eq!(hex_id, "00db9c4d7f584f8f622578265ba9abd86723710f");

        let (dir_part, file_part) = (&hex_id[..2], &hex_id[2..]);
        assert_eq!(dir_part, "00");
        assert_eq!(file_part, "db9c4d7f584f8f622578265ba9abd86723710f");

        // Verify path construction matches expected .build-id layout
        let base_dir = PathBuf::from("/usr/lib/debug");
        let path = base_dir
            .join(".build-id")
            .join(dir_part)
            .join(format!("{file_part}.debug"));
        assert_eq!(
            path,
            PathBuf::from(
                "/usr/lib/debug/.build-id/00/db9c4d7f584f8f622578265ba9abd86723710f.debug"
            )
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_lookup_local_debug_file_uses_configured_root() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("chronon-symbols-{unique}"));
        let debug_root = root.join("custom-debug-root");
        let build_id = "00db9c4d7f584f8f622578265ba9abd86723710f";
        let debug_file = debug_root
            .join(".build-id")
            .join("00")
            .join("db9c4d7f584f8f622578265ba9abd86723710f.debug");

        std::fs::create_dir_all(debug_file.parent().unwrap()).unwrap();
        std::fs::write(&debug_file, b"not-empty").unwrap();

        let found = lookup_local_debug_file(build_id, std::slice::from_ref(&debug_root));
        assert_eq!(found, Some(debug_file));

        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_missing_image_base_does_not_poison_symbol_cache() -> crate::Result<()> {
        let path = PathBuf::from("/tmp/libpending.so");
        let mut symbolizer = SymbolizerWrapper::new(0)?;
        symbolizer.local_debug_dirs = Box::default();
        symbolizer.set_modules(vec![SymModule {
            path: path.clone(),
            avma_range: 0x1000..0x2000,
            image_base: None,
            is_executable: true,
            is_python_runtime: false,
        }]);

        let mut results = Vec::new();
        symbolizer.symbolize_batch_into(&[0x1234], &mut results);

        assert_eq!(results.len(), 1);
        assert!(results[0].is_empty());
        assert!(!symbolizer.image_states.contains_key(&path));
        assert!(!symbolizer.resolved_symbols_by_address.contains_key(&0x1234));
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_set_modules_evicts_changed_image_state_atomically() -> crate::Result<()> {
        let keep = PathBuf::from("/tmp/libkeep.so");
        let removed = PathBuf::from("/tmp/libremoved.so");
        let added = PathBuf::from("/tmp/libadded.so");

        let mut symbolizer = SymbolizerWrapper::new(0)?;
        symbolizer.local_debug_dirs = Box::default();
        symbolizer.modules = vec![
            test_sym_module_with_range(keep.to_str().unwrap(), 0x1000..0x2000),
            test_sym_module_with_range(removed.to_str().unwrap(), 0x3000..0x4000),
        ];
        let keep_symbol = symbols_rc(vec![build_native_symbol(
            "cached".to_string(),
            SourceLocation::default(),
            &module_name_rc(&keep),
            0,
            false,
        )]);
        symbolizer.cache_insert(0x1234, &keep, keep_symbol);
        symbolizer.cache_insert(0x3456, &removed, symbols_rc(Vec::new()));
        let keep_state = symbolizer.image_states.get_mut(&keep).unwrap();
        keep_state.debug_redirect = Some((
            PathBuf::from("/usr/lib/debug/.build-id/aa/keep.debug"),
            PathBuf::from("/tmp/debug/keep.debug"),
        ));
        let removed_state = symbolizer.image_states.get_mut(&removed).unwrap();
        removed_state.debug_redirect = Some((
            PathBuf::from("/usr/lib/debug/.build-id/bb/removed.debug"),
            PathBuf::from("/tmp/debug/removed.debug"),
        ));

        symbolizer.set_modules(vec![
            test_sym_module_with_range(keep.to_str().unwrap(), 0x1000..0x2000),
            test_sym_module_with_range(added.to_str().unwrap(), 0x5000..0x6000),
        ]);

        assert!(symbolizer.resolved_symbols_by_address.contains_key(&0x1234));
        assert!(!symbolizer.resolved_symbols_by_address.contains_key(&0x3456));
        let keep_state = symbolizer.image_states.get(&keep).unwrap();
        assert!(keep_state.symbols.contains_key(&0x1234));
        assert!(!keep_state.symbol_map.is_attempted());
        assert!(!keep_state.mem_dynsym.is_attempted());
        assert!(keep_state.debug_redirect.is_some());
        assert!(!symbolizer.image_states.contains_key(&removed));
        assert!(!symbolizer.image_states.contains_key(&added));

        let mut results = Vec::new();
        symbolizer.symbolize_batch_with::<PanicBackend>(&[0x1234], &mut results);
        assert_eq!(results.len(), 1);
        assert!(symbolizer.resolved_symbols_by_address[&0x1234]
            .upgrade()
            .is_some());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_explicit_stale_path_evicts_entire_image_state() -> crate::Result<()> {
        let keep = PathBuf::from("/tmp/libkeep.so");
        let stale = PathBuf::from("/tmp/libstale.so");
        let mut symbolizer = SymbolizerWrapper::new(0)?;
        symbolizer.local_debug_dirs = Box::default();
        symbolizer.set_modules(vec![
            test_sym_module_with_range(keep.to_str().unwrap(), 0x1000..0x2000),
            test_sym_module_with_range(stale.to_str().unwrap(), 0x3000..0x4000),
        ]);
        symbolizer.cache_insert(0x1234, &keep, symbols_rc(Vec::new()));
        symbolizer.cache_insert(0x3456, &stale, symbols_rc(Vec::new()));
        let stale_state = symbolizer.image_states.get_mut(&stale).unwrap();
        stale_state.debug_redirect = Some((
            PathBuf::from("/usr/lib/debug/.build-id/aa/stale.debug"),
            PathBuf::from("/tmp/debug/stale.debug"),
        ));

        symbolizer.invalidate_paths(std::iter::once(stale.as_path()));

        assert!(symbolizer.image_states.contains_key(&keep));
        assert!(!symbolizer.image_states.contains_key(&stale));
        assert!(symbolizer.resolved_symbols_by_address.contains_key(&0x1234));
        assert!(!symbolizer.resolved_symbols_by_address.contains_key(&0x3456));
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_update_modules_for_path_evicts_only_that_image_state() -> crate::Result<()> {
        let keep = PathBuf::from("/tmp/libkeep.so");
        let changed = PathBuf::from("/tmp/libchanged.so");
        let mut symbolizer = SymbolizerWrapper::new(0)?;
        symbolizer.local_debug_dirs = Box::default();
        symbolizer.set_modules(vec![
            test_sym_module_with_range(keep.to_str().unwrap(), 0x1000..0x2000),
            test_sym_module_with_range(changed.to_str().unwrap(), 0x3000..0x4000),
        ]);
        symbolizer.cache_insert(0x1234, &keep, symbols_rc(Vec::new()));
        symbolizer.cache_insert(0x3456, &changed, symbols_rc(Vec::new()));
        symbolizer.update_modules_for_path(
            &changed,
            vec![test_sym_module_with_range(
                changed.to_str().unwrap(),
                0x5000..0x6000,
            )]
            .into_boxed_slice(),
        );

        let keep_state = symbolizer.image_states.get(&keep).unwrap();
        assert!(keep_state.symbols.contains_key(&0x1234));
        assert!(!keep_state.symbol_map.is_attempted());
        assert!(!symbolizer.image_states.contains_key(&changed));
        assert_eq!(
            symbolizer.find_mapping(0x5555, true),
            Some(MappingId(
                symbolizer
                    .modules
                    .iter()
                    .position(|module| module.path == changed)
                    .unwrap()
            ))
        );
        Ok(())
    }

    #[test]
    fn set_modules_preserves_supplied_runtime_identity() -> crate::error::Result<()> {
        let mut symbolizer = SymbolizerWrapper::new(0)?;
        let mut runtime =
            test_sym_module_with_range("/tmp/arbitrarily-renamed-runtime", 0x1000..0x2000);
        runtime.is_python_runtime = true;
        let pythonish_name = test_sym_module_with_range("/tmp/libpython3.15.so", 0x3000..0x4000);

        symbolizer.set_modules(vec![runtime, pythonish_name]);

        let runtime_images: Vec<_> = symbolizer
            .modules
            .iter()
            .map(|module| module.is_python_runtime)
            .collect();
        assert_eq!(runtime_images, [true, false]);
        Ok(())
    }
}
