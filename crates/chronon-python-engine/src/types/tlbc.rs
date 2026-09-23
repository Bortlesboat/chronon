//! Thread-Local Bytecode (TLBC) index type.

/// Type-safe wrapper for TLBC (Thread-Local Bytecode) index.
///
/// In free-threaded Python, each thread can have its own copy of bytecode for
/// a code object. The TLBC index identifies which thread-local copy to use.
/// A value of 0 means use the main (shared) bytecode.
#[derive(Debug, Clone, Copy, PartialEq)]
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
    use super::TLBCIndex;

    #[test]
    fn non_positive_indices_use_main_bytecode() {
        for value in [i32::MIN, -1, 0] {
            let index = TLBCIndex::new(value);
            assert!(!index.is_thread_local());
            assert_eq!(index.as_usize(), 0);
            assert_eq!(index.to_string(), "main");
        }
        assert_eq!(TLBCIndex::main(), TLBCIndex::new(0));
    }

    #[test]
    fn positive_indices_select_thread_local_bytecode() {
        for value in [1, 2, i32::MAX] {
            let index = TLBCIndex::new(value);
            assert!(index.is_thread_local());
            assert_eq!(index.as_usize(), value as usize);
            assert_eq!(index.to_string(), format!("tlbc[{value}]"));
        }
    }
}
