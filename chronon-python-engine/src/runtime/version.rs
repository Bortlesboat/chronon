//! Python Version/Runtime Detection and Behavior Dispatch.

use crate::objects::remote::{RemoteInterpreterFrame, RemoteThreadState};
use crate::offsets::{PyDebugOffsets, PY_TAG_BITS};
use crate::types::address::CodeObjectAddr;
use crate::types::tlbc::TLBCIndex;

/// Python runtime variant - detected ONCE at initialization.
///
/// This enum encodes the behavioral differences between Python versions.
/// Exhaustiveness checking ensures all versions are handled when adding new
/// versions of Python.
///
/// The variant is determined at `RemoteUnwinder::new()` and never changes,
/// allowing the branch predictor to optimize all subsequent dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PythonRuntime {
    /// Standard GIL-based Python 3.13
    Gil313,
    /// Free-threaded Python 3.13 (experimental nogil)
    FreeThreaded313,
    /// Standard GIL-based Python 3.14+
    #[default]
    Gil314Plus,
    /// Free-threaded Python 3.14+ (with full TLBC support)
    FreeThreaded314Plus,
}

impl PythonRuntime {
    /// Detect runtime variant from debug offsets.
    ///
    /// Called ONCE at `RemoteUnwinder` construction. The result is stored
    /// and used for all subsequent operations.
    #[must_use]
    pub fn from_debug_offsets(offsets: &PyDebugOffsets) -> Self {
        let minor = offsets.minor_version();
        let free_threaded = offsets.free_threaded != 0;

        match (minor, free_threaded) {
            (12, _) | (13, false) => Self::Gil313, // 3.12 fork behaves like 3.13 GIL
            (13, true) => Self::FreeThreaded313,
            (_, false) => Self::Gil314Plus,         // 3.14+ GIL
            (_, true) => Self::FreeThreaded314Plus, // 3.14+ free-threaded
        }
    }

    /// Is this a free-threaded (nogil) build?
    #[inline]
    #[must_use]
    pub const fn is_free_threaded(self) -> bool {
        matches!(self, Self::FreeThreaded313 | Self::FreeThreaded314Plus)
    }

    /// Does this version have TLBC (Thread-Local Bytecode Cache) support?
    ///
    /// TLBC is only available in free-threaded Python 3.14+.
    /// Python 3.13t exists but doesn't have the TLBC offset fields.
    #[inline]
    #[must_use]
    pub const fn has_tlbc(self) -> bool {
        matches!(self, Self::FreeThreaded314Plus)
    }

    /// Does this version have code generation tracking for cache invalidation?
    ///
    /// Added in Python 3.14 for both GIL and free-threaded builds.
    #[inline]
    #[must_use]
    pub const fn has_code_generation(self) -> bool {
        matches!(self, Self::Gil314Plus | Self::FreeThreaded314Plus)
    }

    /// Does this version use pointer tagging for code objects?
    ///
    /// Free-threaded builds tag code object pointers with an immortal flag
    /// in the low bits that must be cleared before dereferencing.
    #[inline]
    #[must_use]
    pub const fn has_pointer_tagging(self) -> bool {
        matches!(self, Self::FreeThreaded313 | Self::FreeThreaded314Plus)
    }

    /// Normalize a code object address by clearing tag bits.
    ///
    /// In free-threaded Python, code object pointers have low bits set as an
    /// immortal flag. This must be cleared to get the actual address.
    ///
    /// Hot path - but branch is 99.99% predicted after initialization warmup.
    #[inline]
    #[must_use]
    pub fn normalize_code_addr(self, addr: CodeObjectAddr) -> CodeObjectAddr {
        match self {
            Self::FreeThreaded313 | Self::FreeThreaded314Plus => {
                // Clear immortal tag bits (low 2 bits)
                addr.clear_low_bits(PY_TAG_BITS)
            }
            Self::Gil313 | Self::Gil314Plus => addr,
        }
    }

    /// Get the TLBC index from an interpreter frame.
    ///
    /// - Free-threaded 3.14+: Returns the frame's actual TLBC index
    /// - All other versions: Returns `TLBCIndex::main()` (index 0)
    #[inline]
    #[must_use]
    pub fn get_tlbc_index(self, frame: &RemoteInterpreterFrame) -> TLBCIndex {
        match self {
            Self::FreeThreaded314Plus => TLBCIndex::new(frame.tlbc_index()),
            Self::Gil313 | Self::Gil314Plus | Self::FreeThreaded313 => TLBCIndex::main(),
        }
    }

