//! Remote `PyCodeObject` and thread-local bytecode array reading.

use super::{read_fixed, read_optional_member_ptr};
use crate::buffer::{get_member_i32, get_member_usize};
use crate::constants::SIZEOF_CODE_OBJ;
use crate::offsets::{CodeObjectOffsets, PyDebugOffsets};
use crate::types::address::CodeObjectAddr;
use crate::{Error, Result};
use chronon_process::{ProcessMemory, RemoteAddress, StructOffset};

/// Failure while reading a thread-local bytecode array from `PyCodeObject`.
#[derive(Debug, thiserror::Error)]
pub enum TlbcArrayError {
    /// The runtime does not expose `co_tlbc`, or its array pointer is NULL.
    #[error("TLBC array is unavailable")]
    Unavailable,
    /// The remote array length is non-positive, excessive, or overflows locally.
    #[error("invalid TLBC array size")]
    InvalidSize,
    /// A remote memory read failed.
    #[error("failed to read TLBC array")]
    Read(#[source] Error),
}

/// Typed wrapper for reading `PyCodeObject` from remote memory.
pub struct RemoteCodeObject {
    buffer: [u8; SIZEOF_CODE_OBJ],
    offsets: CodeObjectOffsets,
    address: CodeObjectAddr,
}

impl RemoteCodeObject {
    /// Read from remote process memory.
    ///
    /// # Errors
    /// Returns an error if reading the code object from remote memory fails.
    #[inline]
    pub fn read<P: ProcessMemory>(
        handle: &P,
        address: CodeObjectAddr,
        debug_offsets: &PyDebugOffsets,
    ) -> Result<Self> {
        Ok(Self {
            buffer: read_fixed(handle, address.as_remote(), "code object")?,
            offsets: debug_offsets.code_object,
            address,
        })
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    pub fn qualname(&self) -> Result<RemoteAddress> {
        Ok(RemoteAddress::new(get_member_usize(
            &self.buffer,
            self.offsets.qualname.as_usize(),
        )?))
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    pub fn filename(&self) -> Result<RemoteAddress> {
        Ok(RemoteAddress::new(get_member_usize(
            &self.buffer,
            self.offsets.filename.as_usize(),
        )?))
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    pub fn linetable(&self) -> Result<RemoteAddress> {
        Ok(RemoteAddress::new(get_member_usize(
            &self.buffer,
            self.offsets.linetable.as_usize(),
        )?))
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    pub fn firstlineno(&self) -> Result<i32> {
        get_member_i32(&self.buffer, self.offsets.firstlineno.as_usize())
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    pub(in crate::objects) fn argcount(&self) -> Result<i32> {
        get_member_i32(&self.buffer, self.offsets.argcount.as_usize())
    }

    /// CPython 3.12-3.15 places flags immediately before argcount and
    /// kwonlyargcount two ints after it. Check both exported anchors first.
    fn locals_integer_fields(&self) -> Result<usize> {
        let arg = self.offsets.argcount.as_usize();
        let first_line = self.offsets.firstlineno.as_usize();
        if arg < std::mem::size_of::<i32>()
            || arg.checked_add(4 * std::mem::size_of::<i32>()) != Some(first_line)
        {
            return Err(Error::InvalidData(
                "unsupported code locals field layout".into(),
            ));
        }
        Ok(arg)
    }

    pub(in crate::objects) fn locals_flags(&self) -> Result<u32> {
        let arg = self.locals_integer_fields()?;
        let flags = get_member_i32(&self.buffer, arg - std::mem::size_of::<i32>())?;
        u32::try_from(flags).map_err(|_| Error::InvalidData("negative code flags".into()))
    }

    pub(in crate::objects) fn kwonlyargcount(&self) -> Result<i32> {
        let arg = self.locals_integer_fields()?;
        get_member_i32(&self.buffer, arg + 2 * std::mem::size_of::<i32>())
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    pub(in crate::objects) fn localsplusnames(&self) -> Result<RemoteAddress> {
        self.optional_pointer_field(self.offsets.localsplusnames)
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    pub(in crate::objects) fn localspluskinds(&self) -> Result<RemoteAddress> {
        self.optional_pointer_field(self.offsets.localspluskinds)
    }

    #[inline]
    fn optional_pointer_field(&self, offset: StructOffset) -> Result<RemoteAddress> {
        read_optional_member_ptr(&self.buffer, offset.as_usize())
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    pub fn addr_code_adaptive(&self) -> Result<RemoteAddress> {
        self.address
            .as_remote()
            .checked_offset(self.offsets.co_code_adaptive)
            .ok_or_else(|| Error::InvalidData("code adaptive address overflow".to_string()))
    }

    /// Read the runtime-owned array of thread-local bytecode pointers.
    ///
    /// # Errors
    /// Returns an error when `co_tlbc` is unavailable, its length is invalid,
    /// or the remote array cannot be read.
    pub fn read_tlbc_array<P: ProcessMemory>(
        &self,
        handle: &P,
        max_entries: usize,
    ) -> std::result::Result<Vec<RemoteAddress>, TlbcArrayError> {
        Self::read_tlbc_array_from_field(handle, self.address, self.offsets.co_tlbc, max_entries)
    }

    /// Read the thread-local bytecode array directly from its code object address.
    ///
    /// # Errors
    /// Returns an error when the array is unavailable, its size is invalid or exceeds
    /// `max_entries`, or a remote read fails.
    pub fn read_tlbc_array_at<P: ProcessMemory>(
        handle: &P,
        address: CodeObjectAddr,
        offsets: &PyDebugOffsets,
        max_entries: usize,
    ) -> std::result::Result<Vec<RemoteAddress>, TlbcArrayError> {
        Self::read_tlbc_array_from_field(handle, address, offsets.code_object.co_tlbc, max_entries)
    }

    fn read_tlbc_array_from_field<P: ProcessMemory>(
        handle: &P,
        address: CodeObjectAddr,
        co_tlbc: Option<StructOffset>,
        max_entries: usize,
    ) -> std::result::Result<Vec<RemoteAddress>, TlbcArrayError> {
        let field_address = match co_tlbc {
            Some(offset) => crate::types::checked_remote_offset(address.as_remote(), offset)
                .map_err(TlbcArrayError::Read)?,
            None => RemoteAddress::NULL,
        };
        if field_address.is_null() {
            return Err(TlbcArrayError::Unavailable);
        }
        let array_address = handle
            .read_ptr(field_address)
            .map_err(|error| TlbcArrayError::Read(error.into()))?;
        if array_address.is_null() {
            return Err(TlbcArrayError::Unavailable);
        }

        // The remote array starts with a signed count. Native-endian pointers
        // follow the count without padding.
        let size = handle
            .read_value::<isize>(array_address)
            .map_err(|error| TlbcArrayError::Read(error.into()))?;
        if size <= 0 || size as usize > max_entries {
            return Err(TlbcArrayError::InvalidSize);
        }
        let entries = size as usize;
        let ptr_size = std::mem::size_of::<usize>();
        let bytes = entries
            .checked_mul(ptr_size)
            .ok_or(TlbcArrayError::InvalidSize)?;
        let entries_address =
            crate::types::checked_remote_add(array_address, std::mem::size_of::<isize>())
                .map_err(TlbcArrayError::Read)?;
        let data = handle
            .read_memory(entries_address, bytes)
            .map_err(|error| TlbcArrayError::Read(error.into()))?;

        Ok(data
            .chunks_exact(ptr_size)
            .map(|entry| {
                let mut bytes = [0; std::mem::size_of::<usize>()];
                bytes.copy_from_slice(entry);
                RemoteAddress::new(usize::from_ne_bytes(bytes))
            })
            .collect())
    }
}
