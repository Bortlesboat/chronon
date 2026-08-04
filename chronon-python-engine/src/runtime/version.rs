//! Python Version/Runtime Detection and Behavior Dispatch.

use crate::objects::remote::{RemoteInterpreterFrame, RemoteThreadState};
use crate::offsets::{PyDebugOffsets, PY_TAG_BITS};
use crate::types::address::{CodeObjectAddr, ThreadStateAddr};
use crate::types::tlbc::TLBCIndex;
use chronon_process::Result;

/// Python runtime variant - detected ONCE at initialization.
///
/// This enum encodes the behavioral differences between Python versions.
/// Exhaustiveness checking ensures all versions are handled when adding new
/// versions of Python.
///
/// The variant is determined when the remote unwinder is created and never changes,
/// allowing the branch predictor to optimize all subsequent dispatch.
#[derive(Clone, Copy)]
pub enum PythonRuntime {
    /// Standard GIL-based Python 3.13
    Gil313,
    /// Free-threaded Python 3.13 (experimental nogil)
    FreeThreaded313,
    /// Standard GIL-based Python 3.14+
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
    pub fn get_tlbc_index(self, frame: &RemoteInterpreterFrame) -> Result<TLBCIndex> {
        Ok(match self {
            Self::FreeThreaded314Plus => TLBCIndex::new(frame.tlbc_index()?),
            Self::Gil313 | Self::Gil314Plus | Self::FreeThreaded313 => TLBCIndex::main(),
        })
    }

    /// Determine whether a thread holds the GIL or is active in a free-threaded runtime.
    #[inline]
    pub fn thread_has_gil(
        self,
        thread: &RemoteThreadState,
        thread_address: ThreadStateAddr,
        gil_holder: ThreadStateAddr,
    ) -> Result<bool> {
        if self.is_free_threaded() {
            thread.status_active()
        } else {
            Ok(thread
                .holds_gil()?
                .unwrap_or_else(|| !gil_holder.is_null() && thread_address == gil_holder))
        }
    }

    /// Should we check TLBC generation for cache invalidation?
    ///
    /// Only relevant for free-threaded builds where the TLBC generation
    /// offset is available in the interpreter state.
    #[inline]
    #[must_use]
    pub(crate) fn should_check_tlbc_generation(self, offsets: &PyDebugOffsets) -> bool {
        self.is_free_threaded() && offsets.interpreter_state.tlbc_generation.is_some()
    }
}

impl std::fmt::Display for PythonRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Gil313 => "Python 3.13 (GIL)",
            Self::FreeThreaded313 => "Python 3.13t (free-threaded)",
            Self::Gil314Plus => "Python 3.14+ (GIL)",
            Self::FreeThreaded314Plus => "Python 3.14t+ (free-threaded)",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::constants::{SIZEOF_INTERP_FRAME, SIZEOF_THREAD_STATE};
    use crate::objects::remote::{RemoteInterpreterFrame, RemoteThreadStateReadSpec};
    use chronon_process::StructOffset;

    #[test]
    fn test_is_free_threaded() {
        // GIVEN / WHEN / THEN
        assert!(!PythonRuntime::Gil313.is_free_threaded());
        assert!(PythonRuntime::FreeThreaded313.is_free_threaded());
        assert!(!PythonRuntime::Gil314Plus.is_free_threaded());
        assert!(PythonRuntime::FreeThreaded314Plus.is_free_threaded());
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

    #[test]
    fn only_free_threaded_314_uses_the_frame_tlbc_index() -> chronon_process::Result<()> {
        let mut offsets = crate::offsets::test_offsets();
        offsets.interpreter_frame.tlbc_index = Some(StructOffset::new(24));
        let mut buffer = [0; SIZEOF_INTERP_FRAME];
        buffer[24..28].copy_from_slice(&7_i32.to_ne_bytes());
        let frame = RemoteInterpreterFrame::from_buffer(buffer, &offsets);

        assert_eq!(
            PythonRuntime::FreeThreaded314Plus.get_tlbc_index(&frame)?,
            TLBCIndex::new(7)
        );
        for runtime in [
            PythonRuntime::Gil313,
            PythonRuntime::FreeThreaded313,
            PythonRuntime::Gil314Plus,
        ] {
            assert_eq!(runtime.get_tlbc_index(&frame)?, TLBCIndex::main());
        }
        Ok(())
    }

    #[test]
    fn thread_has_gil_dispatches_by_runtime_layout() -> chronon_process::Result<()> {
        let thread_addr = ThreadStateAddr::new(0x1000);
        let mut offsets = crate::offsets::test_offsets();
        offsets.thread_state.size = crate::offsets::RemoteStructSize::try_new(SIZEOF_THREAD_STATE)
            .expect("nonzero thread-state size");
        offsets.thread_state.status = Some(StructOffset::new(4));
        let mut buffer = [0; SIZEOF_THREAD_STATE];
        buffer[4..8].copy_from_slice(&(1_u32 << 4).to_ne_bytes());
        let thread = RemoteThreadStateReadSpec::new(&offsets)?.parse_array(buffer);
        assert!(PythonRuntime::FreeThreaded314Plus.thread_has_gil(
            &thread,
            thread_addr,
            ThreadStateAddr::NULL
        )?);
        assert!(PythonRuntime::Gil314Plus.thread_has_gil(&thread, thread_addr, thread_addr)?);

        offsets.thread_state.holds_gil = Some(StructOffset::new(8));
        buffer[8..12].copy_from_slice(&1_i32.to_ne_bytes());
        let thread = RemoteThreadStateReadSpec::new(&offsets)?.parse_array(buffer);
        assert!(PythonRuntime::Gil314Plus.thread_has_gil(
            &thread,
            thread_addr,
            ThreadStateAddr::NULL
        )?);
        Ok(())
    }
}
