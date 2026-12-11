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
mod linux_gsym_client;
#[cfg(target_os = "linux")]
mod linux_memory;
#[cfg(target_os = "macos")]
mod macos_backend;
mod model;

#[cfg(target_os = "linux")]
use crate::linux::MappingBacking;
#[cfg(target_os = "linux")]
use linux_backend::{
    build_symbol_manager_config, find_linux_debug_file, gnu_debuglink_file,
    paths_refer_to_same_file,
};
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
#[cfg(target_os = "linux")]
use linux_gsym_client::GsymClient;
#[cfg(all(test, target_os = "linux"))]
use linux_memory::{elf_function_table, symbol_name_offset, MemSymEntry, SymEntry, SymbolNames};
#[cfg(target_os = "linux")]
use linux_memory::{ElfSymbolScope, MappedBuildId, MemSymTable};
#[cfg(all(test, target_os = "macos"))]
use macos_backend::SymbolEntry;
#[cfg(target_os = "macos")]
use macos_backend::{DyldSharedCacheData, SymbolTable};
#[cfg(target_os = "linux")]
use model::CapturedBuildId;
pub use model::SymModule;
use model::{stale_image_paths, MappingId, MappingLayout, OverlapIndex};

use crate::{
    ModuleImageBase, NativeModule, NativeModuleRef, NativeSymbol, NativeSymbolRef,
    NativeSymbolizationMode, SourceLocation,
};
#[cfg(target_os = "linux")]
use chronon_process::ProcessMemory;
use chronon_process::{NativeModuleBase, NativeSymbolPath};

#[cfg(target_os = "linux")]
use crate::linux::ModuleInfo as LinuxModuleInfo;
#[cfg(target_os = "macos")]
use crate::macos::ModuleInfo as MacOSModuleInfo;
use tokio::runtime::{Builder as TokioRuntimeBuilder, Runtime as TokioRuntime};
#[cfg(target_os = "macos")]
use wholesym::MultiArchDisambiguator;
#[cfg(target_os = "macos")]
use wholesym::SymbolManagerConfig;
use wholesym::{
    AddressInfo, FrameDebugInfo, LookupAddress, SourceFilePathHandle, SymbolManager,
    SymbolMap as WholeSymbolMap,
};

use rustc_hash::FxHashMap as HashMap;
#[cfg(target_os = "linux")]
use rustc_hash::FxHashSet as HashSet;
#[cfg(target_os = "linux")]
use std::cell::OnceCell;
use std::cell::RefCell;
#[cfg(target_os = "linux")]
use std::collections::BTreeMap;
use std::ops::Deref;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
#[cfg(target_os = "linux")]
use std::sync::Arc;

/// Exact module metadata prepared for repeated direct symbol lookup.
pub struct ExactSymModule {
    module: SymModule,
    name: Rc<NativeSymbolPath>,
    identity: ExactSymModuleIdentity,
}
#[cfg(target_os = "linux")]
#[derive(Clone)]
#[doc(hidden)]
/// Transfer-safe symbol metadata for one GDB JIT registration.
pub struct JitSymbol {
    /// Half-open target address range owned by the function.
    pub(crate) range: Range<u64>,
    /// Demangled function name, or an unnamed executable range.
    pub(crate) name: Option<Arc<str>>,
    /// Synthetic module name derived from the registration identity.
    pub(crate) module: Arc<str>,
}

/// Image source for direct module symbolization.
#[derive(Clone, Copy, Debug)]
pub enum DirectImageSource<'a> {
    /// An exact retained image selected and validated by the caller.
    ExactPath(&'a Path),
    /// Read the image identity and symbol table from the profiled process.
    #[cfg(target_os = "linux")]
    ProcessMemory,
}

/// Caller-defined identity for one immutable symbolization image.
///
/// An identity must not be reused for different image contents while any
/// [`ExactSymModule`] carrying it can be passed to a symbolizer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExactSymModuleIdentity(u64);

impl ExactSymModuleIdentity {
    /// Wrap a caller-owned identity that follows the type's uniqueness contract.
    #[must_use]
    pub const fn new(identity: u64) -> Self {
        Self(identity)
    }
}

impl ExactSymModule {
    /// Prepare one module for direct address lookup.
    #[must_use]
    pub fn new(module: SymModule, identity: ExactSymModuleIdentity) -> Self {
        let name = NativeSymbolPath::shared(crate::path_to_name(&module.path));
        Self {
            module,
            name,
            identity,
        }
    }
}

