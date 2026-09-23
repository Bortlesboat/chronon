//! Remote `_PyInterpreterFrame` reading and layout validation.

use super::{member_fits_in_buffer, read_fixed, read_optional_member_ptr};
use crate::buffer::{get_member_i32, get_member_i8, get_member_usize};
use crate::constants::SIZEOF_INTERP_FRAME;
use crate::offsets::{InterpreterFrameOffsets, PyDebugOffsets, PY_TAG_BITS};
use crate::types::address::{CodeObjectAddr, FrameAddr};
use crate::{Error, Result};
use chronon_process::{ProcessMemory, RemoteAddress, StructOffset};

/// Typed wrapper for reading `_PyInterpreterFrame` from remote memory.
///
/// Holds a stack-allocated buffer and provides typed accessors for frame fields.
/// Uses runtime offsets from `PyDebugOffsets`.
pub struct RemoteInterpreterFrame {
    buffer: [u8; SIZEOF_INTERP_FRAME],
    offsets: InterpreterFrameOffsets,
}

impl RemoteInterpreterFrame {
    /// Read from remote process memory.
    ///
    /// # Errors
    /// Returns an error if reading from remote memory fails.
    #[inline]
    pub fn read<P: ProcessMemory>(
        handle: &P,
        address: FrameAddr,
        debug_offsets: &PyDebugOffsets,
    ) -> Result<Self> {
        Ok(Self {
            buffer: read_fixed(handle, address.as_remote(), "interpreter frame")?,
            offsets: debug_offsets.interpreter_frame,
        })
    }

    #[inline]
    pub const fn buffer_size() -> usize {
        SIZEOF_INTERP_FRAME
    }
}

pub(super) struct FrameNamespaceLayout {
    pub(super) size: usize,
    pub(super) localsplus: usize,
    pub(super) owner: usize,
    pub(super) stackpointer: Option<usize>,
    pub(super) tlbc_index: Option<usize>,
}

pub(super) struct FrameNamespaceOffsets {
    pub(super) f_globals: usize,
    pub(super) f_locals: usize,
}

const PTR_BYTES: usize = std::mem::size_of::<usize>();
const EXECUTABLE_OFFSET: usize = 0;
const PREVIOUS_OFFSET: usize = PTR_BYTES;
const GLOBALS_OFFSET: usize = PREVIOUS_OFFSET + 2 * PTR_BYTES;
const LOCALS_OFFSET: usize = PREVIOUS_OFFSET + 4 * PTR_BYTES;
const INSTR_PTR_OFFSET: usize = PREVIOUS_OFFSET + 6 * PTR_BYTES;

impl FrameNamespaceLayout {
    #[must_use]
    fn from_debug_offsets(debug_offsets: &PyDebugOffsets) -> Option<Self> {
        match debug_offsets.minor_version() {
            12 | 13 => Some(Self::py312_313()),
            14..=15 => Some(if debug_offsets.free_threaded {
                Self::py314_free_threaded()
            } else {
                Self::py314_gil()
            }),
            _ => None,
        }
    }

    pub(super) fn py314_gil() -> Self {
        Self {
            size: 11 * PTR_BYTES,
            localsplus: 10 * PTR_BYTES,
            owner: 9 * PTR_BYTES + 2,
            stackpointer: Some(8 * PTR_BYTES),
            tlbc_index: None,
        }
    }

    pub(super) fn py314_free_threaded() -> Self {
        Self {
            size: 11 * PTR_BYTES,
            localsplus: 10 * PTR_BYTES,
            owner: 9 * PTR_BYTES + 6,
            stackpointer: Some(8 * PTR_BYTES),
            tlbc_index: Some(9 * PTR_BYTES),
        }
    }

    pub(super) fn py312_313() -> Self {
        Self {
            size: 10 * PTR_BYTES,
            localsplus: 9 * PTR_BYTES,
            owner: 8 * PTR_BYTES + 6,
            stackpointer: None,
            tlbc_index: None,
        }
    }

    fn matches_debug_offsets(&self, offsets: InterpreterFrameOffsets) -> bool {
        offsets.size.as_usize() == self.size
            && offsets.executable.as_usize() == EXECUTABLE_OFFSET
            && offsets.previous.as_usize() == PREVIOUS_OFFSET
            && offsets.instr_ptr.as_usize() == INSTR_PTR_OFFSET
            && offsets.localsplus.as_usize() == self.localsplus
            && offsets.owner.as_usize() == self.owner
            && Self::optional_offset_matches(offsets.stackpointer, self.stackpointer)
            && Self::optional_offset_matches(offsets.tlbc_index, self.tlbc_index)
    }

    fn optional_offset_matches(actual: Option<StructOffset>, expected: Option<usize>) -> bool {
        actual.map(StructOffset::as_usize) == expected
    }
}

/// A frame's `f_locals` mapping - the locals store used by frames that have
/// no fast-local store (module bodies, `exec`).
/// `is_globals` records whether that mapping is also the frame's `f_globals`.
/// CPython aliases the two (`f_locals is f_globals`) for `<module>`/`exec`
/// frames.
pub(in crate::objects) struct LocalsMapping {
    pub(in crate::objects) addr: RemoteAddress,
    pub(in crate::objects) is_globals: bool,
}

impl RemoteInterpreterFrame {
    /// Create from an existing buffer slice (e.g., from stack chunks).
    ///
    /// # Errors
    /// Returns an error if the buffer is too small for an interpreter frame.
    #[inline]
    pub fn from_slice(data: &[u8], debug_offsets: &PyDebugOffsets) -> Result<Self> {
        if data.len() < SIZEOF_INTERP_FRAME {
            return Err(Error::InvalidData(
                "Buffer too small for interpreter frame".into(),
            ));
        }
        let mut buffer = [0u8; SIZEOF_INTERP_FRAME];
        buffer.copy_from_slice(&data[..SIZEOF_INTERP_FRAME]);
        Ok(Self::from_buffer(buffer, debug_offsets))
    }

