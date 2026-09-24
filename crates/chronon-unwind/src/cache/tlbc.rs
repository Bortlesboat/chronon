//! TLBC (Thread-Local Bytecode) cache for free-threaded Python (3.13+ nogil).
//!
//! Traditional `CPython` uses a Global Interpreter Lock (GIL) ensuring only one thread
//! executes Python bytecode at a time. Python 3.13 introduces free-threaded builds
//! where the GIL is disabled, allowing true parallel execution. Without the GIL,
//! multiple threads can execute the same function simultaneously, but `CPython`'s
//! bytecode contains inline caches that get mutated during execution. To avoid data
//! races, free-threaded Python gives each thread its own copy of a function's bytecode
//! via a `co_tlbc` array: `co_tlbc[thread_index] -> bytecode_ptr`.
//!
//! To read a frame's current line number, we need the bytecode address. For free-
//! threaded Python, this means reading the thread's TLBC index, then indexing into
//! the code object's `co_tlbc` array. Since `co_tlbc` arrays are immutable once populated
//! for a given thread, we cache them.
//!
//! `CPython` tracks a TLBC generation counter that increments when threads are created
//! or destroyed. Thread indices can be reused after thread exit, so we invalidate
//! the cache when the generation changes to avoid reading stale bytecode pointers.

use std::collections::HashMap;

use chronon_process::RemoteAddress;
use chronon_python_engine::{CodeObjectAddr, TLBCIndex};

/// Maximum TLBC array size to prevent unbounded memory reads from malformed data.
pub(crate) const MAX_TLBC_SIZE: usize = 2048;

/// Default initial capacity for the TLBC cache.
const DEFAULT_TLBC_CACHE_CAPACITY: usize = 128;

/// Cached TLBC array for a single code object.
pub(crate) struct TLBCCacheEntry {
    /// Array of bytecode addresses (one per thread index).
    pub(crate) tlbc_array: Vec<RemoteAddress>,
    pub(crate) generation: u32,
}

impl TLBCCacheEntry {
    /// Looks up bytecode address for a thread's TLBC index (NULL entries mean unallocated).
    #[must_use]
    pub(crate) fn get(&self, tlbc_index: TLBCIndex) -> Option<RemoteAddress> {
        let index = tlbc_index.as_usize();
        if index < self.tlbc_array.len() {
            let addr = self.tlbc_array[index];
            if !addr.is_null() {
                return Some(addr);
            }
        }
        None
    }
}

#[derive(Default)]
/// Lookup and invalidation counters for the per-thread bytecode cache.
pub struct TLBCCacheStats {
    /// Lookups served by a current entry.
    pub hits: u64,
    /// Lookups with no entry.
    pub misses: u64,
    /// Full-cache generation changes.
    pub invalidations: u64,
    /// Entries removed because their own generation was stale.
    pub stale_removals: u64,
}

/// TLBC cache - stores `co_tlbc` arrays by code object address.
///
/// Maps code object addresses to their TLBC arrays (thread index -> bytecode pointer).
/// Only used for free-threaded Python builds (3.13+ with --disable-gil).
///
/// Uses `CodeObjectAddr` keys for type safety to prevent mixing with frame addresses.
pub(crate) struct TLBCCache {
    entries: HashMap<CodeObjectAddr, TLBCCacheEntry>,
    generation: u32,
    stats: TLBCCacheStats,
}

impl TLBCCache {
    #[must_use]
    pub(crate) fn stats(&self) -> &TLBCCacheStats {
        &self.stats
    }

    #[must_use]
    pub(crate) fn generation(&self) -> u32 {
        self.generation
    }

    /// Clears cache if generation changed to prevent using stale thread indices.
    pub(crate) fn check_generation(&mut self, new_generation: u32) -> bool {
        if new_generation == self.generation {
            false
        } else {
            self.generation = new_generation;
            self.clear();
            true
        }
    }

    /// Exchange cached contents while keeping each cache's cumulative statistics.
    pub(crate) fn swap_contents(&mut self, other: &mut Self) {
        std::mem::swap(self, other);
        std::mem::swap(&mut self.stats, &mut other.stats);
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.stats.invalidations += 1;
    }

