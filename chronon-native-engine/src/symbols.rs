//! Native stack frame symbolization.
//!
//! This module provides address-to-symbol resolution for native stack frames.
//! It handles caching and batch symbolization.

use crate::NativeSymbol;

#[cfg(target_os = "linux")]
use blazesym::symbolize::source::{Elf, Source};
#[cfg(target_os = "linux")]
use blazesym::symbolize::{CodeInfo, Input, Symbolizer};

#[cfg(all(target_os = "linux", feature = "debuginfod"))]
use blazesym::helper::{read_elf_build_id, ElfResolver};
#[cfg(all(target_os = "linux", feature = "debuginfod"))]
use blazesym::symbolize::{FindSymOpts, Reason, ResolvedSym, Symbolize};
#[cfg(all(target_os = "linux", feature = "debuginfod"))]
use blazesym::{Addr, Error as BlazeErr};
#[cfg(all(target_os = "linux", feature = "debuginfod"))]
use debuginfod::{BuildId, CachingClient, Client};

use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// Module information for symbolization.
///
/// Each SymModule represents a single memory mapping with per-mapping bases.
/// Symbolization always computes SVMA = addr - base_avma + base_svma and
/// uses `Input::VirtOffset`. This works correctly for all binaries,
/// including those with non-uniform PT_LOAD bias.
#[derive(Clone)]
pub struct SymModule {
    pub path: PathBuf,
    pub avma_range: Range<u64>,
    pub base_avma: u64,
    pub base_svma: u64,
    /// Whether this mapping has executable permissions.
    /// Non-executable mappings (data sections) should not be symbolized.
    pub is_executable: bool,
    /// Whether this module is the Python runtime binary/shared library.
    pub is_python_runtime: bool,
}

/// Cached symbols - wrapped in Rc for cheap cloning
pub type SymbolsRc = Rc<Vec<NativeSymbol>>;

/// Symbols that indicate the Python eval loop.
const EVAL_FRAME_SYMBOLS: &[&str] = &["_PyEval_EvalFrameDefault", "PyEval_EvalFrameEx"];

#[inline]
fn is_eval_frame(func_name: &str) -> bool {
    if EVAL_FRAME_SYMBOLS.iter().any(|sym| func_name.contains(sym)) {
        return true;
    }
    func_name.starts_with("_TAIL_CALL_") && func_name.contains(".llvm.")
}

#[inline]
fn strip_ascii_prefix<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    let head = value.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        value.get(prefix.len()..)
    } else {
        None
    }
}

#[inline]
fn is_dotted_numeric(value: &str) -> bool {
    !value.is_empty()
        && value
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

#[inline]
fn is_python_executable_name(basename: &str) -> bool {
    match strip_ascii_prefix(basename, "python") {
        Some(rest) => rest.is_empty() || is_dotted_numeric(rest),
        None => false,
    }
}

#[inline]
fn is_libpython_runtime_name(basename: &str) -> bool {
    let Some(rest) = strip_ascii_prefix(basename, "libpython") else {
        return false;
    };
    let lower = rest.to_ascii_lowercase();

    // libpython<version>.so or libpython<version>.so.<abi>
    if let Some(pos) = lower.find(".so") {
        let version = &rest[..pos];
        let tail = &rest[pos + 3..];
        if is_dotted_numeric(version) && (tail.is_empty() || tail.starts_with('.')) {
            return true;
        }
    }

    // libpython<version>.dylib
    if let Some(pos) = lower.find(".dylib") {
        let version = &rest[..pos];
        let tail = &rest[pos + ".dylib".len()..];
        if is_dotted_numeric(version) && tail.is_empty() {
            return true;
        }
    }

    false
}

/// Check if a module path is the Python runtime itself (the `python` binary or
/// `libpythonX.Y.so`), as opposed to extension modules and third-party libs.
#[inline]
fn is_python_runtime_module(module_path: &str) -> bool {
    let basename = Path::new(module_path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(module_path);

    is_python_executable_name(basename) || is_libpython_runtime_name(basename)
}

/// Resolver that uses a separate debug file (from debuginfod) for symbol lookup.
#[derive(Debug)]
#[cfg(all(target_os = "linux", feature = "debuginfod"))]
struct DualResolver {
    debug_resolver: ElfResolver,
}

#[cfg(all(target_os = "linux", feature = "debuginfod"))]
impl Symbolize for DualResolver {
    fn find_sym(
        &self,
        addr: Addr,
        opts: &FindSymOpts,
    ) -> std::result::Result<std::result::Result<ResolvedSym<'_>, Reason>, BlazeErr> {
        self.debug_resolver.find_sym(addr, opts)
    }
}

/// Create a debuginfod client if `DEBUGINFOD_URLS` is set.
#[cfg(all(target_os = "linux", feature = "debuginfod"))]
fn create_debuginfod_client() -> Option<CachingClient> {
    let client = match Client::from_env() {
        Ok(Some(c)) => c,
        Ok(None) => {
            tracing::debug!(name: "Debuginfod disabled", "DEBUGINFOD_URLS not set, debuginfod disabled");
            return None;
        }
        Err(e) => {
            tracing::debug!(name: "Debuginfod init failed", "Failed to create debuginfod client: {}", e);
            return None;
        }
    };

    match CachingClient::from_env(client) {
        Ok(c) => {
            tracing::info!(name: "Debuginfod enabled", "Debuginfod client enabled");
            Some(c)
        }
        Err(e) => {
            tracing::debug!(name: "Debuginfod cache failed", "Failed to create caching debuginfod client: {}", e);
            None
        }
    }
}

/// Standard system debug directory on Linux.
#[cfg(all(target_os = "linux", feature = "debuginfod"))]
const DEFAULT_DEBUG_DIR: &str = "/usr/lib/debug";

/// Parse debug directories from environment.
/// Priority: `CHRONON_DEBUG_DIRS` (runtime) > `CHRONON_DEFAULT_DEBUG_DIRS` (build-time) > /usr/lib/debug
#[cfg(all(target_os = "linux", feature = "debuginfod"))]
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
        tracing::info!(name: "Local debug dirs", "Using {} local debug directories", dirs.len());
    }
    dirs
}

