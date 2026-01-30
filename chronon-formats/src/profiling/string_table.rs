//! String interning table.
//!
//! Provides O(1) amortized string interning with compact indices.

use rustc_hash::{FxBuildHasher, FxHashMap};
use std::rc::Rc;

/// Index into the string table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct StringId(u32);

impl StringId {
    /// Sentinel for invalid/uninitialized string ID.
    pub const INVALID: StringId = StringId(u32::MAX);

    /// Get the index into the string table.
    #[inline]
    #[must_use]
    pub fn index(self) -> usize {
        self.0 as usize
    }

    /// Check if this is the invalid sentinel.
    #[inline]
    #[must_use]
    pub fn is_invalid(self) -> bool {
        self.0 == u32::MAX
    }
}

impl std::fmt::Display for StringId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.is_invalid() {
            write!(f, "StringId(INVALID)")
        } else {
            write!(f, "StringId({})", self.0)
        }
    }
}

impl From<usize> for StringId {
    fn from(val: usize) -> Self {
        debug_assert!(val < usize::try_from(u32::MAX).expect("u32 fits in usize"));
        Self(u32::try_from(val).expect("string index must fit into u32"))
    }
}

/// String interning table.
///
/// Uses `FxHashMap` for fast lookup + Vec for O(1) index-to-string resolution.
pub struct StringTable {
    /// Map from string content to its index.
    map: FxHashMap<Box<str>, StringId>,
    /// Strings in insertion order (index -> string).
    strings: Vec<Box<str>>,
}

impl StringTable {
    /// Create a new string table with default capacity.
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(4096)
    }

    /// Create a new string table with the specified capacity.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            map: FxHashMap::with_capacity_and_hasher(capacity, FxBuildHasher),
            strings: Vec::with_capacity(capacity),
        }
    }

    /// Intern a string, returning its ID.
    ///
    /// If the string already exists, returns the existing ID (O(1)).
    /// Otherwise, stores the string and returns a new ID (O(1) amortized).
    ///
    /// # Panics
    /// Panics if the interned string count exceeds `u32::MAX`.
    #[inline]
    pub fn intern(&mut self, s: &str) -> StringId {
        if let Some(&id) = self.map.get(s) {
            return id;
        }
        let id = StringId(
            u32::try_from(self.strings.len()).expect("string table length must fit into u32"),
        );
        let boxed: Box<str> = s.into();
        self.map.insert(boxed.clone(), id);
        self.strings.push(boxed);
        id
    }

    /// Intern from Rc<str> (same as intern, just different input type).
    #[inline]
    pub fn intern_rc(&mut self, s: &Rc<str>) -> StringId {
        self.intern(s.as_ref())
    }

    #[inline]
    #[must_use]
    pub fn get(&self, id: StringId) -> Option<&str> {
        self.strings.get(id.index()).map(Box::as_ref)
    }

    /// Get string by ID, panicking if not found.
    #[inline]
    #[must_use]
    pub fn get_unchecked(&self, id: StringId) -> &str {
        &self.strings[id.index()]
    }

    /// Number of unique strings.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.strings.len()
    }

    /// Check if the table is empty.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.strings.is_empty()
    }

    /// Iterate over all strings with their IDs.
    ///
    /// # Panics
    /// Panics if any index cannot be represented as `u32`.
    pub fn iter(&self) -> impl Iterator<Item = (StringId, &str)> {
        self.strings.iter().enumerate().map(|(i, s)| {
            (
                StringId(u32::try_from(i).expect("string index must fit into u32")),
                s.as_ref(),
            )
        })
    }
}

impl Default for StringTable {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_intern_and_get() {
        let mut table = StringTable::new();

        let id1 = table.intern("hello");
        let id2 = table.intern("world");
        let id3 = table.intern("hello"); // duplicate

        assert_eq!(id1, id3); // same string -> same ID
        assert_ne!(id1, id2);

        assert_eq!(table.get(id1), Some("hello"));
        assert_eq!(table.get(id2), Some("world"));
    }

    #[test]
    fn test_invalid_id() {
        let table = StringTable::new();
        assert!(StringId::INVALID.is_invalid());
        assert_eq!(table.get(StringId::INVALID), None);
    }

    #[test]
    fn test_len() {
        let mut table = StringTable::new();
        assert_eq!(table.len(), 0);
        assert!(table.is_empty());

        table.intern("a");
        table.intern("b");
        table.intern("a"); // duplicate

        assert_eq!(table.len(), 2);
        assert!(!table.is_empty());
    }

    #[test]
    fn test_string_id_display() {
        let id = StringId::from(42usize);
        assert_eq!(format!("{id}"), "StringId(42)");
        assert_eq!(format!("{}", StringId::INVALID), "StringId(INVALID)");
    }

    #[test]
    fn test_string_id_from_usize() {
        let id = StringId::from(100usize);
        assert_eq!(id.index(), 100);
        assert!(!id.is_invalid());
    }
}