fn with_path_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_owned();
    value.push(suffix);
    PathBuf::from(value)
}

#[derive(Clone, Debug, Default)]
/// A shared symbol result. More than one entry represents an inline frame chain.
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
    pub(crate) fn emit_symbols(self, mut emit: impl FnMut(NativeSymbolRef)) {
        match self.0 {
            SymbolsStorage::Empty => {}
            SymbolsStorage::One(symbol) => emit(symbol),
            SymbolsStorage::Many(symbols) => {
                for symbol in symbols.iter() {
                    emit(Rc::clone(symbol));
                }
            }
        }
    }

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
        if symbols.len() <= 1 {
            return symbols.pop().map_or_else(Self::default, Self::from);
        }
        Self(SymbolsStorage::Many(
            symbols.into_iter().map(Rc::new).collect(),
        ))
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
        if self.0.len() <= 1 {
            return self.0.pop().map_or_else(SymbolsRc::default, |symbol| {
                SymbolsRc(SymbolsStorage::One(symbol))
            });
        }
        SymbolsRc(SymbolsStorage::Many(Rc::from(self.0.as_slice())))
    }
}

#[derive(Default)]
/// Caches resolved, unresolved, and multi-frame results without wrapping the common case.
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

#[cfg(target_os = "macos")]
fn build_symbol_manager_config(_debug_dirs: &[PathBuf]) -> SymbolManagerConfig {
    SymbolManagerConfig::new().use_spotlight(true)
}

/// Identity of an on-disk image, so two processes only share a cached symbol
/// map when they really mapped the same bytes. A rebuilt or replaced file gets
/// a different key and is loaded fresh.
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

impl ImageKey {
    #[cfg(target_os = "linux")]
    fn for_path(path: &Path) -> Option<Self> {
        Self::for_paths(path, path)
    }

