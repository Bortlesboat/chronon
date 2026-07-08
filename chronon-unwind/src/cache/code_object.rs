//! Code object cache - avoids re-parsing immutable Python code objects.
//!
//! In `CPython`, every function, module, and class body compiles to a `PyCodeObject`
//! containing bytecode, function name, filename, and line number table. Code objects
//! are immutable - once created, they never change. Parsing a code object requires
//! multiple remote memory reads: the code object struct (~200 bytes), `co_filename`
//! and `co_qualname` (`PyUnicodeObject`, variable size), and `co_linetable` (`PyBytesObject`,
//! can be several KB). Since code objects don't change, we cache all this after the
//! first read.
//!
//! `CPython` maintains a global counter that increments whenever code objects are
//! created or destroyed. Rather than tracking individual code object lifetimes, we
//! clear the entire cache when this counter changes. In practice, generation changes
//! are rare during steady-state profiling - most happen at startup. Dynamic imports
//! or `exec()` during profiling will cause cache flushes, but the cache quickly
//! repopulates with hot code objects.

use rustc_hash::{FxBuildHasher, FxHashMap};
use std::rc::Rc;

use crate::types::LocationInfo;
use chronon_process::RemoteAddress;
use chronon_python_engine::CodeObjectAddr;

/// Default initial capacity for the code object cache.
pub const DEFAULT_CODE_OBJECT_CACHE_CAPACITY: usize = 256;

/// Default initial capacity for the location cache.
pub const DEFAULT_LOCATION_CACHE_CAPACITY: usize = 1024;

/// Cached metadata for a Python code object.
///
/// Uses `Rc<str>` and `Rc<[u8]>` for O(1) cloning - critical since this is cloned
/// on every cache hit in the hot path of stack unwinding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedCodeMetadata {
    pub func_name: Rc<str>,
    pub file_name: Rc<str>,
    pub basename_start: usize,
    pub first_lineno: i32,
    pub linetable: Rc<[u8]>,
    pub addr_code_adaptive: RemoteAddress,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodeObjectCacheStats {
    pub hits: u64,
    pub misses: u64,
    pub invalidations: u64,
}

/// Code object cache - stores parsed code object metadata by address.
///
/// Maps code object addresses to their immutable metadata (name, filename, line table).
/// The cache is invalidated wholesale when `CPython`'s generation counter changes rather
/// than tracking individual code object lifetimes.
///
/// Also caches location lookups (`code_addr`, `bytecode_offset`) -> `LocationInfo` to avoid
/// re-parsing linetables for the same bytecode position.
pub struct CodeObjectCache {
    entries: FxHashMap<CodeObjectAddr, CachedCodeMetadata>,
    /// Cache for (`code_addr`, `bytecode_offset`) -> `LocationInfo`
    /// Avoids re-parsing linetable for the same bytecode position
    location_cache: FxHashMap<(CodeObjectAddr, usize), LocationInfo>,
    generation: u64,
    stats: CodeObjectCacheStats,
}

impl CodeObjectCache {
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_CODE_OBJECT_CACHE_CAPACITY)
    }

    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: FxHashMap::with_capacity_and_hasher(capacity, FxBuildHasher),
            location_cache: FxHashMap::with_capacity_and_hasher(
                DEFAULT_LOCATION_CACHE_CAPACITY,
                FxBuildHasher,
            ),
            generation: 0,
            stats: CodeObjectCacheStats::default(),
        }
    }

    /// Get cached location info for (`code_addr`, `bytecode_offset`)
    #[inline]
    #[must_use]
    pub fn get_location(
        &self,
        code_addr: CodeObjectAddr,
        bytecode_offset: usize,
    ) -> Option<&LocationInfo> {
        self.location_cache.get(&(code_addr, bytecode_offset))
    }

    /// Cache location info for (`code_addr`, `bytecode_offset`)
    #[inline]
    pub fn insert_location(
        &mut self,
        code_addr: CodeObjectAddr,
        bytecode_offset: usize,
        info: LocationInfo,
    ) {
        self.location_cache
            .insert((code_addr, bytecode_offset), info);
    }

    #[must_use]
    pub fn stats(&self) -> &CodeObjectCacheStats {
        &self.stats
    }

    pub fn stats_mut(&mut self) -> &mut CodeObjectCacheStats {
        &mut self.stats
    }

    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Clears cache if generation changed to prevent using stale code object pointers.
    pub fn check_generation(&mut self, new_generation: u64) -> bool {
        if new_generation == self.generation {
            false
        } else {
            self.generation = new_generation;
            self.entries.clear();
            self.location_cache.clear();
            self.stats.invalidations += 1;
            true
        }
    }

    pub fn get(&mut self, address: CodeObjectAddr) -> Option<&CachedCodeMetadata> {
        match self.entries.get(&address) {
            Some(entry) => {
                self.stats.hits += 1;
                Some(entry)
            }
            None => {
                self.stats.misses += 1;
                None
            }
        }
    }

    pub fn insert(&mut self, address: CodeObjectAddr, metadata: CachedCodeMetadata) {
        self.entries.insert(address, metadata);
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.location_cache.clear();
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[must_use]
    pub fn contains(&self, address: CodeObjectAddr) -> bool {
        self.entries.contains_key(&address)
    }
}

impl Default for CodeObjectCache {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code_addr(value: usize) -> CodeObjectAddr {
        CodeObjectAddr::new(value)
    }

    fn make_metadata(name: &str) -> CachedCodeMetadata {
        CachedCodeMetadata {
            func_name: name.into(),
            file_name: "test.py".into(),
            basename_start: 0,
            first_lineno: 1,
            linetable: Rc::from([]),
            addr_code_adaptive: RemoteAddress::NULL,
        }
    }

    #[test]
    fn test_insert_and_get() {
        let mut cache = CodeObjectCache::new();
        cache.insert(code_addr(0x1000), make_metadata("foo"));

        assert_eq!(cache.len(), 1);
        assert!(cache.contains(code_addr(0x1000)));

        let meta = cache.get(code_addr(0x1000)).unwrap();
        assert_eq!(meta, &make_metadata("foo"));

        assert_eq!(cache.stats().hits, 1);
        assert_eq!(cache.stats().misses, 0);
    }

    #[test]
    fn test_miss() {
        let mut cache = CodeObjectCache::new();
        assert!(cache.get(code_addr(0x1000)).is_none());
        assert_eq!(cache.stats().misses, 1);
    }

    #[test]
    fn test_generation_invalidation() {
        let mut cache = CodeObjectCache::new();
        cache.insert(code_addr(0x1000), make_metadata("foo"));
        cache.insert(code_addr(0x2000), make_metadata("bar"));

        assert_eq!(cache.len(), 2);

        assert!(!cache.check_generation(0));
        assert_eq!(cache.len(), 2);

        assert!(cache.check_generation(1));
        assert!(cache.is_empty());
        assert_eq!(cache.generation(), 1);
        assert_eq!(cache.stats().invalidations, 1);
    }
}