/// Look up a debug file in local .build-id directories.
///
/// Resolves symlinks and verifies the target file is a non-empty regular file
/// to avoid returning stale symlinks to empty debuginfod cache entries.
#[cfg(all(target_os = "linux", feature = "debuginfod"))]
fn lookup_local_debug_file(build_id: &[u8], search_dirs: &[PathBuf]) -> Option<PathBuf> {
    if build_id.is_empty() || search_dirs.is_empty() {
        return None;
    }

    // Format: first 2 hex chars = dir, rest = filename.debug
    let hex_id: String = build_id.iter().fold(String::new(), |mut s, b| {
        use std::fmt::Write;
        let _ = write!(s, "{b:02x}");
        s
    });
    let (dir_part, file_part) = (&hex_id[..2], &hex_id[2..]);

    tracing::debug!(
        name: "Debug file search",
        "Looking up build-id {} in {} local directories",
        hex_id,
        search_dirs.len()
    );

    for base_dir in search_dirs {
        let path = base_dir
            .join(".build-id")
            .join(dir_part)
            .join(format!("{file_part}.debug"));
        tracing::trace!(name: "Local debug path", "Trying local debug path: {}", path.display());

        // Resolve symlinks and verify the target is a non-empty regular file
        match std::fs::metadata(&path) {
            Ok(meta) if meta.is_file() && meta.len() > 0 => {
                tracing::debug!(name: "Local debug found", "Found local debug file: {}", path.display());
                return Some(path);
            }
            Ok(meta) if meta.len() == 0 => {
                tracing::debug!(
                    name: "Local debug empty",
                    "Skipping empty debug file: {} (likely stale cache entry)",
                    path.display()
                );
            }
            _ => {}
        }
    }
    tracing::debug!(name: "Local debug not found", "No local debug file found for build-id {}", hex_id);
    None
}

