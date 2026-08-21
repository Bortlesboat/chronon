//! Native stack frame symbolization.
//!
//! This module provides address-to-symbol resolution for native stack frames.
//! It handles caching and batch symbolization.

mod disk_symbols;
#[cfg(target_os = "linux")]
mod linux_backend;
#[cfg(target_os = "linux")]
mod linux_gsym;
#[cfg(target_os = "linux")]
mod linux_gsym_cache;
#[cfg(target_os = "linux")]
mod linux_memory;
#[cfg(target_os = "macos")]
mod macos_backend;
mod model;

#[cfg(target_os = "linux")]
use crate::linux::MappingBacking;
#[cfg(target_os = "linux")]
use linux_backend::{build_symbol_manager_config, find_linux_debug_file, gnu_debuglink_file};
#[cfg(target_os = "linux")]
pub use linux_backend::{debug_directories_from_environment, debuginfod_cache_directory};
#[cfg(all(test, target_os = "linux"))]
use linux_backend::{find_linux_debug_file_for_build_id, recovery_header_avma};
#[cfg(target_os = "linux")]
use linux_gsym::GsymMap;
#[cfg(target_os = "linux")]
use linux_gsym_cache::PublishedBuilds;
#[cfg(target_os = "linux")]
pub use linux_gsym_cache::{
    GsymBuildOutcome, GsymBuildQueue, GsymBuildRequest, GsymCacheRequest, GsymCacheSession,
};
#[cfg(all(test, target_os = "linux"))]
use linux_memory::{elf_function_table, symbol_name_offset, MemSymEntry, SymEntry, SymbolNames};
#[cfg(target_os = "linux")]
use linux_memory::{ElfSymbolScope, MappedBuildId, MemSymTable};
#[cfg(all(test, target_os = "macos"))]
use macos_backend::SymbolEntry;
#[cfg(target_os = "macos")]
use macos_backend::{is_macos_system_library, DyldSharedCacheData, SymbolTable};
pub use model::SymModule;
use model::{
    build_module_address_index, find_mapping, stale_image_paths, MappingId, MappingLayout,
    ModuleAddressIndexEntry,
};

use crate::types::{NativeModuleBase, NativeSymbolPath};
use crate::{
    ModuleImageBase, NativeModule, NativeModuleRef, NativeSymbol, NativeSymbolFlags,
    NativeSymbolRef, NativeSymbolizationMode, SourceLocation,
};

#[cfg(target_os = "linux")]
use crate::linux::ModuleInfo as LinuxModuleInfo;
#[cfg(target_os = "macos")]
use crate::macos::ModuleInfo as MacOSModuleInfo;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use tokio::runtime::{Builder as TokioRuntimeBuilder, Runtime as TokioRuntime};
#[cfg(target_os = "macos")]
use wholesym::MultiArchDisambiguator;
#[cfg(target_os = "macos")]
use wholesym::SymbolManagerConfig;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use wholesym::{
    AddressInfo, FrameDebugInfo, LookupAddress, SourceFilePathHandle, SymbolManager,
    SymbolMap as WholeSymbolMap,
};

use rustc_hash::FxHashMap as HashMap;
#[cfg(target_os = "linux")]
use rustc_hash::FxHashSet as HashSet;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::cell::RefCell;
use std::collections::BTreeMap;
#[cfg(target_os = "linux")]
use std::collections::VecDeque;
use std::ops::Deref;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
#[cfg(target_os = "linux")]
use std::sync::Arc;
use std::time::Instant;

#[cfg(target_os = "linux")]
const GSYM_CACHE_RECHECK_BATCHES: u16 = 4096;

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn with_path_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_owned();
    value.push(suffix);
    PathBuf::from(value)
}

#[derive(Clone, Debug, Default)]
pub struct SymbolsRc(SymbolsStorage);

#[derive(Clone, Debug, Default)]
enum SymbolsStorage {
    #[default]
    Empty,
    One(NativeSymbolRef),
    Many(Rc<[NativeSymbolRef]>),
}

impl Deref for SymbolsRc {
    type Target = [NativeSymbolRef];

    fn deref(&self) -> &Self::Target {
        match &self.0 {
            SymbolsStorage::Empty => &[],
            SymbolsStorage::One(symbol) => std::slice::from_ref(symbol),
            SymbolsStorage::Many(symbols) => symbols,
        }
    }
}

