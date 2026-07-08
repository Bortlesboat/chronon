//! Buffer reading utilities for parsing remote Python structures.
//!
//! This module provides a generic trait and helper functions for reading
//! typed values from byte buffers in native-endian format.

use chronon_process::{Error, RemoteAddress, Result, StructOffset};

use crate::offsets::RemoteStructSize;

/// Trait for types that can be read from a byte buffer in native-endian format.
pub trait BufferReadable: Sized + Copy {
    /// Size in bytes of this type.
    const SIZE: usize;
    /// Name of this type for debug logging.
    const NAME: &'static str;
    /// Read from a byte slice (must be exactly SIZE bytes).
    fn from_ne_slice(bytes: &[u8]) -> Result<Self>;
}

/// Accumulates the prefix length needed to read selected fields from a remote struct.
#[derive(Debug, Clone, Copy)]
pub struct RemoteStructReadSize {
    bytes: Option<usize>,
    limit: usize,
}

impl RemoteStructReadSize {
    #[inline]
    pub fn new(remote_size: Option<RemoteStructSize>, local_capacity: usize) -> Self {
        let limit = remote_size.map_or(local_capacity, |size| size.as_usize().min(local_capacity));
        Self {
            bytes: Some(0),
            limit,
        }
    }

    #[inline]
    pub fn include<T>(&mut self, offset: StructOffset) -> &mut Self {
        self.include_bytes(offset, std::mem::size_of::<T>())
    }

    #[inline]
    pub fn include_optional_offset<T>(&mut self, offset: Option<StructOffset>) -> &mut Self {
        if let Some(offset) = offset {
            self.include::<T>(offset);
        }
        self
    }

    #[inline]
    pub fn include_bytes(&mut self, offset: StructOffset, bytes: usize) -> &mut Self {
        self.bytes = self.bytes.and_then(|current| {
            offset
                .as_usize()
                .checked_add(bytes)
                .map(|end| current.max(end))
        });
        self
    }

    #[inline]
    pub fn finish(self) -> Result<usize> {
        let bytes = self.bytes.ok_or_else(|| {
            Error::InvalidData("remote structure field range exceeds usize".to_string())
        })?;
        if bytes > self.limit {
            return Err(Error::BufferBoundsError {
                offset: 0,
                size: bytes,
                buffer_len: self.limit,
                context: "remote structure read layout",
            });
        }
        Ok(bytes)
    }
}

macro_rules! impl_buffer_readable {
    ($ty:ty, $size:expr) => {
        impl BufferReadable for $ty {
            const SIZE: usize = $size;
            const NAME: &'static str = stringify!($ty);
            #[inline]
            fn from_ne_slice(bytes: &[u8]) -> Result<Self> {
                let bytes = bytes.try_into().map_err(|_| Error::BufferBoundsError {
                    offset: 0,
                    size: $size,
                    buffer_len: bytes.len(),
                    context: Self::NAME,
                })?;
                Ok(<$ty>::from_ne_bytes(bytes))
            }
        }
    };
}

impl_buffer_readable!(u64, 8);
impl_buffer_readable!(i64, 8);
impl_buffer_readable!(u32, 4);
impl_buffer_readable!(i32, 4);

// usize/isize need special handling since size varies by platform
impl BufferReadable for usize {
    const SIZE: usize = std::mem::size_of::<usize>();
    const NAME: &'static str = "usize";
    #[inline]
    fn from_ne_slice(bytes: &[u8]) -> Result<Self> {
        let bytes = bytes.try_into().map_err(|_| Error::BufferBoundsError {
            offset: 0,
            size: Self::SIZE,
            buffer_len: bytes.len(),
            context: Self::NAME,
        })?;
        Ok(usize::from_ne_bytes(bytes))
    }
}

impl BufferReadable for isize {
    const SIZE: usize = std::mem::size_of::<isize>();
    const NAME: &'static str = "isize";
    #[inline]
    fn from_ne_slice(bytes: &[u8]) -> Result<Self> {
        let bytes = bytes.try_into().map_err(|_| Error::BufferBoundsError {
            offset: 0,
            size: Self::SIZE,
            buffer_len: bytes.len(),
            context: Self::NAME,
        })?;
        Ok(isize::from_ne_bytes(bytes))
    }
}