/// Fetch debug file path for a module.
///
/// When a debuginfod client is available (i.e. `DEBUGINFOD_URLS` is set),
/// it is preferred over local `.build-id` directories because the server
/// provides authoritative, up-to-date debug info with its own caching.
/// Local directories are tried as a fallback when debuginfod is unavailable
/// or returns no results.
#[cfg(all(target_os = "linux", feature = "debuginfod"))]
fn fetch_debug_file(
    module_path: &std::path::Path,
    local_dirs: &[PathBuf],
    client: Option<&CachingClient>,
) -> Option<PathBuf> {
    // Read build ID directly from the module file
    let build_id = match read_elf_build_id(module_path) {
        Ok(Some(id)) => id,
        Ok(None) => {
            tracing::trace!(name: "No build ID", "No build ID for {}", module_path.display());
            return None;
        }
        Err(e) => {
            tracing::trace!(
                name: "Build ID read error",
                "Failed to read build ID for {}: {}",
                module_path.display(),
                e
            );
            return None;
        }
    };

    tracing::debug!(
        name: "Debug file lookup",
        "Fetching debug file for {} (build-id: {})",
        module_path.display(),
        build_id
            .iter()
            .fold(String::new(), |mut s, b| {
                use std::fmt::Write;
                let _ = write!(s, "{b:02x}");
                s
            })
    );

    // 1. Prefer debuginfod when available — the server provides authoritative
    //    debug info and handles its own caching, avoiding stale local entries.
    if let Some(client) = client {
        match client.fetch_debug_info(&BuildId::raw(&*build_id)) {
            Ok(Some(p)) => {
                // The caching client may return a path to an empty file (negative
                // cache entry from a previous failed download). Verify the file
                // is non-empty before accepting it.
                match std::fs::metadata(&p) {
                    Ok(meta) if meta.len() > 0 => {
                        tracing::debug!(
                            name: "Debuginfod fetched",
                            "Fetched debug info for {}: {:?}",
                            module_path.display(),
                            p
                        );
                        return Some(p);
                    }
                    _ => {
                        tracing::debug!(
                            name: "Debuginfod empty",
                            "Debuginfod returned empty/missing file for {}: {:?}, trying local directories",
                            module_path.display(),
                            p
                        );
                    }
                }
            }
            Ok(None) => {
                tracing::debug!(
                    name: "Debuginfod no result",
                    "Debuginfod has no debug info for {}, trying local directories",
                    module_path.display()
                );
            }
            Err(e) => {
                tracing::debug!(
                    name: "Debuginfod error",
                    "Debuginfod fetch failed for {}: {}, trying local directories",
                    module_path.display(),
                    e
                );
            }
        }
    }

    // 2. Fall back to local .build-id directories (resolves symlinks,
    //    skips empty files to avoid stale debuginfod cache entries).
    if let Some(path) = lookup_local_debug_file(&build_id, local_dirs) {
        tracing::debug!(
            name: "Local debug file",
            "Using local debug file for {}: {}",
            module_path.display(),
            path.display()
        );
        return Some(path);
    }

    None
}

/// Create a `DualResolver` for a module if we have debug info from debuginfod.
#[cfg(all(target_os = "linux", feature = "debuginfod"))]
fn create_dual_resolver(
    _module_path: &std::path::Path,
    debug_path: &std::path::Path,
) -> Option<DualResolver> {
    let debug_resolver = match ElfResolver::open(debug_path) {
        Ok(r) => r,
        Err(e) => {
            tracing::trace!(
                name: "Debug resolver failed",
                "Failed to create debug resolver for {}: {}",
                debug_path.display(),
                e
            );
            return None;
        }
    };

    Some(DualResolver { debug_resolver })
}

/// Wrapper around symbolization with caching.
///
/// Note: NOT thread-safe. Each thread needs its own `SymbolizerWrapper` instance.
pub struct SymbolizerWrapper {
    /// Blazesym symbolizer (Linux only)
    #[cfg(target_os = "linux")]
    symbolizer: Symbolizer,

    /// Loaded modules for symbolization
    modules: Vec<SymModule>,

    /// Cache of resolved symbols: address -> symbols (Rc for cheap cloning)
    cache: HashMap<u64, SymbolsRc>,

    /// Whether to include inlined frames
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    include_inlines: bool,

    /// Cache of dual resolvers from debuginfod (Linux only)
    /// Maps module path -> `DualResolver` (or None if not found/not applicable)
    #[cfg(all(target_os = "linux", feature = "debuginfod"))]
    dual_resolver_cache: HashMap<PathBuf, Option<Rc<DualResolver>>>,

    /// Debuginfod client (Linux only)
    #[cfg(all(target_os = "linux", feature = "debuginfod"))]
    debuginfod_client: Option<CachingClient>,

    /// Local debug directories for .build-id lookup (Linux only)
    #[cfg(all(target_os = "linux", feature = "debuginfod"))]
    local_debug_dirs: Vec<PathBuf>,

    /// Parsed symbol tables (macOS only)
    /// Maps module path -> sorted symbol list
    #[cfg(target_os = "macos")]
    symbol_tables: HashMap<PathBuf, SymbolTable>,
}

/// A symbol table for a single module (macOS)
#[cfg(target_os = "macos")]
struct SymbolTable {
    /// Sorted list of (`relative_address`, `symbol_name`)
    symbols: Vec<(u64, String)>,
}

#[cfg(target_os = "macos")]
impl SymbolTable {
    fn new() -> Self {
        Self {
            symbols: Vec::new(),
        }
    }