impl SymbolsRc {
    #[cfg(test)]
    fn ptr_eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (SymbolsStorage::Empty, SymbolsStorage::Empty) => true,
            (SymbolsStorage::One(a), SymbolsStorage::One(b)) => Rc::ptr_eq(a, b),
            (SymbolsStorage::Many(a), SymbolsStorage::Many(b)) => Rc::ptr_eq(a, b),
            _ => false,
        }
    }
}

impl From<Vec<NativeSymbol>> for SymbolsRc {
    fn from(symbols: Vec<NativeSymbol>) -> Self {
        let mut symbols = symbols;
        match symbols.len() {
            0 => Self::default(),
            1 => Self(SymbolsStorage::One(Rc::new(
                symbols.pop().expect("length checked"),
            ))),
            _ => Self(SymbolsStorage::Many(
                symbols.into_iter().map(Rc::new).collect(),
            )),
        }
    }
}

impl From<NativeSymbol> for SymbolsRc {
    fn from(symbol: NativeSymbol) -> Self {
        Self(SymbolsStorage::One(Rc::new(symbol)))
    }
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct SymbolsBuilder(smallvec::SmallVec<[NativeSymbolRef; 4]>);

#[cfg(target_os = "linux")]
impl SymbolsBuilder {
    fn push(&mut self, symbol: NativeSymbol) {
        self.0.push(Rc::new(symbol));
    }

    fn finish(mut self) -> SymbolsRc {
        match self.0.len() {
            0 => SymbolsRc::default(),
            1 => SymbolsRc(SymbolsStorage::One(self.0.pop().expect("length checked"))),
            _ => SymbolsRc(SymbolsStorage::Many(Rc::from(self.0.as_slice()))),
        }
    }
}

#[derive(Default)]
struct ResolvedSymbolCache {
    single: HashMap<u64, NativeSymbolRef>,
    non_single: HashMap<u64, Option<Rc<[NativeSymbolRef]>>>,
}

impl ResolvedSymbolCache {
    fn clear(&mut self) {
        self.single.clear();
        self.non_single.clear();
    }

    fn insert(&mut self, address: u64, symbols: SymbolsRc) {
        debug_assert!(
            !self.contains(address),
            "cache insertion must follow a miss"
        );
        match symbols.0 {
            SymbolsStorage::One(symbol) => {
                self.single.insert(address, symbol);
            }
            SymbolsStorage::Empty => {
                self.non_single.insert(address, None);
            }
            SymbolsStorage::Many(symbols) => {
                self.non_single.insert(address, Some(symbols));
            }
        }
    }

    fn get(&self, address: u64) -> Option<SymbolsRc> {
        self.single
            .get(&address)
            .map(|symbol| SymbolsRc(SymbolsStorage::One(Rc::clone(symbol))))
            .or_else(|| {
                self.non_single.get(&address).map(|symbols| match symbols {
                    Some(symbols) => SymbolsRc(SymbolsStorage::Many(Rc::clone(symbols))),
                    None => SymbolsRc(SymbolsStorage::Empty),
                })
            })
    }

    fn remove(&mut self, address: u64) {
        self.single.remove(&address);
        self.non_single.remove(&address);
    }