    #[inline]
    #[must_use]
    pub fn from_buffer(buffer: [u8; SIZEOF_INTERP_FRAME], debug_offsets: &PyDebugOffsets) -> Self {
        Self {
            buffer,
            offsets: debug_offsets.interpreter_frame,
        }
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    pub fn previous(&self) -> Result<FrameAddr> {
        Ok(FrameAddr::new(get_member_usize(
            &self.buffer,
            self.offsets.previous.as_usize(),
        )?))
    }

    /// Python stores tag bits in the lower 2 bits of the executable pointer.
    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    pub fn executable(&self) -> Result<CodeObjectAddr> {
        let raw = get_member_usize(&self.buffer, self.offsets.executable.as_usize())?;
        Ok(CodeObjectAddr::new(raw).clear_low_bits(PY_TAG_BITS))
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    pub fn instr_ptr(&self) -> Result<RemoteAddress> {
        Ok(RemoteAddress::new(get_member_usize(
            &self.buffer,
            self.offsets.instr_ptr.as_usize(),
        )?))
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    pub fn owner(&self) -> Result<u8> {
        Ok(get_member_i8(&self.buffer, self.offsets.owner.as_usize())? as u8)
    }

    /// Read `localsplus[0]` (the first local slot) directly from the cached buffer.
    ///
    /// Returns `RemoteAddress::NULL` if the offset is unknown or the slot would
    /// fall outside `SIZEOF_INTERP_FRAME`. Tag bits are stripped so the result
    /// is a clean object pointer (free-threaded `_PyStackRef` compatible).
    #[inline]
    pub fn localsplus0(&self) -> Result<RemoteAddress> {
        Ok(
            read_optional_member_ptr(&self.buffer, self.offsets.localsplus.as_usize())?
                .clear_low_bits(PY_TAG_BITS),
        )
    }

    /// Resolve the locals mapping a fast-local-less frame falls back to.
    ///
    /// Returns `None` when the frame exposes no usable locals mapping: either
    /// the namespace prefix could not be validated or `f_locals` is null.
    pub(in crate::objects) fn locals_mapping(
        &self,
        debug_offsets: &PyDebugOffsets,
    ) -> Result<Option<LocalsMapping>> {
        // CPython does not export these namespace offsets. Use the fallback
        // only after every exported frame field matches the expected layout.
        let Some(namespace) = self.namespace_offsets(debug_offsets) else {
            return Ok(None);
        };
        let Some(f_locals_addr) = self.namespace_pointer(namespace.f_locals)? else {
            return Ok(None);
        };
        if f_locals_addr.is_null() {
            return Ok(None);
        }
        Ok(Some(LocalsMapping {
            addr: f_locals_addr,
            is_globals: self.namespace_pointer(namespace.f_globals)? == Some(f_locals_addr),
        }))
    }

    /// Return version-specific namespace field offsets.
    ///
    /// `_Py_DebugOffsets` does not export `f_globals`/`f_locals`, so those two
    /// offsets come from the CPython frame struct for the exact runtime family.
    /// The fields CPython does export must still match that struct before we
    /// read the derived namespace pointers.
    #[must_use]
    pub(super) fn namespace_offsets(
        &self,
        debug_offsets: &PyDebugOffsets,
    ) -> Option<FrameNamespaceOffsets> {
        let ptr_size = std::mem::size_of::<usize>();
        let layout = FrameNamespaceLayout::from_debug_offsets(debug_offsets)?;
        if !layout.matches_debug_offsets(self.offsets) {
            return None;
        }

        if !member_fits_in_buffer(GLOBALS_OFFSET, ptr_size, self.buffer.len())
            || !member_fits_in_buffer(LOCALS_OFFSET, ptr_size, self.buffer.len())
        {
            return None;
        }

        Some(FrameNamespaceOffsets {
            f_globals: GLOBALS_OFFSET,
            f_locals: LOCALS_OFFSET,
        })
    }

    #[inline]
    fn namespace_pointer(&self, offset: usize) -> Result<Option<RemoteAddress>> {
        let ptr_size = std::mem::size_of::<usize>();
        if !member_fits_in_buffer(offset, ptr_size, self.buffer.len()) {
            return Ok(None);
        }

        Ok(Some(RemoteAddress::new(get_member_usize(
            &self.buffer,
            offset,
        )?)))
    }

    /// Only valid for free-threaded (GIL-disabled) Python builds.
    /// Returns 0 for non-free-threaded builds or if `tlbc_index` offset is not set.
    #[inline]
    pub(crate) fn tlbc_index(&self) -> Result<i32> {
        self.offsets.tlbc_index.map_or(Ok(0), |offset| {
            get_member_i32(&self.buffer, offset.as_usize())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn executable_clears_stackref_tag_bits() -> Result<()> {
        // GIVEN a frame whose executable pointer carries stackref tag bits
        let mut offsets = crate::offsets::test_offsets();
        offsets.interpreter_frame.executable = StructOffset::new(0);
        let mut buffer = [0; SIZEOF_INTERP_FRAME];
        buffer[..8].copy_from_slice(&0x7fff_1234_5679_u64.to_ne_bytes());
        let frame = RemoteInterpreterFrame::from_buffer(buffer, &offsets);

        // WHEN / THEN
        assert_eq!(frame.executable()?, CodeObjectAddr::new(0x7fff_1234_5678));
        Ok(())
    }
}