    fn add_symbol(&mut self, addr: u64, name: String) {
        self.symbols.push((addr, name));
    }

    fn sort(&mut self) {
        self.symbols.sort_by_key(|(addr, _)| *addr);
        // Deduplicate by address, keeping first (which should be the best symbol)
        self.symbols.dedup_by_key(|(addr, _)| *addr);
    }

    fn lookup(&self, addr: u64) -> Option<&str> {
        if self.symbols.is_empty() {
            return None;
        }

        // Binary search to find the largest address <= addr
        match self.symbols.binary_search_by_key(&addr, |(a, _)| *a) {
            Ok(idx) => Some(&self.symbols[idx].1),
            Err(idx) => {
                if idx > 0 {
                    Some(&self.symbols[idx - 1].1)
                } else {
                    None
                }
            }
        }
    }
}

/// Build a `NativeSymbol` from a name, optional code info, module, and offset.
///
/// Shared by `symbolize_module` and `symbolize_single_with_resolver` to avoid
/// duplicating the `code_info` extraction and `NativeSymbol` construction pattern.
#[cfg(target_os = "linux")]
fn build_native_symbol(
    name: &str,
    code_info: Option<&CodeInfo<'_>>,
    module: &Rc<str>,
    offset: u64,
    is_python_runtime: bool,
) -> NativeSymbol {
    let (file, line) = code_info.map_or((None, None), |ci| {
        (
            Some(Rc::<str>::from(ci.file.to_string_lossy().into_owned())),
            ci.line,
        )
    });

    let name_str: Rc<str> = name.into();
    NativeSymbol {
        is_eval_frame: is_eval_frame(&name_str),
        name: name_str,
        file,
        line,
        module: Rc::clone(module),
        offset,
        should_ignore: is_python_runtime,
    }
}

impl SymbolizerWrapper {
    /// Create a new symbolizer for the given process.
    ///
    /// On Linux with the `debuginfod` feature, this will try to create a
    /// debuginfod client for fetching debug symbols.
    ///
    #[cfg(target_os = "linux")]
    #[must_use]
    pub fn new(_pid: u32) -> Self {
        let symbolizer = Symbolizer::new();

        #[cfg(feature = "debuginfod")]
        let debuginfod_client = create_debuginfod_client();
        #[cfg(feature = "debuginfod")]
        let local_debug_dirs = parse_debug_dirs();

        Self {
            symbolizer,
            modules: Vec::new(),
            cache: HashMap::new(),
            include_inlines: true,
            #[cfg(feature = "debuginfod")]
            dual_resolver_cache: HashMap::new(),
            #[cfg(feature = "debuginfod")]
            debuginfod_client,
            #[cfg(feature = "debuginfod")]
            local_debug_dirs,
        }
    }

    /// Create a new symbolizer for the given process.
    #[cfg(target_os = "macos")]
    #[must_use]
    pub fn new(_pid: u32) -> Self {
        Self {
            modules: Vec::new(),
            cache: HashMap::new(),
            include_inlines: true,
            symbol_tables: HashMap::new(),
        }
    }

    /// Enable or disable inline frame expansion
    pub fn set_include_inlines(&mut self, include: bool) {
        self.include_inlines = include;
        self.cache.clear();
    }

    /// Set modules for symbolization
    pub fn set_modules(&mut self, mut modules: Vec<SymModule>) {
        for module in &mut modules {
            module.is_python_runtime =
                is_python_runtime_module(module.path.to_string_lossy().as_ref());
        }
        self.modules = modules;
        self.cache.clear();
        #[cfg(target_os = "macos")]
        {
            self.symbol_tables.clear();
        }
    }