    fn for_paths(path: &Path, metadata_path: &Path) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(metadata_path).ok()?;
        Some(Self {
            path: path.to_path_buf(),
            dev: meta.dev(),
            inode: meta.ino(),
            size: meta.size(),
            mtime: (meta.mtime(), meta.mtime_nsec()),
        })
    }

    fn matches_metadata(&self, path: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        let Ok(meta) = std::fs::metadata(path) else {
            return false;
        };
        self.dev == meta.dev()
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
#[derive(Default)]
struct SharedSymbolMapCache {
    maps: HashMap<ImageKey, Weak<WholeSymbolMap>>,
    runtime: Option<Rc<TokioRuntime>>,
    #[cfg(target_os = "linux")]
    gsym_maps: HashMap<ImageKey, Weak<GsymMap>>,
    #[cfg(target_os = "linux")]
    gsym_build_id_maps: HashMap<Arc<gsym_cache::BuildId>, Weak<GsymMap>>,
}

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
        #[cfg(target_os = "macos")]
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
///
/// The handle uses `Rc` and is not safe to send between threads.
#[derive(Clone, Default)]
pub struct SharedSymbolMaps(Rc<RefCell<SharedSymbolMapCache>>);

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

    fn runtime(&self) -> crate::Result<Rc<TokioRuntime>> {
        if let Some(runtime) = self.0.borrow().runtime.as_ref() {
            return Ok(Rc::clone(runtime));
        }
        let runtime = Rc::new(
            TokioRuntimeBuilder::new_current_thread()
                .enable_all()
                .build()?,
        );
        self.0.borrow_mut().runtime = Some(Rc::clone(&runtime));
        Ok(runtime)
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
    module_address_index: OverlapIndex<MappingId>,

    module_metadata: Box<[ModuleMetadata]>,

    #[cfg(target_os = "linux")]
    ambiguous_images: HashSet<PathBuf>,

    image_states: HashMap<PathBuf, ImageState>,
    resolved_symbols: ResolvedSymbolCache,

    #[cfg(target_os = "linux")]
    /// Active GDB JIT functions indexed by half-open target address range.
    jit_symbols: OverlapIndex<NativeSymbol>,

    #[cfg(target_os = "linux")]
    /// Disjoint generated-code ranges, including sections without named functions.
    jit_code_ranges: OverlapIndex<()>,

    #[cfg(target_os = "linux")]
    /// Per-address JIT resolutions for the current complete snapshot.
    ///
    /// Replacing the snapshot clears this cache because producers may reuse
    /// code addresses for different registrations.
    resolved_jit_symbols_by_address: ResolvedSymbolCache,

    /// Whether to include inlined frames
    include_inlines: bool,

    symbolization_mode: NativeSymbolizationMode,

    /// Roots searched for Linux GSYM sidecars and `.build-id` debug files.
    #[cfg(target_os = "linux")]
    local_debug_dirs: Box<[PathBuf]>,

    #[cfg(target_os = "linux")]
    gsym_scratch: gsym::LookupScratch,

    #[cfg(target_os = "linux")]
    gsym_client: GsymClient,
    #[cfg(target_os = "linux")]
    symbol_generation: u64,

    /// Loaded dyld shared cache mmaps reused across system-library lookups.
    #[cfg(target_os = "macos")]
    dyld_shared_caches: Option<Box<[DyldSharedCacheData]>>,

    /// Shared symbol manager used for symbolization.
    symbol_manager: Option<SymbolManager>,

    /// Tokio runtime for wholesym async APIs.
    runtime: Rc<TokioRuntime>,

    /// Profiled process, for memory recovery of deleted modules.
    #[cfg(target_os = "linux")]
    process: chronon_process::LinuxProcess,
    /// Filesystem compatibility captured before deferred lookup can outlive the target.
    #[cfg(target_os = "linux")]
    shares_filesystem: bool,

    /// Optional cross-process cache of loaded symbol maps. When several
    /// symbolizers profile processes running the same binaries, this keeps one
    /// copy of each image's debug info instead of one per process.
    shared_symbol_maps: Option<SharedSymbolMaps>,
}

#[derive(Default)]
/// A failed load is sticky until module or cache invalidation resets it.
enum LoadState<T> {
    #[default]
    Unloaded,
    Loaded(T),
    Failed,
}

#[cfg(target_os = "linux")]
#[derive(Default)]
/// Whether memory-backed symbol recovery has already run for an image.
enum AttemptState {
    #[default]
    Pending,
    Complete,
}

#[cfg(target_os = "linux")]
/// External debug information selected for a Linux image.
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

#[derive(Default)]
/// Interns resolved source paths within one image state.
struct SourcePathCache(HashMap<SourceFilePathHandle, Rc<NativeSymbolPath>>);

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

#[derive(Clone, Copy, Default, Eq, PartialEq)]
/// Identifies which lookup path owns the cache state for an image path.
enum ImageStateOwner {
    #[default]
    Ordinary,
    Direct(ExactSymModuleIdentity),
}

#[derive(Default)]
/// Lazy symbol data and address-cache entries for one image path.
struct ImageState {
    owner: ImageStateOwner,
    cached_addresses: Vec<u64>,
    #[cfg(target_os = "linux")]
    gsym_map: LoadState<Rc<GsymMap>>,
    #[cfg(target_os = "linux")]
    gsym_build_id: Option<Arc<gsym_cache::BuildId>>,
    source_paths: SourcePathCache,
    /// `Rc` so the loaded map can also live in a [`SharedSymbolMaps`] and be
    /// reused by other processes mapping the same image.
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

/// Shared path and module identity for one runtime mapping.
struct ModuleMetadata {
    path: Rc<Path>,
    module: NativeModuleRef,
}

/// Interned values shared by mappings with the same path.
struct ModulePathMetadata {
    path: Rc<Path>,
    name: Rc<NativeSymbolPath>,
    identity: Rc<str>,
}

fn module_identity(path: &Path) -> Rc<str> {
    let Some(path) = path.to_str() else {
        use std::fmt::Write;

        // Keep the readable basename, then encode the full path after NUL separators.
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
            let _ = write!(identity, "{byte:02x}");
        }
        return identity.into();
    };
    path.into()
}

fn build_module_metadata(modules: &[SymModule]) -> Box<[ModuleMetadata]> {
    // Reuse path strings and module records across mappings of the same image.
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

fn build_native_symbol(
    name: impl Into<Rc<str>>,
    source: SourceLocation<Rc<NativeSymbolPath>>,
    module: &Rc<NativeSymbolPath>,
    offset: u64,
    is_python_runtime: bool,
) -> NativeSymbol {
    let mut symbol =
        NativeSymbol::with_shared_paths(name, source, Rc::clone(module), offset, is_python_runtime);
    symbol.offset_origin = Some(chronon_process::NativeOffsetOrigin::Module);
    symbol
}

/// Convert one wholesym result, including inline frames, to Chronon symbols.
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

    // Wholesym can return no debug frame for a named symbol. Keep one fallback entry.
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

/// Image identity and address translation for one symbol lookup.
struct ResolvedImage<'a> {
    path: &'a Path,
    source: ResolvedImageSource<'a>,
    #[cfg(target_os = "linux")]
    logical_path_allowed: OnceCell<bool>,
    #[cfg(target_os = "linux")]
    image_base: ModuleImageBase,
    #[cfg(target_os = "linux")]
    svma: u64,
    #[cfg(target_os = "linux")]
    backing: MappingBacking,
    #[cfg(target_os = "linux")]
    file_identity: Option<stackpulse_jit::FileIdentity>,
    #[cfg(target_os = "linux")]
    captured_build_id: CapturedBuildId,
    #[cfg(target_os = "linux")]
    captured_memory_symbols: Option<Arc<crate::linux::elf_loader::MemFuncSyms>>,
    module_offset: u64,
    module_name: Rc<NativeSymbolPath>,
    is_python_runtime: bool,
}

#[derive(Clone, Copy)]
/// Source from which symbol bytes for a resolved image can be read.
enum ResolvedImageSource<'a> {
    /// The module path is both its logical identity and its data source.
    LogicalPath,
    /// Read bytes from this retained file, but report the module's logical path.
    ExactPath(&'a Path),
    #[cfg(target_os = "linux")]
    ProcessMemory,
    #[cfg(target_os = "linux")]
    Deferred(&'a dyn Fn() -> ResolvedImageSource<'a>),
}

impl<'a> ResolvedImage<'a> {
    fn source(&self) -> ResolvedImageSource<'a> {
        #[cfg(target_os = "linux")]
        if let ResolvedImageSource::Deferred(resolve) = self.source {
            return resolve();
        }
        self.source
    }

    fn image_path(&self) -> Option<&Path> {
        match self.source() {
            ResolvedImageSource::LogicalPath => Some(self.path),
            ResolvedImageSource::ExactPath(path) => Some(path),
            #[cfg(target_os = "linux")]
            ResolvedImageSource::ProcessMemory => None,
            #[cfg(target_os = "linux")]
            ResolvedImageSource::Deferred(_) => unreachable!("source must be resolved"),
        }
    }

    fn logical_path_allowed(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            *self
                .logical_path_allowed
                .get_or_init(|| match self.source() {
                    ResolvedImageSource::LogicalPath => true,
                    ResolvedImageSource::ExactPath(path) => {
                        paths_refer_to_same_file(self.path, path)
                    }
                    ResolvedImageSource::ProcessMemory => false,
                    ResolvedImageSource::Deferred(_) => unreachable!("source must be resolved"),
                })
        }
        #[cfg(target_os = "macos")]
        {
            matches!(self.source, ResolvedImageSource::LogicalPath)
        }
    }

    #[cfg(target_os = "linux")]
    fn process_memory_allowed(&self) -> bool {
        !matches!(self.source(), ResolvedImageSource::ExactPath(_))
    }

    #[cfg(target_os = "linux")]
    fn disk_path_allowed(&self) -> bool {
        !matches!(self.source(), ResolvedImageSource::LogicalPath)
            || Self::path_matches_identity(self.path, self.file_identity)
    }

    #[cfg(target_os = "linux")]
    fn path_matches_identity(path: &Path, identity: Option<stackpulse_jit::FileIdentity>) -> bool {
        use std::os::unix::fs::MetadataExt;
        identity.is_none_or(|identity| {
            std::fs::metadata(path).ok().is_some_and(|metadata| {
                metadata.dev() == identity.device && metadata.ino() == identity.inode
            })
        })
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
/// Executable backing observed for all mappings that share one path.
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
/// Classify executable mappings by path without merging incompatible images.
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

/// Platform rules used by the shared address lookup and cache path.
trait SymbolizationBackend {
    /// Ignore non-executable mappings during address lookup.
    const EXECUTABLE_ONLY: bool;
    /// Cache an unresolved result when a mapping has no image base.
    const CACHE_MISSING_IMAGE_BASE: bool;

    /// Resolve one address after shared lookup has identified its image.
    fn resolve(symbolizer: &mut SymbolizerWrapper, image: &ResolvedImage) -> SymbolsRc;
}

struct PlatformBackend;

impl SymbolizerWrapper {
    /// Create a new symbolizer for the given process.
    /// Creates a symbolizer for a Linux process without checking its liveness.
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
        let local_debug_dirs = debug_directories_from_environment();
        let symbol_manager =
            SymbolManager::with_config(build_symbol_manager_config(&local_debug_dirs));
        let runtime = Rc::new(
            TokioRuntimeBuilder::new_current_thread()
                .enable_all()
                .build()?,
        );
        Ok(Self::with_process_resources(
            process,
            symbolization_mode,
            local_debug_dirs.into_boxed_slice(),
            Some(symbol_manager),
            runtime,
        ))
    }

    #[cfg(target_os = "linux")]
    fn with_process_resources(
        process: chronon_process::LinuxProcess,
        symbolization_mode: NativeSymbolizationMode,
        local_debug_dirs: Box<[PathBuf]>,
        symbol_manager: Option<SymbolManager>,
        runtime: Rc<TokioRuntime>,
    ) -> Self {
        let gsym_cache = (symbolization_mode == NativeSymbolizationMode::Full)
            .then(GsymCacheSession::installed)
            .flatten();
        let gsym_client = GsymClient::new(gsym_cache);

        Self {
            modules: Vec::new(),
            module_address_index: OverlapIndex::new([]),
            module_metadata: Box::default(),
            ambiguous_images: HashSet::default(),
            image_states: HashMap::default(),
            resolved_symbols: ResolvedSymbolCache::default(),
            jit_symbols: OverlapIndex::new([]),
            jit_code_ranges: OverlapIndex::new([]),
            resolved_jit_symbols_by_address: ResolvedSymbolCache::default(),
            include_inlines: true,
            symbolization_mode,
            local_debug_dirs,
            gsym_scratch: gsym::LookupScratch::default(),
            gsym_client,
            symbol_generation: 0,
            symbol_manager,
            runtime,
            shares_filesystem: chronon_process::proc_maps::shares_filesystem(
                process.pid().as_raw(),
            ),
            process,
            shared_symbol_maps: None,
        }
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
    /// The process ID is accepted for API parity and is not used.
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
        let runtime = Rc::new(
            TokioRuntimeBuilder::new_current_thread()
                .enable_all()
                .build()?,
        );
        Ok(Self::with_runtime(symbolization_mode, runtime))
    }

    #[cfg(target_os = "macos")]
    fn with_runtime(
        symbolization_mode: NativeSymbolizationMode,
        runtime: Rc<TokioRuntime>,
    ) -> Self {
        Self {
            modules: Vec::new(),
            module_address_index: OverlapIndex::new([]),
            module_metadata: Box::default(),
            image_states: HashMap::default(),
            resolved_symbols: ResolvedSymbolCache::default(),
            include_inlines: true,
            symbolization_mode,
            dyld_shared_caches: None,
            symbol_manager: None,
            runtime,
            shared_symbol_maps: None,
        }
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
    pub fn with_shared_symbol_maps(
        _pid: u32,
        shared_symbol_maps: SharedSymbolMaps,
    ) -> crate::Result<Self> {
        #[cfg(target_os = "linux")]
        let mut symbolizer = {
            let config = crate::NativeConfig::default();
            let runtime = shared_symbol_maps.runtime()?;
            Self::with_process_resources(
                chronon_process::LinuxProcess::without_liveness_check(_pid as i32),
                config.symbolization_mode,
                debug_directories_from_environment().into_boxed_slice(),
                None,
                runtime,
            )
        };
        #[cfg(target_os = "macos")]
        let mut symbolizer = Self::with_runtime(
            crate::NativeConfig::default().symbolization_mode,
            shared_symbol_maps.runtime()?,
        );
        symbolizer.shared_symbol_maps = Some(shared_symbol_maps);
        Ok(symbolizer)
    }

    /// Sets the GSYM cache used for lookup and background build requests.
    /// Failed image state is cleared so the new session can try those images again.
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
        self.gsym_client.set_session(session);
    }

    /// Enable or disable inline frame expansion
    /// Changes inline expansion and clears address results built under the old setting.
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

    fn update_image_state(&mut self, path: &Path, update: impl FnOnce(&mut ImageState)) {
        if let Some(state) = self.image_states.get_mut(path) {
            update(state);
        } else {
            update(self.image_states.entry(path.to_path_buf()).or_default());
        }
    }

    fn ensure_symbol_manager(&mut self) -> &mut SymbolManager {
        #[cfg(target_os = "linux")]
        let debug_dirs = self.local_debug_dirs.as_ref();
        #[cfg(target_os = "macos")]
        let debug_dirs = &[];
        self.symbol_manager.get_or_insert_with(|| {
            SymbolManager::with_config(build_symbol_manager_config(debug_dirs))
        })
    }

    #[cfg(target_os = "linux")]
    /// Replace the complete GDB JIT symbol snapshot.
    ///
    /// Input ranges are half-open and may overlap. The latest-starting match
    /// wins, consistent with ordinary mapping lookup. Replacing the snapshot
    /// invalidates every cached JIT address resolution.
    pub(crate) fn set_jit_symbols(&mut self, mut symbols: Vec<JitSymbol>) {
        if symbols.is_empty() {
            self.resolved_jit_symbols_by_address = ResolvedSymbolCache::default();
        }
        symbols.sort_unstable_by(|a, b| {
            a.range
                .start
                .cmp(&b.range.start)
                .then_with(|| a.range.end.cmp(&b.range.end))
                .then_with(|| a.name.cmp(&b.name))
        });
        // Ownership must not inflate the named index's prefix maxima: a whole
        // section would otherwise force unnamed lookups through every function.
        let mut code_ranges: Vec<Range<u64>> = Vec::new();
        for symbol in &symbols {
            if symbol.range.is_empty() {
                continue;
            }
            if let Some(last) = code_ranges.last_mut() {
                if symbol.range.start <= last.end {
                    last.end = last.end.max(symbol.range.end);
                    continue;
                }
            }
            code_ranges.push(symbol.range.clone());
        }
        self.jit_code_ranges =
            OverlapIndex::from_sorted(code_ranges.into_iter().map(|range| (range, ())));
        self.jit_symbols = OverlapIndex::from_sorted(symbols.into_iter().filter_map(|symbol| {
            let name = symbol.name?;
            let native_symbol = NativeSymbol::new(
                name.as_ref(),
                SourceLocation::default(),
                symbol.module.as_ref(),
                0,
            );
            Some((symbol.range, native_symbol))
        }));
        self.resolved_jit_symbols_by_address.clear();
    }

    #[cfg(target_os = "linux")]
    /// Resolve an address against overlapping JIT ranges and cache the result.
    ///
    /// The returned offset is measured in bytes from the selected function
    /// range start. JIT symbols take precedence over file-backed mappings at
    /// the same target address.
    fn find_jit_symbol(&mut self, address: u64) -> Option<SymbolsRc> {
        if let Some(symbols) = self.resolved_jit_symbols_by_address.get(address) {
            return Some(symbols);
        }

        let symbols = if let Some((range, symbol)) = self.jit_symbols.find(address, |_| true) {
            let mut native = symbol.clone();
            native.offset = address.saturating_sub(range.start);
            native.offset_origin = Some(chronon_process::NativeOffsetOrigin::Function);
            SymbolsRc::from(native)
        } else {
            // Known generated code must never inherit an ordinary binary's name.
            self.jit_code_ranges.find(address, |_| true)?;
            SymbolsRc::default()
        };
        self.resolved_jit_symbols_by_address
            .insert(address, symbols.clone());
        Some(symbols)
    }

    fn cache_insert(&mut self, addr: u64, path: &Path, value: SymbolsRc) {
        // The reverse list lets path invalidation remove only its address results.
        self.update_image_state(path, |state| {
            state.cached_addresses.push(addr);
        });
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

    /// Release cached state for a retired direct-symbolization module.
    pub fn retire_exact_module(&mut self, module: &ExactSymModule) {
        let path = module.module.path.as_path();
        if self
            .image_states
            .get(path)
            .is_some_and(|state| state.owner == ImageStateOwner::Direct(module.identity))
        {
            self.evict_path_state(path);
        }
    }

    fn select_image_state(&mut self, path: &Path, owner: ImageStateOwner) {
        match self.image_states.get(path) {
            Some(state) if state.owner == owner => return,
            Some(_) => self.evict_path_state(path),
            None => {}
        }
        self.update_image_state(path, |state| {
            state.owner = owner;
        });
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

    /// Adopt newly available symbols and return a persistent cache generation.
    ///
    /// The generation changes only when a failed image becomes ready for retry.
    #[cfg(target_os = "linux")]
    pub fn refresh_symbols(&mut self) -> u64 {
        self.refresh_published_gsym();
        self.symbol_generation
    }

    #[cfg(target_os = "linux")]
    fn refresh_published_gsym(&mut self) {
        let Some(published) = self.gsym_client.poll_publications() else {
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
                build_ids.retain(|build_id| self.gsym_client.is_cached(build_id));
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
        if !ready.is_empty() {
            let Some(generation) = self.symbol_generation.checked_add(1) else {
                tracing::warn!("symbol generation space exhausted; retaining current symbols");
                return;
            };
            self.symbol_generation = generation;
        }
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

    /// Replace modules and discard every per-image and resolved-address cache.
    ///
    /// Use this after an exec or another transition where no old image state is
    /// safe to retain. [`Self::set_modules`] preserves unchanged image state.
    pub fn reset_modules(&mut self, modules: Vec<SymModule>) {
        self.image_states.clear();
        self.resolved_symbols.clear();
        #[cfg(target_os = "linux")]
        self.gsym_client.clear_pending();
        self.modules.clear();
        self.set_modules(modules);
    }

    fn symbol_map_attempted(&self, path: &Path) -> bool {
        self.image_states
            .get(path)
            .is_some_and(|state| state.symbol_map.is_attempted())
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
        self.module_address_index = OverlapIndex::new(
            self.modules
                .iter()
                .enumerate()
                .map(|(index, module)| (module.avma_range.clone(), MappingId(index))),
        );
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
        self.module_address_index
            .find(addr, |mapping| {
                !executable_only || self.modules[mapping.0].is_executable
            })
            .map(|(_, mapping)| *mapping)
    }

    pub(crate) fn module_for_address(&self, addr: u64) -> Option<NativeModuleRef> {
        #[cfg(target_os = "linux")]
        if self.jit_code_ranges.find(addr, |_| true).is_some() {
            return None;
        }
        let mapping = self.find_mapping(addr, true)?;
        let metadata = &self.module_metadata[mapping.0];
        #[cfg(target_os = "linux")]
        // A path shared by different live images cannot identify a safe fallback module.
        if self.ambiguous_images.contains(metadata.path.as_ref()) {
            return None;
        }
        Some(Rc::clone(&metadata.module))
    }

    /// Resolve a batch of instruction addresses into a caller-owned buffer.
    /// Clears `results`, then appends one result for each address in input order.
    pub fn symbolize_batch_into(&mut self, addrs: &[u64], results: &mut Vec<SymbolsRc>) {
        self.symbolize_batch_with::<PlatformBackend>(addrs, results);
    }

    /// Resolve addresses in exact modules selected by the caller.
    ///
    /// This path reuses loaded GSYM, ELF, and debug-file state. It bypasses
    /// this wrapper's module interval index and address-result cache because
    /// the caller already selected each mapping and owns result caching.
    /// `results` is cleared and receives one entry per request in input order.
    pub fn symbolize_modules_direct_into<'a>(
        &mut self,
        requests: impl IntoIterator<Item = (&'a ExactSymModule, DirectImageSource<'a>, u64)>,
        results: &mut Vec<SymbolsRc>,
    ) {
        results.clear();
        let requests = requests.into_iter();
        results.reserve(requests.size_hint().0);

        #[cfg(target_os = "linux")]
        self.refresh_published_gsym();
        for (module, image, addr) in requests {
            results.push(self.symbolize_module_direct(module, image, addr));
        }
        #[cfg(target_os = "linux")]
        self.gsym_client.request_pending_builds();
    }

    fn symbolize_module_direct(
        &mut self,
        exact: &ExactSymModule,
        source: DirectImageSource<'_>,
        addr: u64,
    ) -> SymbolsRc {
        let module = &exact.module;
        if !module.is_executable || !module.avma_range.contains(&addr) {
            return SymbolsRc::default();
        }
        let Some(image_base) = module.image_base else {
            return SymbolsRc::default();
        };
        let Some(module_offset) = image_base.relative_address(addr) else {
            return SymbolsRc::default();
        };
        #[cfg(target_os = "linux")]
        let Some(svma) = image_base.svma_for_avma(addr) else {
            return SymbolsRc::default();
        };

        self.select_image_state(&module.path, ImageStateOwner::Direct(exact.identity));

        let source = match source {
            DirectImageSource::ExactPath(path) => ResolvedImageSource::ExactPath(path),
            #[cfg(target_os = "linux")]
            DirectImageSource::ProcessMemory => ResolvedImageSource::ProcessMemory,
        };
        let image = ResolvedImage {
            path: module.path.as_path(),
            source,
            #[cfg(target_os = "linux")]
            logical_path_allowed: OnceCell::new(),
            #[cfg(target_os = "linux")]
            image_base,
            #[cfg(target_os = "linux")]
            svma,
            #[cfg(target_os = "linux")]
            backing: module.backing,
            #[cfg(target_os = "linux")]
            file_identity: module.file_identity,
            #[cfg(target_os = "linux")]
            captured_build_id: module.captured_build_id.clone(),
            #[cfg(target_os = "linux")]
            captured_memory_symbols: module.captured_memory_symbols.clone(),
            module_offset,
            module_name: Rc::clone(&exact.name),
            is_python_runtime: module.is_python_runtime,
        };
        PlatformBackend::resolve(self, &image)
    }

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
            results.push(self.symbolize_address_with::<B>(addr));
        }
        #[cfg(target_os = "linux")]
        self.gsym_client.request_pending_builds();
    }

    fn symbolize_address_with<B: SymbolizationBackend>(&mut self, addr: u64) -> SymbolsRc {
        #[cfg(target_os = "linux")]
        if !self.jit_code_ranges.is_empty() {
            if let Some(symbols) = self.find_jit_symbol(addr) {
                return symbols;
            }
        }

        if let Some(cached) = self.cached_symbols_by_address(addr) {
            return cached;
        }

        let Some(mapping) = self.find_mapping(addr, B::EXECUTABLE_ONLY) else {
            return SymbolsRc::default();
        };
        let metadata = &self.module_metadata[mapping.0];
        let path = Rc::clone(&metadata.path);
        let module = &self.modules[mapping.0];
        #[cfg(target_os = "linux")]
        if self.ambiguous_images.contains(path.as_ref()) {
            return SymbolsRc::default();
        }
        let is_python_runtime = module.is_python_runtime;
        #[cfg(target_os = "linux")]
        let backing = module.backing;
        #[cfg(target_os = "linux")]
        let file_identity = module.file_identity;
        #[cfg(target_os = "linux")]
        let captured_build_id = module.captured_build_id.clone();
        #[cfg(target_os = "linux")]
        let captured_memory_symbols = module.captured_memory_symbols.clone();
        let module_name = Rc::clone(metadata.module.symbol_path());
        let Some(image_base) = module.image_base else {
            let symbols = SymbolsRc::default();
            if B::CACHE_MISSING_IMAGE_BASE {
                self.cache_insert(addr, &path, symbols.clone());
            }
            return symbols;
        };

        let Some(module_offset) = image_base.relative_address(addr) else {
            return SymbolsRc::default();
        };
        #[cfg(target_os = "linux")]
        let Some(svma) = image_base.svma_for_avma(addr) else {
            return SymbolsRc::default();
        };
        self.select_image_state(&path, ImageStateOwner::Ordinary);

        #[cfg(target_os = "linux")]
        let (target_file, source) = (OnceCell::new(), OnceCell::new());
        #[cfg(target_os = "linux")]
        let shares_filesystem = self.shares_filesystem;
        #[cfg(target_os = "linux")]
        let (pid, range) = (
            self.process.pid().as_raw(),
            self.modules[mapping.0].avma_range.clone(),
        );
        #[cfg(target_os = "linux")]
        let resolve_source = || {
            *source.get_or_init(|| {
                if ResolvedImage::path_matches_identity(&path, file_identity) {
                    return ResolvedImageSource::LogicalPath;
                }
                let file = target_file.get_or_init(|| {
                    use std::os::fd::AsRawFd;
                    let identity = file_identity?;
                    let file = chronon_process::proc_maps::open_mapped_file(
                        pid,
                        &path,
                        range.clone(),
                        (identity.device, identity.inode),
                    )
                    .ok()?;
                    let fd_path = PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()));
                    Some((file, fd_path))
                });
                if let Some((_, path)) = file {
                    ResolvedImageSource::ExactPath(path)
                } else if backing == MappingBacking::Linked && shares_filesystem {
                    ResolvedImageSource::LogicalPath
                } else {
                    ResolvedImageSource::ProcessMemory
                }
            })
        };
        let image = ResolvedImage {
            path: path.as_ref(),
            #[cfg(target_os = "linux")]
            source: ResolvedImageSource::Deferred(&resolve_source),
            #[cfg(target_os = "macos")]
            source: ResolvedImageSource::LogicalPath,
            #[cfg(target_os = "linux")]
            logical_path_allowed: OnceCell::new(),
            #[cfg(target_os = "linux")]
            image_base,
            #[cfg(target_os = "linux")]
            svma,
            #[cfg(target_os = "linux")]
            backing,
            #[cfg(target_os = "linux")]
            file_identity,
            #[cfg(target_os = "linux")]
            captured_build_id,
            #[cfg(target_os = "linux")]
            captured_memory_symbols,
            module_offset,
            module_name,
            is_python_runtime,
        };
        let symbols_rc = B::resolve(self, &image);
        self.cache_insert(addr, image.path, symbols_rc.clone());
        symbols_rc
    }
}
