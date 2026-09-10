//! Fixed-width field reads in the byte order selected by the header magic.

use super::error::Result;
use super::varint::ReadCursor;

pub(super) struct FieldBuf<'cursor, 'data> {
    cursor: &'cursor mut ReadCursor<'data>,
    needs_swap: bool,
}

impl<'cursor, 'data> FieldBuf<'cursor, 'data> {
    pub(super) fn new(cursor: &'cursor mut ReadCursor<'data>, needs_swap: bool) -> Self {
        Self { cursor, needs_swap }
    }

    pub(super) fn read_u8(&mut self) -> Result<u8> {
        self.cursor.read_u8()
    }

    pub(super) fn read_array<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut value = [0; N];
        value.copy_from_slice(self.cursor.read_bytes(N)?);
        Ok(value)
    }

    pub(super) fn read_u32(&mut self) -> Result<u32> {
        let bytes = self.read_array()?;
        Ok(if self.needs_swap {
            u32::from_be_bytes(bytes)
        } else {
            u32::from_le_bytes(bytes)
        })
    }

    pub(super) fn read_u64(&mut self) -> Result<u64> {
        let bytes = self.read_array()?;
        Ok(if self.needs_swap {
            u64::from_be_bytes(bytes)
        } else {
            u64::from_le_bytes(bytes)
        })
    }
}