    /// Symbolize a batch of addresses (Linux implementation using blazesym).
    ///
    /// Uses `Source::Elf` with file offsets. When the `debuginfod` feature is
    /// enabled, it first tries to fetch debug files from debuginfod for each module.
    ///
    /// # Errors
    /// Returns an error if symbolization fails.
    #[cfg(target_os = "linux")]
    #[tracing::instrument(name = "Batch symbolize addresses", level = "debug", skip(self, addrs), fields(addr_count = addrs.len()))]
    pub fn symbolize_batch(&mut self, addrs: &[u64]) -> Vec<SymbolsRc> {
        if addrs.is_empty() {
            return Vec::new();
        }

        let empty: SymbolsRc = Rc::new(Vec::new());
        let mut results: Vec<SymbolsRc> = vec![Rc::clone(&empty); addrs.len()];
        // (result_idx, addr, module_idx, offset)
        let mut to_symbolize: Vec<(usize, u64, usize, u64)> = Vec::with_capacity(addrs.len());

        for (idx, &addr) in addrs.iter().enumerate() {
            if let Some(cached) = self.cache.get(&addr) {
                results[idx] = Rc::clone(cached);
            } else if let Some((mod_idx, module)) = self
                .modules
                .iter()
                .enumerate()
                .find(|(_, m)| m.avma_range.contains(&addr) && m.is_executable)
            {
                // Always compute SVMA = addr - base_avma + base_svma.
                // With per-mapping bases, this is correct for all binaries.
                // Only symbolize addresses in executable mappings — addresses in
                // data sections (e.g. _PyRuntime) are stale stack pointers
                // misinterpreted as return addresses by framepointer unwinding.
                let svma = addr - module.base_avma + module.base_svma;
                to_symbolize.push((idx, addr, mod_idx, svma));
            } else {
                self.cache.insert(addr, Rc::clone(&empty));
            }
        }

        if to_symbolize.is_empty() {
            return results;
        }

        // Group by module index for efficiency
        let mut by_module: HashMap<usize, Vec<(usize, u64, u64)>> =
            HashMap::with_capacity(self.modules.len());
        for (idx, addr, mod_idx, offset) in to_symbolize {
            by_module
                .entry(mod_idx)
                .or_default()
                .push((idx, addr, offset));
        }

        for (mod_idx, entries) in by_module {
            self.symbolize_module_entries(mod_idx, &entries, &mut results, &empty);
        }

        results
    }

    /// Symbolize all entries for a single module.
    ///
    /// All offsets are SVMAs (computed as addr - base_avma + base_svma).
    /// With the `debuginfod` feature, tries a `DualResolver` first and falls back
    /// to `Source::Elf`. Without the feature, uses `Source::Elf` directly.
    #[cfg(target_os = "linux")]
    fn symbolize_module_entries(
        &mut self,
        mod_idx: usize,
        entries: &[(usize, u64, u64)],
        results: &mut [SymbolsRc],
        empty: &SymbolsRc,
    ) {
        let path = self.modules[mod_idx].path.clone();
        let is_python_runtime = self.modules[mod_idx].is_python_runtime;
        let module_rc: Rc<str> = path.to_string_lossy().into_owned().into();

        #[cfg(feature = "debuginfod")]
        {
            let dual_resolver = self.get_or_create_dual_resolver(&path);
            if let Some(ref resolver) = dual_resolver {
                for &(idx, addr, svma) in entries {
                    let symbols = self.symbolize_single_with_resolver(
                        resolver,
                        svma,
                        &module_rc,
                        is_python_runtime,
                    );
                    let symbols_rc = Rc::new(symbols);
                    self.cache.insert(addr, Rc::clone(&symbols_rc));
                    results[idx] = symbols_rc;
                }
                return;
            }
        }

        tracing::debug!(name: "Embedded symbols", "Using embedded symbols for {}", path.display());
        let mut elf = Elf::new(&path);
        elf.debug_syms = true;
        let src = Source::Elf(elf);
        self.symbolize_module(&src, entries, &module_rc, is_python_runtime, results, empty);
    }

    /// Get or create a cached `DualResolver` for a module.
    /// Returns a cloned Rc to the resolver if debug info is found, None otherwise.
    #[cfg(all(target_os = "linux", feature = "debuginfod"))]
    fn get_or_create_dual_resolver(&mut self, module_path: &PathBuf) -> Option<Rc<DualResolver>> {
        if let Some(cached) = self.dual_resolver_cache.get(module_path) {
            return cached.clone();
        }

        // Try to fetch debug file (local dirs first, then debuginfod) and create resolver
        let resolver = fetch_debug_file(
            module_path,
            &self.local_debug_dirs,
            self.debuginfod_client.as_ref(),
        )
        .and_then(|debug_path| create_dual_resolver(module_path, &debug_path))
        .map(Rc::new);

        self.dual_resolver_cache
            .insert(module_path.clone(), resolver.clone());

        resolver
    }

