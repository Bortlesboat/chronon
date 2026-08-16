//! Remote `PyBytesObject` reading.

use crate::buffer::get_member_isize;
use crate::constants::SIZEOF_BYTES_OBJ;
use crate::offsets::{BytesObjectOffsets, PyDebugOffsets};
use crate::{ErrorContext, Result};
use chronon_process::{ProcessMemory, RemoteAddress};

/// Typed wrapper for reading `PyBytesObject` from remote memory.
pub(in crate::objects) struct RemoteBytesObject {
    buffer: [u8; SIZEOF_BYTES_OBJ],
    offsets: BytesObjectOffsets,
}

impl_remote_read!(
    pub(in crate::objects),
    RemoteBytesObject,
    SIZEOF_BYTES_OBJ,
    bytes_object,
    "PyBytesObject"
);

impl RemoteBytesObject {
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
