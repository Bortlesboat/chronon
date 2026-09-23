//! Python Version/Runtime Detection and Behavior Dispatch.

use crate::objects::remote::{RemoteInterpreterFrame, RemoteThreadState};
use crate::offsets::PyDebugOffsets;
use crate::types::address::ThreadStateAddr;
use crate::types::tlbc::TLBCIndex;
use crate::Result;

/// Python runtime variant detected once at initialization.
///
/// This enum encodes the behavioral differences between Python builds. The
/// remaining version differences are carried by the debug offsets themselves.
/// The variant is stored when the remote unwinder is created and does not
/// change.
#[derive(Clone, Copy)]
pub enum PythonRuntime {
    /// GIL-based Python, including the patched 3.12 fork.
    Gil,
    /// Free-threaded (nogil) Python 3.13t+.
    FreeThreaded,
}

impl PythonRuntime {
    /// Detect runtime variant from debug offsets.
    ///
    /// Called ONCE at `RemoteUnwinder` construction. The result is stored
    /// and used for all subsequent operations.
    #[must_use]
    pub fn from_debug_offsets(offsets: &PyDebugOffsets) -> Self {
        // The patched 3.12 fork is treated as a GIL runtime whatever it reports.
        if offsets.free_threaded && offsets.minor_version() != 12 {
            Self::FreeThreaded
        } else {
            Self::Gil
        }
    }

    /// Is this a free-threaded (nogil) build?
    #[inline]
    #[must_use]
    pub const fn is_free_threaded(self) -> bool {
        matches!(self, Self::FreeThreaded)
    }

    /// Get the TLBC index from an interpreter frame.
    ///
    /// - Free-threaded: Returns the frame's actual TLBC index. 3.13t exports
    ///   no `tlbc_index` offset, so its frames read as index 0 (main).
    /// - GIL: Returns `TLBCIndex::main()` (index 0)
    #[inline]
    pub fn get_tlbc_index(self, frame: &RemoteInterpreterFrame) -> Result<TLBCIndex> {
        Ok(match self {
            Self::FreeThreaded => TLBCIndex::new(frame.tlbc_index()?),
            Self::Gil => TLBCIndex::main(),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::constants::{SIZEOF_INTERP_FRAME, SIZEOF_THREAD_STATE};
    use crate::objects::remote::{RemoteInterpreterFrame, RemoteThreadStateReadSpec};
    use chronon_process::StructOffset;

    #[test]
    fn test_from_debug_offsets() {
        // GIVEN
        let mut offsets = crate::offsets::test_offsets();
        for (minor, free_threaded, expected_free_threaded) in [
            (12, false, false),
            (12, true, false),
            (13, false, false),
            (13, true, true),
            (14, false, false),
            (14, true, true),
            (15, true, true),
        ] {
            offsets.version = crate::offsets::PyVersion::new(3, minor);
            offsets.free_threaded = free_threaded;

            // WHEN / THEN
            assert_eq!(
                PythonRuntime::from_debug_offsets(&offsets).is_free_threaded(),
                expected_free_threaded,
                "3.{minor} free_threaded={free_threaded}"
            );
        }
    }

    #[test]
    fn only_free_threaded_uses_the_frame_tlbc_index() -> crate::Result<()> {
        let mut offsets = crate::offsets::test_offsets();
        offsets.interpreter_frame.tlbc_index = Some(StructOffset::new(24));
        let mut buffer = [0; SIZEOF_INTERP_FRAME];
        buffer[24..28].copy_from_slice(&7_i32.to_ne_bytes());
        let frame = RemoteInterpreterFrame::from_buffer(buffer, &offsets);

        assert_eq!(
            PythonRuntime::FreeThreaded.get_tlbc_index(&frame)?,
            TLBCIndex::new(7)
        );
        assert_eq!(
            PythonRuntime::Gil.get_tlbc_index(&frame)?,
            TLBCIndex::main()
        );

        // 3.13t exports no frame TLBC index, so its frames use main bytecode.
        offsets.interpreter_frame.tlbc_index = None;
        let frame = RemoteInterpreterFrame::from_buffer(buffer, &offsets);
        assert_eq!(
            PythonRuntime::FreeThreaded.get_tlbc_index(&frame)?,
            TLBCIndex::main()
        );
        Ok(())
    }

    #[test]
    fn thread_has_gil_dispatches_by_runtime_layout() -> crate::Result<()> {
        let thread_addr = ThreadStateAddr::new(0x1000);
        let mut offsets = crate::offsets::test_offsets();
        offsets.thread_state.size = crate::offsets::RemoteStructSize::try_new(SIZEOF_THREAD_STATE)
            .expect("nonzero thread-state size");
        offsets.thread_state.status = Some(StructOffset::new(4));
        let mut buffer = [0; SIZEOF_THREAD_STATE];
        buffer[4..8].copy_from_slice(&(1_u32 << 4).to_ne_bytes());
        let thread = RemoteThreadStateReadSpec::new(&offsets)?.parse_array(buffer);
        assert!(PythonRuntime::FreeThreaded.thread_has_gil(
            &thread,
            thread_addr,
            ThreadStateAddr::NULL
        )?);
        assert!(PythonRuntime::Gil.thread_has_gil(&thread, thread_addr, thread_addr)?);

        offsets.thread_state.holds_gil = Some(StructOffset::new(8));
        buffer[8..12].copy_from_slice(&1_i32.to_ne_bytes());
        let thread = RemoteThreadStateReadSpec::new(&offsets)?.parse_array(buffer);
        assert!(PythonRuntime::Gil.thread_has_gil(&thread, thread_addr, ThreadStateAddr::NULL)?);
        Ok(())
    }
}