    /// Symbolize a single address using `DualResolver`, returning `NativeSymbols` directly.
    #[cfg(all(target_os = "linux", feature = "debuginfod"))]
    fn symbolize_single_with_resolver(
        &self,
        resolver: &DualResolver,
        virt_offset: u64,
        module_rc: &Rc<str>,
        is_python_runtime: bool,
    ) -> Vec<NativeSymbol> {
        let opts = FindSymOpts::CodeInfoAndInlined;

        let Ok(Ok(resolved_sym)) = resolver.find_sym(virt_offset, &opts) else {
            return Vec::new();
        };

        let mut symbols = Vec::new();

        if self.include_inlines {
            for inlined in resolved_sym.inlined.iter().rev() {
                symbols.push(build_native_symbol(
                    &inlined.name,
                    inlined.code_info.as_ref(),
                    module_rc,
                    0,
                    is_python_runtime,
                ));
            }
        }

        symbols.push(build_native_symbol(
            resolved_sym.name,
            resolved_sym.code_info.as_deref(),
            module_rc,
            0,
            is_python_runtime,
        ));

        symbols
    }

    /// Symbolize a module using `Source::Elf` (standard blazesym path).
    ///
    /// All offsets are SVMAs, so we always use `Input::VirtOffset`.
    #[cfg(target_os = "linux")]
    fn symbolize_module(
        &mut self,
        src: &Source<'_>,
        entries: &[(usize, u64, u64)],
        module_rc: &Rc<str>,
        is_python_runtime: bool,
        results: &mut [SymbolsRc],
        empty: &SymbolsRc,
    ) {
        let svmas: Vec<u64> = entries.iter().map(|(_, _, svma)| *svma).collect();

        match self.symbolizer.symbolize(src, Input::VirtOffset(&svmas)) {
            Ok(syms) => {
                for (i, symbolized) in syms.iter().enumerate() {
                    let (idx, addr, _) = entries[i];
                    let mut symbols = Vec::new();

                    if let Some(sym) = symbolized.as_sym() {
                        if self.include_inlines && !sym.inlined.is_empty() {
                            for inlined in sym.inlined.iter().rev() {
                                symbols.push(build_native_symbol(
                                    &inlined.name,
                                    inlined.code_info.as_ref(),
                                    module_rc,
                                    0,
                                    is_python_runtime,
                                ));
                            }
                        }

                        symbols.push(build_native_symbol(
                            &sym.name,
                            sym.code_info.as_deref(),
                            module_rc,
                            sym.offset as u64,
                            is_python_runtime,
                        ));
                    }

                    let symbols_rc = Rc::new(symbols);
                    self.cache.insert(addr, Rc::clone(&symbols_rc));
                    results[idx] = symbols_rc;
                }
            }
            Err(e) => {
                tracing::debug!(name: "Symbolization failed", "Symbolization failed: {}", e);
                for (_, addr, _) in entries {
                    self.cache.insert(*addr, Rc::clone(empty));
                }
            }
        }
    }

    /// Symbolize a batch of addresses (macOS implementation using object crate).
    ///
    /// # Errors
    /// Returns an error if symbolization fails.
    #[cfg(target_os = "macos")]
    #[tracing::instrument(name = "Batch symbolize addresses", level = "debug", skip(self, addrs), fields(addr_count = addrs.len()))]
    pub fn symbolize_batch(&mut self, addrs: &[u64]) -> Vec<SymbolsRc> {
        if addrs.is_empty() {
            return Vec::new();
        }

        let empty: SymbolsRc = Rc::new(Vec::new());
        let mut results: Vec<SymbolsRc> = vec![Rc::clone(&empty); addrs.len()];

        for (idx, &addr) in addrs.iter().enumerate() {
            if let Some(cached) = self.cache.get(&addr) {
                results[idx] = Rc::clone(cached);
                continue;
            }

            // Find module containing this address
            let module_info = self.modules.iter().find(|m| m.avma_range.contains(&addr));
            let Some(module) = module_info else {
                self.cache.insert(addr, Rc::clone(&empty));
                continue;
            };

            let relative_addr = addr - module.base_avma;
            let path = module.path.clone();
            let is_python_runtime = module.is_python_runtime;
            let module_rc: Rc<str> = path.to_string_lossy().into_owned().into();

            if !self.symbol_tables.contains_key(&path) {
                let sym_table = load_symbols_from_file(&path);
                self.symbol_tables.insert(path.clone(), sym_table);
            }

            let mut symbols = Vec::new();
            if let Some(sym_table) = self.symbol_tables.get(&path) {
                if let Some(name) = sym_table.lookup(relative_addr) {
                    let is_eval = is_eval_frame(name);
                    symbols.push(NativeSymbol {
                        name: name.into(),
                        file: None,
                        line: None,
                        module: Rc::clone(&module_rc),
                        offset: relative_addr,
                        is_eval_frame: is_eval,
                        should_ignore: is_python_runtime,
                    });
                }
            }

            let symbols_rc = Rc::new(symbols);
            self.cache.insert(addr, Rc::clone(&symbols_rc));
            results[idx] = symbols_rc;
        }

        results
    }
}

