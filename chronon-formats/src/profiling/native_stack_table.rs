//! Native stack storage (raw PC sequences).
//!
//! Stores raw native PC sequences before symbolization.
//! Symbolization happens at finalization time.

use rustc_hash::{FxBuildHasher, FxHashMap, FxHashSet};
use std::hash::{Hash, Hasher};

/// Index into the native stack table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct NativeStackId(u32);

impl NativeStackId {
    /// Sentinel for "no native stack" / empty.
    pub const NONE: NativeStackId = NativeStackId(u32::MAX);

    /// Get the index into the native stack table.
    #[inline]
    #[must_use]
    pub fn index(self) -> usize {
        self.0 as usize
    }

    /// Check if this is the NONE sentinel.
    #[inline]
    #[must_use]
    pub fn is_none(self) -> bool {
        self.0 == u32::MAX
    }

    /// Create a new `NativeStackId` from a raw index.
    #[inline]
    pub(crate) fn new(index: usize) -> Self {
        debug_assert!(index < usize::try_from(u32::MAX).expect("u32 fits in usize"));
        NativeStackId(u32::try_from(index).expect("native stack index must fit into u32"))
    }
}

impl std::fmt::Display for NativeStackId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.is_none() {
            write!(f, "NativeStackId(NONE)")
        } else {
            write!(f, "NativeStackId({})", self.0)
        }
    }
}

impl From<usize> for NativeStackId {
    fn from(val: usize) -> Self {
        Self::new(val)
    }
}

/// Compute a hash for a slice of PCs.
#[inline]
fn hash_pc_slice(pcs: &[u64]) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    let mut hasher = DefaultHasher::new();
    pcs.hash(&mut hasher);
    hasher.finish()
}

/// Native stack table storing raw PC sequences.
///
/// During collection, native stacks are stored as raw PC sequences.
/// Symbolization is deferred to finalization time for batch processing.
pub struct NativeStackTable {
    /// Map from PC sequence hash to ID.
    /// Uses hash as key for fast lookup, with collision check.
    map: FxHashMap<u64, Vec<NativeStackId>>,
    /// Stored PC sequences.
    stacks: Vec<Vec<u64>>,
}

impl NativeStackTable {
    /// Create a new native stack table with default capacity.
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(2048)
    }

    /// Create a new native stack table with the specified capacity.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            map: FxHashMap::with_capacity_and_hasher(capacity, FxBuildHasher),
            stacks: Vec::with_capacity(capacity),
        }
    }

    /// Intern a native PC sequence.
    ///
    /// If the sequence already exists, returns the existing ID.
    /// Otherwise, stores the sequence and returns a new ID.
    #[inline]
    pub fn intern(&mut self, pcs: &[u64]) -> NativeStackId {
        if pcs.is_empty() {
            return NativeStackId::NONE;
        }

        let hash = hash_pc_slice(pcs);

        if let Some(candidates) = self.map.get(&hash) {
            for &id in candidates {
                if self.stacks[id.index()] == pcs {
                    return id;
                }
            }
        }

        let id = NativeStackId::new(self.stacks.len());
        self.stacks.push(pcs.to_vec());
        self.map.entry(hash).or_default().push(id);
        id
    }

    #[inline]
    #[must_use]
    pub fn get(&self, id: NativeStackId) -> Option<&[u64]> {
        self.stacks.get(id.index()).map(Vec::as_slice)
    }

    /// Collect all unique PCs across all stacks for batch symbolization.
    ///
    /// Returns deduplicated list of PCs.
    #[must_use]
    pub fn all_unique_pcs(&self) -> Vec<u64> {
        let mut seen = FxHashSet::<u64>::default();
        let mut result = Vec::new();

        for stack in &self.stacks {
            for &pc in stack {
                if seen.insert(pc) {
                    result.push(pc);
                }
            }
        }

        result
    }

    /// Number of unique native stacks.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.stacks.len()
    }

    /// Check if the table is empty.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.stacks.is_empty()
    }

    /// Total number of PCs stored (including duplicates across stacks).
    #[must_use]
    pub fn total_pcs(&self) -> usize {
        self.stacks.iter().map(Vec::len).sum()
    }

    /// Iterate over all native stacks with their IDs.
    pub fn iter(&self) -> impl Iterator<Item = (NativeStackId, &[u64])> {
        self.stacks
            .iter()
            .enumerate()
            .map(|(i, s)| (NativeStackId::new(i), s.as_slice()))
    }
}

impl Default for NativeStackTable {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_intern_empty() {
        let mut table = NativeStackTable::new();
        let id = table.intern(&[]);
        assert!(id.is_none());
    }

    #[test]
    fn test_intern_and_get() {
        let mut table = NativeStackTable::new();

        let pcs1 = [0x1000, 0x2000, 0x3000];
        let pcs2 = [0x4000, 0x5000];

        let id1 = table.intern(&pcs1);
        let id2 = table.intern(&pcs2);
        let id3 = table.intern(&pcs1); // duplicate

        assert_eq!(id1, id3);
        assert_ne!(id1, id2);
        assert_eq!(table.len(), 2);

        assert_eq!(table.get(id1), Some(pcs1.as_slice()));
        assert_eq!(table.get(id2), Some(pcs2.as_slice()));
    }

    #[test]
    fn test_all_unique_pcs() {
        let mut table = NativeStackTable::new();

        // Stack 1: [A, B, C]
        table.intern(&[0x1000, 0x2000, 0x3000]);
        // Stack 2: [B, C, D] - shares B, C
        table.intern(&[0x2000, 0x3000, 0x4000]);

        let unique = table.all_unique_pcs();
        assert_eq!(unique.len(), 4); // A, B, C, D
    }

    #[test]
    fn test_none_sentinel() {
        let table = NativeStackTable::new();
        assert!(NativeStackId::NONE.is_none());
        assert_eq!(table.get(NativeStackId::NONE), None);
    }

    #[test]
    fn test_native_stack_id_display() {
        let id = NativeStackId::from(42usize);
        assert_eq!(format!("{id}"), "NativeStackId(42)");
        assert_eq!(format!("{}", NativeStackId::NONE), "NativeStackId(NONE)");
    }

    #[test]
    fn test_native_stack_id_from_usize() {
        let id = NativeStackId::from(100usize);
        assert_eq!(id.index(), 100);
        assert!(!id.is_none());
    }
}