// u8/i8 are single-byte, don't use from_ne_bytes
impl BufferReadable for u8 {
    const SIZE: usize = 1;
    const NAME: &'static str = "u8";
    #[inline]
    fn from_ne_slice(bytes: &[u8]) -> Result<Self> {
        bytes
            .first()
            .copied()
            .ok_or_else(|| Error::BufferBoundsError {
                offset: 0,
                size: Self::SIZE,
                buffer_len: bytes.len(),
                context: Self::NAME,
            })
    }
}

impl BufferReadable for i8 {
    const SIZE: usize = 1;
    const NAME: &'static str = "i8";
    #[inline]
    fn from_ne_slice(bytes: &[u8]) -> Result<Self> {
        bytes
            .first()
            .copied()
            .map(|value| value as i8)
            .ok_or_else(|| Error::BufferBoundsError {
                offset: 0,
                size: Self::SIZE,
                buffer_len: bytes.len(),
                context: Self::NAME,
            })
    }
}

#[inline]
pub fn read_member<T: BufferReadable>(obj: &[u8], offset: usize) -> Result<T> {
    let end = offset
        .checked_add(T::SIZE)
        .ok_or_else(|| Error::BufferBoundsError {
            offset,
            size: T::SIZE,
            buffer_len: obj.len(),
            context: T::NAME,
        })?;
    let bytes = obj
        .get(offset..end)
        .ok_or_else(|| Error::BufferBoundsError {
            offset,
            size: T::SIZE,
            buffer_len: obj.len(),
            context: T::NAME,
        })?;
    T::from_ne_slice(bytes)
}

#[inline]
pub fn get_member_u64(obj: &[u8], offset: usize) -> Result<u64> {
    read_member::<u64>(obj, offset)
}

#[inline]
pub fn get_member_u32(obj: &[u8], offset: usize) -> Result<u32> {
    read_member::<u32>(obj, offset)
}

#[inline]
pub fn get_member_i32(obj: &[u8], offset: usize) -> Result<i32> {
    read_member::<i32>(obj, offset)
}

#[inline]
pub fn get_member_i64(obj: &[u8], offset: usize) -> Result<i64> {
    read_member::<i64>(obj, offset)
}

#[inline]
pub fn get_member_usize(obj: &[u8], offset: usize) -> Result<usize> {
    read_member::<usize>(obj, offset)
}

#[inline]
pub fn get_member_address(obj: &[u8], offset: usize) -> Result<RemoteAddress> {
    read_member::<usize>(obj, offset).map(RemoteAddress::new)
}

#[inline]
pub fn get_member_isize(obj: &[u8], offset: usize) -> Result<isize> {
    read_member::<isize>(obj, offset)
}

#[inline]
pub fn get_member_i8(obj: &[u8], offset: usize) -> Result<i8> {
    read_member::<i8>(obj, offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_get_member_functions() -> Result<()> {
        // GIVEN
        let data = 0x1234_5678_9ABC_DEF0_u64.to_ne_bytes();

        // WHEN / THEN
        assert_eq!(get_member_u64(&data, 0)?, 0x1234_5678_9ABC_DEF0);

        // GIVEN
        let data = 0xDEAD_BEEF_u32.to_ne_bytes();

        // WHEN / THEN
        assert_eq!(get_member_u32(&data, 0)?, 0xDEAD_BEEF);

        // GIVEN
        let data = (-12345i32).to_ne_bytes();

        // WHEN / THEN
        assert_eq!(get_member_i32(&data, 0)?, -12345);

        // GIVEN
        // Bounds checking
        let small_data = [0u8; 4];

        // WHEN / THEN
        assert!(get_member_u64(&small_data, 0).is_err());
        assert!(get_member_u64(&small_data, usize::MAX).is_err());
        Ok(())
    }

    #[test]
    fn test_get_member_with_offset() -> Result<()> {
        // GIVEN
        let mut data = vec![0u8; 32];
        data[8..12].copy_from_slice(&0xCAFE_BABE_u32.to_ne_bytes());
        data[16..24].copy_from_slice(&0x0123_4567_89AB_CDEF_u64.to_ne_bytes());

        // WHEN / THEN
        assert_eq!(get_member_u32(&data, 8)?, 0xCAFE_BABE);
        assert_eq!(get_member_u64(&data, 16)?, 0x0123_4567_89AB_CDEF);
        Ok(())
    }
}
