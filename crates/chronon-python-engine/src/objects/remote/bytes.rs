//! Remote `PyBytesObject` reading.

use super::read_fixed;
use crate::buffer::get_member_isize;
use crate::constants::SIZEOF_BYTES_OBJ;
use crate::offsets::{BytesObjectOffsets, PyDebugOffsets};
use crate::Result;
use chronon_process::{ProcessMemory, RemoteAddress};

/// Typed wrapper for reading `PyBytesObject` from remote memory.
pub(in crate::objects) struct RemoteBytesObject {
    buffer: [u8; SIZEOF_BYTES_OBJ],
    offsets: BytesObjectOffsets,
}

impl RemoteBytesObject {
    /// Read from remote process memory.
    ///
    /// # Errors
    /// Returns an error if reading from remote memory fails.
    #[inline]
    pub(in crate::objects) fn read<P: ProcessMemory>(
        handle: &P,
        address: RemoteAddress,
        debug_offsets: &PyDebugOffsets,
    ) -> Result<Self> {
        Ok(Self {
            buffer: read_fixed(handle, address, "PyBytesObject")?,
            offsets: debug_offsets.bytes_object,
        })
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    pub(in crate::objects) fn ob_size(&self) -> Result<isize> {
        get_member_isize(&self.buffer, self.offsets.ob_size.as_usize())
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    #[must_use]
    pub(in crate::objects) const fn ob_sval_offset(&self) -> usize {
        self.offsets.ob_sval.as_usize()
    }
}