    /// Looks up cached TLBC array, removing stale entries (generation mismatch).
    pub(crate) fn get(
        &mut self,
        code_addr: CodeObjectAddr,
        current_generation: u32,
    ) -> Option<&TLBCCacheEntry> {
        // Stale entries must be removed immediately since thread indices may be reused.
        let is_stale = self
            .entries
            .get(&code_addr)
            .is_some_and(|e| e.generation != current_generation);
        if is_stale {
            self.entries.remove(&code_addr);
            self.stats.stale_removals += 1;
            return None;
        }
        if let Some(entry) = self.entries.get(&code_addr) {
            self.stats.hits += 1;
            return Some(entry);
        }
        self.stats.misses += 1;
        None
    }

    /// Inserts pre-read TLBC entry (avoids borrow conflicts when reading during lookup).
    pub(crate) fn insert(&mut self, code_addr: CodeObjectAddr, entry: TLBCCacheEntry) {
        self.entries.insert(code_addr, entry);
    }
}

impl Default for TLBCCache {
    fn default() -> Self {
        Self {
            entries: HashMap::with_capacity(DEFAULT_TLBC_CACHE_CAPACITY),
            generation: 0,
            stats: TLBCCacheStats::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Helper to create a `CodeObjectAddr` for testing.
    fn code_addr(val: usize) -> CodeObjectAddr {
        CodeObjectAddr::new(val)
    }

    /// Helper to create a `RemoteAddress` for testing.
    fn bytecode_addr(val: usize) -> RemoteAddress {
        RemoteAddress::new(val)
    }

    #[test]
    fn test_generation_invalidation() {
        let mut cache = TLBCCache::default();

        // Manually insert an entry for testing
        cache.entries.insert(
            code_addr(0x1000),
            TLBCCacheEntry {
                tlbc_array: vec![bytecode_addr(0x2000), bytecode_addr(0x3000)],
                generation: 0,
            },
        );

        assert_eq!(cache.entries.len(), 1);

        // Same generation - no invalidation
        assert!(!cache.check_generation(0));
        assert_eq!(cache.entries.len(), 1);

        // New generation - invalidates
        assert!(cache.check_generation(1));
        assert!(cache.entries.is_empty());
        assert_eq!(cache.generation, 1);
        assert_eq!(cache.stats().invalidations, 1);
    }

    #[test]
    fn test_get_stale_entry() {
        let mut cache = TLBCCache::default();

        // Insert entry with generation 0
        cache.entries.insert(
            code_addr(0x1000),
            TLBCCacheEntry {
                tlbc_array: vec![bytecode_addr(0x2000)],
                generation: 0,
            },
        );

        // Get with current generation 0 should work
        assert!(cache.get(code_addr(0x1000), 0).is_some());
        assert_eq!(cache.stats().hits, 1);
        assert_eq!(cache.stats().misses, 0);

        // Get with different generation should return None (stale)
        assert!(cache.get(code_addr(0x1000), 1).is_none());
        assert_eq!(cache.stats().stale_removals, 1);
        // Stale removal is NOT a miss - it's a separate category
        assert_eq!(cache.stats().misses, 0);
        // Stale entry should be actually removed from cache
        assert!(!cache.entries.contains_key(&code_addr(0x1000)));

        // Now a lookup for the same address is a true miss
        assert!(cache.get(code_addr(0x1000), 1).is_none());
        assert_eq!(cache.stats().misses, 1);
        assert_eq!(cache.stats().stale_removals, 1); // Still 1, not incremented
    }

    #[test]
    fn test_insert_and_get() {
        let mut cache = TLBCCache::default();

        let entry = TLBCCacheEntry {
            tlbc_array: vec![bytecode_addr(0x1000), bytecode_addr(0x2000)],
            generation: 0,
        };

        cache.insert(code_addr(0x5000), entry);

        let result = cache.get(code_addr(0x5000), 0);
        assert!(result.is_some());
        let entry = result.unwrap();
        assert_eq!(entry.tlbc_array.len(), 2);
        assert_eq!(entry.get(TLBCIndex::main()), Some(bytecode_addr(0x1000)));
        assert_eq!(entry.get(TLBCIndex::new(1)), Some(bytecode_addr(0x2000)));
        assert_eq!(entry.get(TLBCIndex::new(2)), None);
    }

    #[test]
    fn null_thread_local_entry_is_unallocated() {
        let entry = TLBCCacheEntry {
            tlbc_array: vec![bytecode_addr(0x1000), RemoteAddress::NULL],
            generation: 0,
        };

        assert_eq!(entry.get(TLBCIndex::new(1)), None);
    }
}
