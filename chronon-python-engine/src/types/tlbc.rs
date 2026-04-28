//! Thread-Local Bytecode (TLBC) index type.

/// Type-safe wrapper for TLBC (Thread-Local Bytecode) index.
///
/// In free-threaded Python, each thread can have its own copy of bytecode for
/// a code object. The TLBC index identifies which thread-local copy to use.
/// A value of 0 means use the main (shared) bytecode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct TLBCIndex(i32);

impl TLBCIndex {
    #[inline]
    #[must_use]
    pub const fn new(value: i32) -> Self {
        Self(value)
    }

    #[inline]
    #[must_use]
    pub const fn main() -> Self {
        Self(0)
    }

    #[inline]
    #[must_use]
    pub const fn as_i32(self) -> i32 {
        self.0
    }

    /// Saturates at 0 for negative values (needed because indices can be -1 for "use main").
    #[inline]
    #[must_use]
    pub const fn as_usize(self) -> usize {
        if self.0 > 0 {
            self.0 as usize
        } else {
            0
        }
    }

    #[inline]
    #[must_use]
    pub const fn is_thread_local(self) -> bool {
        self.0 > 0
    }

    #[inline]
    #[must_use]
    pub const fn is_main(self) -> bool {
        self.0 <= 0
    }
}

impl From<i32> for TLBCIndex {
    fn from(value: i32) -> Self {
        Self(value)
    }
}

impl From<usize> for TLBCIndex {
    fn from(val: usize) -> Self {
        debug_assert!(
            i32::try_from(val).is_ok(),
            "TLBCIndex value {val} exceeds i32::MAX"
        );
        // Debug-asserted above that val fits in i32
        Self(val as i32)
    }
}

impl PartialOrd for TLBCIndex {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TLBCIndex {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.cmp(&other.0)
    }
}

impl std::fmt::Display for TLBCIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0 <= 0 {
            write!(f, "main")
        } else {
            write!(f, "tlbc[{}]", self.0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tlbc_index_from_usize() {
        // GIVEN
        let val = 5usize;

        // WHEN
        let idx = TLBCIndex::from(val);

        // THEN
        assert_eq!(idx.as_i32(), 5);
        assert!(idx.is_thread_local());
    }

    #[test]
    fn test_tlbc_index_from_usize_zero() {
        // GIVEN
        let val = 0usize;

        // WHEN
        let idx = TLBCIndex::from(val);

        // THEN
        assert_eq!(idx.as_i32(), 0);
        assert!(idx.is_main());
    }

    #[test]
    fn test_tlbc_index_ord() {
        // GIVEN
        let a = TLBCIndex::new(1);
        let b = TLBCIndex::new(5);
        let c = TLBCIndex::new(-1);

        // WHEN / THEN
        assert_eq!(a.cmp(&b), std::cmp::Ordering::Less);
        assert_eq!(a.cmp(&a), std::cmp::Ordering::Equal);
        assert_eq!(c.cmp(&a), std::cmp::Ordering::Less);
        assert_eq!(c.cmp(&b), std::cmp::Ordering::Less);
    }

    #[test]
    fn test_tlbc_index_partial_ord() {
        // GIVEN
        let a = TLBCIndex::new(1);
        let b = TLBCIndex::new(5);

        // WHEN / THEN
        assert_eq!(a.partial_cmp(&b), Some(std::cmp::Ordering::Less));
        assert_eq!(b.partial_cmp(&a), Some(std::cmp::Ordering::Greater));
        assert_eq!(a.partial_cmp(&a), Some(std::cmp::Ordering::Equal));
    }
}