    /// Check if a thread is actively executing Python code.
    ///
    /// - Free-threaded: Uses `status.active` bit (multiple threads can be active)
    /// - GIL builds: Uses `holds_gil` flag (only one thread active at a time)
    #[inline]
    #[must_use]
    pub fn is_thread_active(self, ts: &RemoteThreadState) -> bool {
        match self {
            Self::FreeThreaded313 | Self::FreeThreaded314Plus => ts.status_active(),
            Self::Gil313 | Self::Gil314Plus => ts.holds_gil(),
        }
    }

    /// Should we check TLBC generation for cache invalidation?
    ///
    /// Only relevant for free-threaded builds where the TLBC generation
    /// offset is available in the interpreter state.
    #[inline]
    #[must_use]
    pub fn should_check_tlbc_generation(self, offsets: &PyDebugOffsets) -> bool {
        self.is_free_threaded() && offsets.interpreter_state.tlbc_generation != 0
    }

    /// Get a human-readable description of this runtime variant.
    #[must_use]
    pub fn description(self) -> &'static str {
        match self {
            Self::Gil313 => "Python 3.13 (GIL)",
            Self::FreeThreaded313 => "Python 3.13t (free-threaded)",
            Self::Gil314Plus => "Python 3.14+ (GIL)",
            Self::FreeThreaded314Plus => "Python 3.14t+ (free-threaded)",
        }
    }
}

impl std::fmt::Display for PythonRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.description())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_free_threaded() {
        // GIVEN / WHEN / THEN
        assert!(!PythonRuntime::Gil313.is_free_threaded());
        assert!(PythonRuntime::FreeThreaded313.is_free_threaded());
        assert!(!PythonRuntime::Gil314Plus.is_free_threaded());
        assert!(PythonRuntime::FreeThreaded314Plus.is_free_threaded());
    }

    #[test]
    fn test_has_tlbc() {
        // GIVEN / WHEN / THEN
        assert!(!PythonRuntime::Gil313.has_tlbc());
        assert!(!PythonRuntime::FreeThreaded313.has_tlbc());
        assert!(!PythonRuntime::Gil314Plus.has_tlbc());
        assert!(PythonRuntime::FreeThreaded314Plus.has_tlbc());
    }

    #[test]
    fn test_has_code_generation() {
        // GIVEN / WHEN / THEN
        assert!(!PythonRuntime::Gil313.has_code_generation());
        assert!(!PythonRuntime::FreeThreaded313.has_code_generation());
        assert!(PythonRuntime::Gil314Plus.has_code_generation());
        assert!(PythonRuntime::FreeThreaded314Plus.has_code_generation());
    }

    #[test]
    fn test_has_pointer_tagging() {
        // GIVEN / WHEN / THEN
        assert!(!PythonRuntime::Gil313.has_pointer_tagging());
        assert!(PythonRuntime::FreeThreaded313.has_pointer_tagging());
        assert!(!PythonRuntime::Gil314Plus.has_pointer_tagging());
        assert!(PythonRuntime::FreeThreaded314Plus.has_pointer_tagging());
    }

    #[test]
    fn test_normalize_code_addr() {
        // GIVEN
        let tagged_addr = CodeObjectAddr::new(0x7fff_1234_5679);
        let clean_addr = CodeObjectAddr::new(0x7fff_1234_5678);

        // WHEN / THEN
        // GIL builds return address unchanged
        assert_eq!(
            PythonRuntime::Gil313.normalize_code_addr(tagged_addr),
            tagged_addr
        );
        assert_eq!(
            PythonRuntime::Gil314Plus.normalize_code_addr(tagged_addr),
            tagged_addr
        );

        // WHEN / THEN
        // Free-threaded builds clear tag bits
        let normalized = PythonRuntime::FreeThreaded313.normalize_code_addr(tagged_addr);
        assert_eq!(normalized.as_usize() & 0b11, 0);

        let normalized = PythonRuntime::FreeThreaded314Plus.normalize_code_addr(tagged_addr);
        assert_eq!(normalized.as_usize() & 0b11, 0);

        // WHEN / THEN
        // Already-clean address is unchanged
        assert_eq!(
            PythonRuntime::FreeThreaded313.normalize_code_addr(clean_addr),
            clean_addr
        );
    }

    #[test]
    fn test_display() {
        // GIVEN / WHEN / THEN
        assert_eq!(format!("{}", PythonRuntime::Gil313), "Python 3.13 (GIL)");
        assert_eq!(
            format!("{}", PythonRuntime::FreeThreaded314Plus),
            "Python 3.14t+ (free-threaded)"
        );
    }
}