    fn contains(&self, address: u64) -> bool {
        self.single.contains_key(&address) || self.non_single.contains_key(&address)
    }
}

#[cfg(test)]
#[path = "symbols_tests.rs"]
mod tests;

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

#[cfg(target_os = "macos")]
fn build_symbol_manager_config(_debug_dirs: &[PathBuf]) -> SymbolManagerConfig {
    SymbolManagerConfig::new().use_spotlight(true)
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
    maps: HashMap<ImageKey, Weak<WholeSymbolMap>>,
    #[cfg(target_os = "linux")]
    gsym_maps: HashMap<ImageKey, Weak<GsymMap>>,
    #[cfg(target_os = "linux")]
    gsym_build_id_maps: HashMap<Arc<gsym_cache::BuildId>, Weak<GsymMap>>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn take_cached_map<K, Q, T>(maps: &mut HashMap<K, Weak<T>>, key: &Q) -> Option<Rc<T>>
where
    K: std::borrow::Borrow<Q> + Eq + std::hash::Hash,
    Q: Eq + std::hash::Hash + ?Sized,
{
    let map = maps.get(key)?.upgrade();
    if map.is_none() {
        maps.remove(key);
    }
    map
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn store_cached_map<K: Eq + std::hash::Hash, T>(
    maps: &mut HashMap<K, Weak<T>>,
    key: K,
    map: &Rc<T>,
) {
    if maps.len() == maps.capacity() {
        maps.retain(|_, weak| weak.strong_count() != 0);
    }
    maps.insert(key, Rc::downgrade(map));
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl SharedSymbolMapCache {
    #[cfg(test)]
    fn live_map_count(&self) -> usize {
        let wholesym = self
            .maps
            .values()
            .filter(|weak| weak.strong_count() > 0)
            .count();
        #[cfg(target_os = "linux")]
        let gsym = self
            .gsym_maps
            .values()
            .filter(|weak| weak.strong_count() > 0)
            .count()
            + self
                .gsym_build_id_maps
                .values()
                .filter(|weak| weak.strong_count() > 0)
                .count();
        #[cfg(not(target_os = "linux"))]
        let gsym = 0;
        wholesym + gsym
    }

    fn take_cached(&mut self, key: &ImageKey) -> Option<Rc<WholeSymbolMap>> {
        take_cached_map(&mut self.maps, key)
    }

    fn store(&mut self, key: ImageKey, map: &Rc<WholeSymbolMap>) {
        store_cached_map(&mut self.maps, key, map);
    }
}

#[cfg(target_os = "linux")]
fn take_usable_gsym_map<K, Q>(maps: &mut HashMap<K, Weak<GsymMap>>, key: &Q) -> Option<Rc<GsymMap>>
where
    K: std::borrow::Borrow<Q> + Eq + std::hash::Hash,
    Q: Eq + std::hash::Hash + ?Sized,
{
    let map = take_cached_map(maps, key)?;
    if map.is_usable() {
        Some(map)
    } else {
        maps.remove(key);
        None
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

    #[cfg(test)]
    fn live_map_count(&self) -> usize {
        self.0.borrow().live_map_count()
    }

    fn take_cached(&self, key: &ImageKey) -> Option<Rc<WholeSymbolMap>> {
        self.0.borrow_mut().take_cached(key)
    }

    fn store(&self, key: ImageKey, map: &Rc<WholeSymbolMap>) {
        self.0.borrow_mut().store(key, map);
    }

    #[cfg(target_os = "linux")]
    fn take_cached_gsym(&self, key: &ImageKey) -> Option<Rc<GsymMap>> {
        take_usable_gsym_map(&mut self.0.borrow_mut().gsym_maps, key)
    }

    #[cfg(target_os = "linux")]
    fn store_gsym(&self, key: ImageKey, map: &Rc<GsymMap>) {
        store_cached_map(&mut self.0.borrow_mut().gsym_maps, key, map);
    }

    #[cfg(target_os = "linux")]
    fn take_cached_gsym_by_build_id(&self, build_id: &gsym_cache::BuildId) -> Option<Rc<GsymMap>> {
        take_usable_gsym_map(&mut self.0.borrow_mut().gsym_build_id_maps, build_id)
    }

    #[cfg(target_os = "linux")]
    fn store_gsym_by_build_id(&self, build_id: Arc<gsym_cache::BuildId>, map: &Rc<GsymMap>) {
        store_cached_map(&mut self.0.borrow_mut().gsym_build_id_maps, build_id, map);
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

    module_metadata: Box<[ModuleMetadata]>,

    #[cfg(target_os = "linux")]
    ambiguous_images: HashSet<PathBuf>,

    image_states: HashMap<PathBuf, ImageState>,
    resolved_symbols: ResolvedSymbolCache,

    /// Whether to include inlined frames
    include_inlines: bool,

    symbolization_mode: NativeSymbolizationMode,

    /// Roots searched for Linux GSYM sidecars and `.build-id` debug files.
    #[cfg(target_os = "linux")]
    local_debug_dirs: Box<[PathBuf]>,

    #[cfg(target_os = "linux")]
    gsym_scratch: gsym::LookupScratch,

    #[cfg(target_os = "linux")]
    gsym_cache: Option<GsymCacheSession>,

    #[cfg(target_os = "linux")]
    gsym_cache_generation: u64,
    #[cfg(target_os = "linux")]
    gsym_cache_recheck_batches: u16,
    #[cfg(target_os = "linux")]
    pending_gsym_builds: VecDeque<GsymBuildRequest>,
    #[cfg(target_os = "linux")]
    gsym_build_retry_at: Option<Instant>,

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

#[cfg(target_os = "linux")]
#[derive(Default)]
enum AttemptState {
    #[default]
    Pending,
    Complete,
}

#[cfg(target_os = "linux")]
enum LinuxDebugFile {
    BuildId(PathBuf),
    DebugLink,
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
    fn is_failed(&self) -> bool {
        matches!(self, Self::Failed)
    }

    #[cfg(target_os = "linux")]
    fn store(&mut self, value: T) {
        *self = Self::Loaded(value);
    }

    #[cfg(target_os = "linux")]
    fn store_failure(&mut self) {
        *self = Self::Failed;
    }

    #[cfg(target_os = "linux")]
    fn store_option(&mut self, value: Option<T>) {
        match value {
            Some(value) => self.store(value),
            None => self.store_failure(),
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Default)]
struct SourcePathCache(HashMap<SourceFilePathHandle, Rc<NativeSymbolPath>>);

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl SourcePathCache {
    fn intern(
        &mut self,
        handle: SourceFilePathHandle,
        symbol_map: &WholeSymbolMap,
    ) -> Rc<NativeSymbolPath> {
        Rc::clone(self.0.entry(handle).or_insert_with(|| {
            let path = symbol_map.resolve_source_file_path(handle);
            NativeSymbolPath::shared(Rc::<str>::from(path.display_path().as_ref()))
        }))
    }
}

#[derive(Default)]
struct ImageState {
    cached_addresses: Vec<u64>,
    #[cfg(target_os = "linux")]
    gsym_map: LoadState<Rc<GsymMap>>,
    #[cfg(target_os = "linux")]
    gsym_build_id: Option<Arc<gsym_cache::BuildId>>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    source_paths: SourcePathCache,
    /// `Rc` so the loaded map can also live in a [`SharedSymbolMaps`] and be
    /// reused by other processes mapping the same image.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    symbol_map: LoadState<Rc<WholeSymbolMap>>,
    #[cfg(target_os = "linux")]
    function_symbols: LoadState<MemSymTable>,
    #[cfg(target_os = "linux")]
    mapped_build_id: LoadState<MappedBuildId>,
    #[cfg(target_os = "linux")]
    memory_symbol_map: AttemptState,
    #[cfg(target_os = "linux")]
    debug_file: LoadState<LinuxDebugFile>,
    #[cfg(target_os = "macos")]
    symbol_table: Option<SymbolTable>,
}

struct ModuleMetadata {
    path: Rc<Path>,
    module: NativeModuleRef,
}

struct ModulePathMetadata {
    path: Rc<Path>,
    name: Rc<NativeSymbolPath>,
    identity: Rc<str>,
}

fn module_identity(path: &Path) -> Rc<str> {
    let Some(path) = path.to_str() else {
        use std::fmt::Write;

        let basename = path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy();
        let path_bytes = path.as_os_str().as_encoded_bytes();
        let mut identity = String::with_capacity(2 + basename.len() + path_bytes.len() * 2);
        identity.push('\0');
        identity.push_str(&basename);
        identity.push('\0');
        for byte in path_bytes {
            write!(identity, "{byte:02x}").expect("writing to String cannot fail");
        }
        return identity.into();
    };
    path.into()
}

fn build_module_metadata(modules: &[SymModule]) -> Box<[ModuleMetadata]> {
    let mut paths: HashMap<&Path, ModulePathMetadata> = HashMap::default();
    let mut locations: HashMap<(&Path, NativeModuleBase), NativeModuleRef> = HashMap::default();
    modules
        .iter()
        .map(|module| {
            let path = paths
                .entry(module.path.as_path())
                .or_insert_with(|| ModulePathMetadata {
                    path: Rc::from(module.path.as_path()),
                    name: NativeSymbolPath::shared(crate::path_to_name(&module.path)),
                    identity: module_identity(&module.path),
                });
            let base = module
                .image_base
                .map_or(NativeModuleBase::Mapping(module.avma_range.start), |base| {
                    NativeModuleBase::Image(base.avma)
                });
            let location = Rc::clone(
                locations
                    .entry((module.path.as_path(), base))
                    .or_insert_with(|| {
                        Rc::new(NativeModule::new(
                            Rc::clone(&path.name),
                            Rc::clone(&path.identity),
                            base,
                        ))
                    }),
            );
            ModuleMetadata {
                path: Rc::clone(&path.path),
                module: location,
            }
        })
        .collect()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn build_native_symbol(
    name: impl Into<Rc<str>>,
    source: SourceLocation<Rc<NativeSymbolPath>>,
    module: &Rc<NativeSymbolPath>,
    offset: u64,
    is_python_runtime: bool,
) -> NativeSymbol {
    let name = name.into();
    let is_eval_frame = is_python_runtime && is_eval_frame(&name);
    NativeSymbol::with_shared_paths(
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
    source_paths: &mut SourcePathCache,
    image: &ResolvedImage,
    include_inlines: bool,
) -> Vec<NativeSymbol> {
    let symbol_name = addr_info.symbol.name;
    let mut fallback_name: Option<Rc<str>> = None;

    let frames = addr_info.frames.unwrap_or_default();
    let frame_capacity = if include_inlines {
        frames.len().max(1)
    } else {
        1
    };
    let mut symbols = Vec::with_capacity(frame_capacity);
    let mut push_frame_symbol = |frame: FrameDebugInfo| {
        let file = frame
            .file_path
            .map(|path| source_paths.intern(path, symbol_map));
        let source = SourceLocation {
            file,
            line: frame.line_number,
            column: frame.column_number,
            function_start_line: frame.function_start_line,
            function_start_column: frame.function_start_column,
        };
        let symbol = match frame.function {
            Some(function) => build_native_symbol(
                symbol_map.resolve_function_name(function),
                source,
                &image.module_name,
                image.module_offset,
                image.is_python_runtime,
            ),
            None => {
                let name = fallback_name.get_or_insert_with(|| {
                    symbol_map.resolve_symbol_name(symbol_name).as_ref().into()
                });
                build_native_symbol(
                    Rc::clone(name),
                    source,
                    &image.module_name,
                    image.module_offset,
                    image.is_python_runtime,
                )
            }
        };
        symbols.push(symbol);
    };

    let mut frames = frames.into_iter();
    match frames.next() {
        None => push_frame_symbol(FrameDebugInfo::default()),
        Some(first) => {
            push_frame_symbol(first);
            if include_inlines {
                for frame in frames {
                    push_frame_symbol(frame);
                }
            }
        }
    }
    symbols
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct ResolvedImage {
    path: Rc<Path>,
    #[cfg(target_os = "linux")]
    image_base: ModuleImageBase,
    #[cfg(target_os = "linux")]
    svma: u64,
    #[cfg(target_os = "linux")]
    backing: MappingBacking,
    module_offset: u64,
    module_name: Rc<NativeSymbolPath>,
    is_python_runtime: bool,
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
enum LinuxExecutableImage {
    Linked {
        representative_base: Option<ModuleImageBase>,
    },
    Deleted {
        image_base: ModuleImageBase,
    },
    UnresolvedDeleted,
    /// For example, a deleted image and its replacement share a pathname, or
    /// two deleted images with different load bases share that pathname.
    Ambiguous,
}

#[cfg(target_os = "linux")]
fn linux_executable_images(modules: &[SymModule]) -> BTreeMap<PathBuf, LinuxExecutableImage> {
    let mut images = BTreeMap::new();
    for module in modules.iter().filter(|module| module.is_executable) {
        let current = match (module.backing, module.image_base) {
            (MappingBacking::Linked, representative_base) => LinuxExecutableImage::Linked {
                representative_base,
            },
            (MappingBacking::Deleted, Some(image_base)) => {
                LinuxExecutableImage::Deleted { image_base }
            }
            (MappingBacking::Deleted, None) => LinuxExecutableImage::UnresolvedDeleted,
        };
        match images.get_mut(module.path.as_path()) {
            Some(image) => {
                *image = match (*image, current) {
                    (LinuxExecutableImage::Ambiguous, _) | (_, LinuxExecutableImage::Ambiguous) => {
                        LinuxExecutableImage::Ambiguous
                    }
                    (
                        LinuxExecutableImage::Linked {
                            representative_base: previous_base,
                        },
                        LinuxExecutableImage::Linked {
                            representative_base: current_base,
                        },
                    ) => LinuxExecutableImage::Linked {
                        representative_base: previous_base.or(current_base),
                    },
                    (
                        LinuxExecutableImage::Deleted {
                            image_base: previous_base,
                        },
                        LinuxExecutableImage::Deleted {
                            image_base: current_base,
                        },
                    ) if previous_base == current_base => LinuxExecutableImage::Deleted {
                        image_base: previous_base,
                    },
                    (
                        LinuxExecutableImage::UnresolvedDeleted,
                        LinuxExecutableImage::UnresolvedDeleted,
                    ) => LinuxExecutableImage::UnresolvedDeleted,
                    _ => LinuxExecutableImage::Ambiguous,
                };
            }
            None => {
                images.insert(module.path.clone(), current);
            }
        }
    }
    images
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
trait SymbolizationBackend {
    const EXECUTABLE_ONLY: bool;
    const CACHE_MISSING_IMAGE_BASE: bool;

    fn resolve(symbolizer: &mut SymbolizerWrapper, image: &ResolvedImage) -> SymbolsRc;
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct PlatformBackend;

impl SymbolizerWrapper {
    /// Create a new symbolizer for the given process.
    #[cfg(target_os = "linux")]
    pub fn new(pid: u32) -> crate::Result<Self> {
        let config = crate::NativeConfig::default();
        Self::with_process_config(
            chronon_process::LinuxProcess::without_liveness_check(pid as i32),
            config.symbolization_mode,
        )
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn with_process_config(
        process: chronon_process::LinuxProcess,
        symbolization_mode: NativeSymbolizationMode,
    ) -> crate::Result<Self> {
        let runtime = TokioRuntimeBuilder::new_current_thread()
            .enable_all()
            .build()?;
        let local_debug_dirs = debug_directories_from_environment();
        let symbol_manager =
            SymbolManager::with_config(build_symbol_manager_config(&local_debug_dirs));
        let local_debug_dirs = local_debug_dirs.into_boxed_slice();
        let gsym_cache = (symbolization_mode == NativeSymbolizationMode::Full)
            .then(GsymCacheSession::installed)
            .flatten();
        let gsym_cache_generation = gsym_cache.as_ref().map_or(0, GsymCacheSession::generation);

        Ok(Self {
            modules: Vec::new(),
            module_address_index: Box::default(),
            module_metadata: Box::default(),
            ambiguous_images: HashSet::default(),
            image_states: HashMap::default(),
            resolved_symbols: ResolvedSymbolCache::default(),
            include_inlines: true,
            symbolization_mode,
            local_debug_dirs,
            gsym_scratch: gsym::LookupScratch::default(),
            gsym_cache,
            gsym_cache_generation,
            gsym_cache_recheck_batches: GSYM_CACHE_RECHECK_BATCHES,
            pending_gsym_builds: VecDeque::new(),
            gsym_build_retry_at: None,
            symbol_manager,
            runtime,
            process,
            shared_symbol_maps: None,
        })
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn new_with_config(
        pid: u32,
        symbolization_mode: NativeSymbolizationMode,
    ) -> crate::Result<Self> {
        Self::with_process_config(
            chronon_process::LinuxProcess::without_liveness_check(pid as i32),
            symbolization_mode,
        )
    }

    /// Create a new symbolizer for the given process.
    #[cfg(target_os = "macos")]
    pub fn new(_pid: u32) -> crate::Result<Self> {
        let config = crate::NativeConfig::default();
        Self::new_with_config(_pid, config.symbolization_mode)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn new_with_config(
        _pid: u32,
        symbolization_mode: NativeSymbolizationMode,
    ) -> crate::Result<Self> {
        let runtime = TokioRuntimeBuilder::new_current_thread()
            .enable_all()
            .build()?;
        let symbol_manager = SymbolManager::with_config(build_symbol_manager_config(&[]));

        Ok(Self {
            modules: Vec::new(),
            module_address_index: Box::default(),
            module_metadata: Box::default(),
            image_states: HashMap::default(),
            resolved_symbols: ResolvedSymbolCache::default(),
            include_inlines: true,
            symbolization_mode,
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

    /// Sets the GSYM cache used for lookup and background build requests.
    #[cfg(target_os = "linux")]
    pub fn set_gsym_cache_session(&mut self, session: GsymCacheSession) {
        let failed = self
            .image_states
            .iter()
            .filter(|(_, state)| state.gsym_map.is_failed())
            .map(|(path, _)| path.clone())
            .collect::<Vec<_>>();
        for path in &failed {
            self.retry_gsym_for_path(path);
        }
        self.pending_gsym_builds.clear();
        self.gsym_build_retry_at = None;
        self.gsym_cache_generation = session.generation();
        self.gsym_cache_recheck_batches = GSYM_CACHE_RECHECK_BATCHES;
        self.gsym_cache = Some(session);
    }

    /// Enable or disable inline frame expansion
    pub(crate) fn set_include_inlines(&mut self, include: bool) {
        if self.include_inlines == include {
            return;
        }
        self.include_inlines = include;
        self.resolved_symbols.clear();
        for state in self.image_states.values_mut() {
            state.cached_addresses.clear();
        }
    }

    fn image_state_mut(&mut self, path: &Path) -> &mut ImageState {
        if self.image_states.contains_key(path) {
            return self.image_states.get_mut(path).expect("entry exists");
        }
        self.image_states.entry(path.to_path_buf()).or_default()
    }

    fn cache_insert(&mut self, addr: u64, path: &Path, value: SymbolsRc) {
        self.image_state_mut(path).cached_addresses.push(addr);
        self.resolved_symbols.insert(addr, value);
    }

    fn cached_symbols_by_address(&self, addr: u64) -> Option<SymbolsRc> {
        self.resolved_symbols.get(addr)
    }

    #[cfg(all(test, target_os = "linux"))]
    fn contains_cached_address(&self, addr: u64) -> bool {
        self.resolved_symbols.contains(addr)
    }

    fn evict_path_state(&mut self, path: &Path) {
        if let Some(state) = self.image_states.remove(path) {
            for address in &state.cached_addresses {
                self.resolved_symbols.remove(*address);
            }
        }
    }

    fn evict_path_states<'a>(&mut self, paths: impl IntoIterator<Item = &'a Path>) {
        for path in paths {
            self.evict_path_state(path);
        }
    }

    #[cfg(target_os = "linux")]
    fn retry_gsym_for_path(&mut self, path: &Path) {
        let Some(state) = self.image_states.get_mut(path) else {
            return;
        };
        for address in state.cached_addresses.drain(..) {
            self.resolved_symbols.remove(address);
        }
        state.gsym_map = LoadState::Unloaded;
        state.gsym_build_id = None;
    }

    #[cfg(target_os = "linux")]
    fn refresh_published_gsym(&mut self) {
        let Some(session) = self.gsym_cache.as_ref() else {
            return;
        };
        if !session.builds_enabled() {
            return;
        }
        let generation = session.generation();
        let published = if generation != self.gsym_cache_generation {
            let published = session.published_after(self.gsym_cache_generation);
            self.gsym_cache_generation = generation;
            self.gsym_cache_recheck_batches = GSYM_CACHE_RECHECK_BATCHES;
            published
        } else if self.gsym_cache_recheck_batches == 0 {
            self.gsym_cache_recheck_batches = GSYM_CACHE_RECHECK_BATCHES;
            PublishedBuilds::RecheckCache
        } else {
            self.gsym_cache_recheck_batches -= 1;
            return;
        };
        let ready_build_ids: HashSet<_> = match published {
            PublishedBuilds::Incremental(published) => published,
            PublishedBuilds::RecheckCache => {
                let mut build_ids: HashSet<_> = self
                    .image_states
                    .values()
                    .filter(|state| state.gsym_map.is_failed())
                    .filter_map(|state| state.gsym_build_id.clone())
                    .collect();
                build_ids
                    .retain(|build_id| session.cache().lookup(build_id).ok().flatten().is_some());
                build_ids
            }
        };
        let ready = self
            .image_states
            .iter()
            .filter(|(_, state)| state.gsym_map.is_failed())
            .filter_map(|(path, state)| {
                let build_id = state.gsym_build_id.as_ref()?;
                ready_build_ids.contains(build_id).then(|| path.clone())
            })
            .collect::<Vec<_>>();
        for path in &ready {
            self.retry_gsym_for_path(path);
        }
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
        self.rebuild_module_index();
    }

    fn symbol_map_attempted(&self, path: &Path) -> bool {
        self.image_states
            .get(path)
            .is_some_and(|state| state.symbol_map.is_attempted())
    }

    #[cfg(target_os = "macos")]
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
        #[cfg(target_os = "linux")]
        let images = linux_executable_images(&self.modules);
        #[cfg(target_os = "macos")]
        let images = self.executable_images();
        let started_at = Instant::now();
        let image_count = images.len();

        #[cfg(target_os = "linux")]
        for (path, image) in images {
            let (image_base, backing) = match image {
                LinuxExecutableImage::Linked {
                    representative_base,
                } => (representative_base, MappingBacking::Linked),
                LinuxExecutableImage::Deleted { image_base } => {
                    (Some(image_base), MappingBacking::Deleted)
                }
                LinuxExecutableImage::UnresolvedDeleted | LinuxExecutableImage::Ambiguous => {
                    continue;
                }
            };
            if let Some(scope) = ElfSymbolScope::for_direct_mode(self.symbolization_mode) {
                if let Some(image_base) = image_base {
                    self.ensure_function_symbols_loaded(&path, image_base, scope, backing);
                }
            } else if !self.ensure_gsym_map_loaded(&path, image_base, backing) {
                if let Some(image_base) = image_base {
                    self.ensure_memory_symbol_map(&path, image_base, backing);
                    if self
                        .image_states
                        .get(&path)
                        .is_none_or(|state| state.symbol_map.get().is_none())
                    {
                        self.ensure_function_symbols_loaded(
                            &path,
                            image_base,
                            ElfSymbolScope::All,
                            backing,
                        );
                    }
                } else if backing == MappingBacking::Linked {
                    self.ensure_symbol_map_loaded(&path);
                }
            }
        }
        #[cfg(target_os = "linux")]
        self.request_pending_gsym_builds();

        #[cfg(target_os = "macos")]
        for (path, _) in images {
            if self.symbolization_mode == NativeSymbolizationMode::Full
                && !is_macos_system_library(&path)
            {
                self.ensure_symbol_map_loaded(&path);
            } else {
                self.ensure_symbol_table_loaded(&path);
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
        self.rebuild_module_index();
    }

    fn rebuild_module_index(&mut self) {
        self.module_address_index = build_module_address_index(&self.modules);
        self.module_metadata = build_module_metadata(&self.modules);
        #[cfg(target_os = "linux")]
        {
            self.ambiguous_images = linux_executable_images(&self.modules)
                .into_iter()
                .filter_map(|(path, image)| {
                    matches!(image, LinuxExecutableImage::Ambiguous).then_some(path)
                })
                .collect();
        }
    }

    fn find_mapping(&self, addr: u64, executable_only: bool) -> Option<MappingId> {
        find_mapping(
            &self.modules,
            &self.module_address_index,
            addr,
            executable_only,
        )
    }

    pub(crate) fn module_for_address(&self, addr: u64) -> Option<NativeModuleRef> {
        let mapping = self.find_mapping(addr, true)?;
        let metadata = &self.module_metadata[mapping.0];
        #[cfg(target_os = "linux")]
        if self.ambiguous_images.contains(metadata.path.as_ref()) {
            return None;
        }
        Some(Rc::clone(&metadata.module))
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
        #[cfg(target_os = "linux")]
        self.refresh_published_gsym();

        results.reserve(addrs.len());
        for &addr in addrs {
            if let Some(cached) = self.cached_symbols_by_address(addr) {
                results.push(cached);
                continue;
            }

            let Some(mapping) = self.find_mapping(addr, B::EXECUTABLE_ONLY) else {
                results.push(SymbolsRc::default());
                continue;
            };
            let metadata = &self.module_metadata[mapping.0];
            let path = Rc::clone(&metadata.path);
            let module = &self.modules[mapping.0];
            #[cfg(target_os = "linux")]
            if self.ambiguous_images.contains(path.as_ref()) {
                results.push(SymbolsRc::default());
                continue;
            }
            let is_python_runtime = module.is_python_runtime;
            let Some(image_base) = module.image_base else {
                let symbols = SymbolsRc::default();
                if B::CACHE_MISSING_IMAGE_BASE {
                    self.cache_insert(addr, &path, symbols.clone());
                }
                results.push(symbols);
                continue;
            };

            let Some(module_offset) = image_base.relative_address(addr) else {
                results.push(SymbolsRc::default());
                continue;
            };
            #[cfg(target_os = "linux")]
            let Some(svma) = image_base.svma_for_avma(addr) else {
                results.push(SymbolsRc::default());
                continue;
            };

            let image = ResolvedImage {
                path,
                #[cfg(target_os = "linux")]
                image_base,
                #[cfg(target_os = "linux")]
                svma,
                #[cfg(target_os = "linux")]
                backing: module.backing,
                module_offset,
                module_name: Rc::clone(metadata.module.symbol_path()),
                is_python_runtime,
            };
            let symbols_rc = B::resolve(self, &image);
            self.cache_insert(addr, &image.path, symbols_rc.clone());
            results.push(symbols_rc);
        }
        #[cfg(target_os = "linux")]
        self.request_pending_gsym_builds();
    }
}