/// Collect text symbols from an iterator into a symbol table.
///
/// Shared by `load_symbols_from_file` to avoid duplicating the loop
/// over `obj.symbols()` and `obj.dynamic_symbols()`.
#[cfg(target_os = "macos")]
fn collect_text_symbols<'a>(
    symbols: impl Iterator<Item = object::Symbol<'a, 'a>>,
    image_base: u64,
    table: &mut SymbolTable,
) {
    use object::{ObjectSymbol, SymbolKind};

    for symbol in symbols {
        if symbol.address() == 0 || symbol.kind() != SymbolKind::Text {
            continue;
        }
        if let Ok(name) = symbol.name() {
            let name = name.strip_prefix('_').unwrap_or(name);
            let rel_addr = symbol.address().saturating_sub(image_base);
            table.add_symbol(rel_addr, name.to_string());
        }
    }
}

/// Load symbols from a file, handling both regular Mach-O and fat (universal) binaries.
#[cfg(target_os = "macos")]
fn load_symbols_from_file(path: &PathBuf) -> SymbolTable {
    use object::{FileKind, Object};

    let mut sym_table = SymbolTable::new();

    let data = match std::fs::read(path) {
        Ok(d) => d,
        Err(e) => {
            tracing::debug!(name: "Binary read failed", "Failed to read {}: {}", path.display(), e);
            return sym_table;
        }
    };

    // Detect file kind to handle fat binaries
    let kind = match FileKind::parse(&*data) {
        Ok(k) => k,
        Err(e) => {
            tracing::debug!(name: "File kind detection failed", "Failed to detect file kind for {}: {}", path.display(), e);
            return sym_table;
        }
    };

    let obj_data: &[u8] = match kind {
        FileKind::MachOFat32 | FileKind::MachOFat64 => {
            // Fat binary - extract the native architecture slice
            if let Some(slice) = extract_native_arch_from_fat(&data) {
                slice
            } else {
                tracing::debug!(name: "Fat binary arch mismatch", "No matching architecture in fat binary: {}", path.display());
                return sym_table;
            }
        }
        _ => &data,
    };

    match object::File::parse(obj_data) {
        Ok(obj) => {
            let image_base = get_image_base(&obj);

            collect_text_symbols(obj.symbols(), image_base, &mut sym_table);
            collect_text_symbols(obj.dynamic_symbols(), image_base, &mut sym_table);

            sym_table.sort();
            tracing::debug!(
                name: "Symbols loaded",
                "Loaded {} symbols from {} (image_base=0x{:x})",
                sym_table.symbols.len(),
                path.display(),
                image_base
            );
            // Log first few symbols for debugging
            for (i, (addr, name)) in sym_table.symbols.iter().take(5).enumerate() {
                tracing::trace!(name: "Symbol entry", "  Symbol {}: 0x{:x} {}", i, addr, name);
            }
        }
        Err(e) => {
            tracing::debug!(name: "ELF parse failed", "Failed to parse {}: {}", path.display(), e);
        }
    }

    sym_table
}

/// Extract the native architecture slice from a fat (universal) binary.
#[cfg(target_os = "macos")]
// 64-bit platform: Mach-O u64 offset/size fits in usize
fn extract_native_arch_from_fat(data: &[u8]) -> Option<&[u8]> {
    use object::macho;
    use object::read::macho::{FatArch, MachOFatFile32, MachOFatFile64};

    #[cfg(target_arch = "aarch64")]
    const TARGET_CPU: u32 = macho::CPU_TYPE_ARM64;
    #[cfg(target_arch = "x86_64")]
    const TARGET_CPU: u32 = macho::CPU_TYPE_X86_64;

    // Try 64-bit fat header first (more common on modern macOS)
    if let Ok(fat) = MachOFatFile64::parse(data) {
        for arch in fat.arches() {
            if arch.cputype() == TARGET_CPU {
                let offset = arch.offset() as usize;
                let size = arch.size() as usize;
                if offset + size <= data.len() {
                    return Some(&data[offset..offset + size]);
                }
            }
        }
    }

    // Try 32-bit fat header
    if let Ok(fat) = MachOFatFile32::parse(data) {
        for arch in fat.arches() {
            if arch.cputype() == TARGET_CPU {
                let offset = arch.offset() as usize;
                let size = arch.size() as usize;
                if offset + size <= data.len() {
                    return Some(&data[offset..offset + size]);
                }
            }
        }
    }

    None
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

    #[cfg(target_os = "macos")]
    #[test]
    fn test_symbol_table_lookup() {
        let mut table = SymbolTable::new();
        table.add_symbol(0x1000, "func_a".to_string());
        table.add_symbol(0x2000, "func_b".to_string());
        table.add_symbol(0x3000, "func_c".to_string());
        table.sort();

        // Exact match
        assert_eq!(table.lookup(0x1000), Some("func_a"));

        // Within func_a's range
        assert_eq!(table.lookup(0x1500), Some("func_a"));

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

    // ── is_python_runtime_module tests ──────────────────────────────────

    #[test]
    fn test_python_runtime_libpython_shared_lib() {
        assert!(is_python_runtime_module("/usr/lib/libpython3.13.so.1.0"));
        assert!(is_python_runtime_module("/usr/lib/libpython3.so"));
        assert!(is_python_runtime_module("/usr/lib/libpython3.13.so"));
        assert!(is_python_runtime_module("libpython3.13.so.1.0"));
        assert!(is_python_runtime_module(
            "/opt/python/3.15/lib/libpython3.15.so.1.0"
        ));
    }

    #[test]
    fn test_python_runtime_python_binary() {
        assert!(is_python_runtime_module("/usr/bin/python3"));
        assert!(is_python_runtime_module("/usr/bin/python3.13"));
        assert!(is_python_runtime_module("/usr/bin/python"));
        assert!(is_python_runtime_module("python3"));
        assert!(is_python_runtime_module("python3.15"));
        assert!(is_python_runtime_module("python"));
    }

    #[test]
    fn test_cpython_extensions_not_hidden() {
        // C extensions use the .cpython-XXX convention — these must NOT be hidden
        assert!(!is_python_runtime_module(
            "/usr/lib/python3.13/lib-dynload/_ctypes.cpython-313-aarch64-linux-gnu.so"
        ));
        assert!(!is_python_runtime_module(
            "_multiarray_umath.cpython-315-x86_64-linux-gnu.so"
        ));
        assert!(!is_python_runtime_module(
            "/home/user/.venv/lib/python3.13/site-packages/numpy/core/_multiarray_umath.cpython-313-x86_64-linux-gnu.so"
        ));
        assert!(!is_python_runtime_module(
            "_ssl.cpython-313-x86_64-linux-gnu.so"
        ));
        assert!(!is_python_runtime_module(
            "/usr/lib/python3.13/lib-dynload/_hashlib.cpython-313-aarch64-linux-gnu.so"
        ));
        assert!(!is_python_runtime_module(
            "_blake2.cpython-313-aarch64-linux-gnu.so"
        ));
    }

    #[test]
    fn test_non_python_libraries_not_hidden() {
        assert!(!is_python_runtime_module("/usr/lib/libc.so.6"));
        assert!(!is_python_runtime_module("/usr/lib/libstdc++.so.6"));
        assert!(!is_python_runtime_module("/usr/lib/libm.so.6"));
        assert!(!is_python_runtime_module("/usr/lib/libz.so.1"));
        assert!(!is_python_runtime_module("libc.so.6"));
        assert!(!is_python_runtime_module("/usr/lib/libssl.so.3"));
        assert!(!is_python_runtime_module("/usr/lib/libffi.so.8.2.0"));
        assert!(!is_python_runtime_module("/usr/lib/libpython_embedder.so"));
        assert!(!is_python_runtime_module("/usr/lib/libpython_plugin.so.1"));
    }

    #[test]
    fn test_edge_cases() {
        // Bare module name (no path)
        assert!(is_python_runtime_module("libpython3.13.so"));
        assert!(is_python_runtime_module("python3"));

        // Should not match things that just happen to end with "python"
        assert!(!is_python_runtime_module("/usr/bin/bpython"));
        assert!(!is_python_runtime_module("/usr/bin/ipython"));
        assert!(!is_python_runtime_module("/usr/bin/python3-config"));
        assert!(!is_python_runtime_module("/usr/bin/pythonw"));
        assert!(!is_python_runtime_module("/usr/bin/python311d"));
        assert!(!is_python_runtime_module("python3.13m"));
        assert!(!is_python_runtime_module("python.3"));

        // Empty / weird
        assert!(!is_python_runtime_module(""));
        assert!(!is_python_runtime_module("/"));
    }
}
