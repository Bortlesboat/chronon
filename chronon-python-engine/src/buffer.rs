//! Buffer reading utilities for parsing remote Python structures.
//!
//! This module provides a generic trait and helper functions for reading
//! typed values from byte buffers in native-endian format.

use crate::debug_log;
use chronon_process::RemoteAddress;
use chronon_process::{Error, Result};

fn hex_dump_slice(data: &[u8], start: usize, len: usize) -> String {
    let end = std::cmp::min(start + len, data.len());
    if start >= data.len() {
        return "(out of bounds)".to_string();
    }
    data[start..end]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Trait for types that can be read from a byte buffer in native-endian format.
pub trait BufferReadable: Sized + Default + Copy {
    /// Size in bytes of this type.
    const SIZE: usize;
    /// Name of this type for debug logging.
    const NAME: &'static str;
    /// Read from a byte slice (must be exactly SIZE bytes).
    fn from_ne_slice(bytes: &[u8]) -> Self;
}

/// Accumulates the prefix length needed to read selected fields from a remote struct.
#[derive(Debug, Clone, Copy)]
pub struct RemoteStructReadSize {
    bytes: usize,
    limit: usize,
}

impl RemoteStructReadSize {
    #[inline]
    #[must_use]
    pub fn new(remote_size: u64, local_capacity: usize) -> Self {
        Self {
            bytes: 0,
            limit: (remote_size as usize).min(local_capacity),
        }
    }

    #[inline]
    pub fn include<T>(&mut self, offset: u64) -> &mut Self {
        self.include_bytes(offset, std::mem::size_of::<T>())
    }

    #[inline]
    pub fn include_optional<T>(&mut self, offset: u64) -> &mut Self {
        if offset != 0 {
            self.include::<T>(offset);
        }
        self
    }

    #[inline]
    pub fn include_bytes(&mut self, offset: u64, bytes: usize) -> &mut Self {
        self.bytes = self.bytes.max(offset as usize + bytes);
        self
    }

    #[inline]
    #[must_use]
    pub fn finish(self) -> usize {
        self.bytes.min(self.limit)
    }
}

macro_rules! impl_buffer_readable {
    ($ty:ty, $size:expr) => {
        impl BufferReadable for $ty {
            const SIZE: usize = $size;
            const NAME: &'static str = stringify!($ty);
            #[inline]
            fn from_ne_slice(bytes: &[u8]) -> Self {
                <$ty>::from_ne_bytes(bytes.try_into().unwrap_or([0; $size]))
            }
        }
    };
}

impl_buffer_readable!(u64, 8);
impl_buffer_readable!(i64, 8);
impl_buffer_readable!(u32, 4);
impl_buffer_readable!(i32, 4);
impl_buffer_readable!(u16, 2);
impl_buffer_readable!(i16, 2);

// usize/isize need special handling since size varies by platform
impl BufferReadable for usize {
    const SIZE: usize = std::mem::size_of::<usize>();
    const NAME: &'static str = "usize";
    #[inline]
    fn from_ne_slice(bytes: &[u8]) -> Self {
        usize::from_ne_bytes(
            bytes
                .try_into()
                .unwrap_or([0; std::mem::size_of::<usize>()]),
        )
    }
}

impl BufferReadable for isize {
    const SIZE: usize = std::mem::size_of::<isize>();
    const NAME: &'static str = "isize";
    #[inline]
    fn from_ne_slice(bytes: &[u8]) -> Self {
        isize::from_ne_bytes(
            bytes
                .try_into()
                .unwrap_or([0; std::mem::size_of::<isize>()]),
        )
    }
}

// u8/i8 are single-byte, don't use from_ne_bytes
impl BufferReadable for u8 {
    const SIZE: usize = 1;
    const NAME: &'static str = "u8";
    #[inline]
    fn from_ne_slice(bytes: &[u8]) -> Self {
        bytes.first().copied().unwrap_or(0)
    }
}

impl BufferReadable for i8 {
    const SIZE: usize = 1;
    const NAME: &'static str = "i8";
    #[inline]
    fn from_ne_slice(bytes: &[u8]) -> Self {
        // Intentional bit reinterpretation from u8 to i8
        let val = bytes.first().copied().unwrap_or(0) as i8;
        val
    }
}

/// Generic infallible member read. Returns default (0) on bounds error.
#[inline]
pub fn read_member<T: BufferReadable>(obj: &[u8], offset: usize) -> T {
    if offset + T::SIZE > obj.len() {
        debug_log!(
        "Buffer bounds check failed",
        "read_member<{}>: bounds check failed - offset={}, size={}, buffer_len={}, returning 0. Available data: {}",
            T::NAME, offset, T::SIZE, obj.len(), hex_dump_slice(obj, offset.saturating_sub(16), 32)
        );
        return T::default();
    }
    T::from_ne_slice(&obj[offset..offset + T::SIZE])
}

/// Generic fallible member read. Returns Error on bounds error.
///
/// # Errors
/// Returns an error if the offset and size exceed the buffer length.
#[inline]
pub fn try_read_member<T: BufferReadable>(
    obj: &[u8],
    offset: usize,
    context: &'static str,
) -> Result<T> {
    if offset + T::SIZE > obj.len() {
        return Err(Error::BufferBoundsError {
            offset,
            size: T::SIZE,
            buffer_len: obj.len(),
            context,
        });
    }
    Ok(T::from_ne_slice(&obj[offset..offset + T::SIZE]))
}

#[inline]
#[must_use]
pub fn get_member_u64(obj: &[u8], offset: usize) -> u64 {
    read_member::<u64>(obj, offset)
}

#[inline]
#[must_use]
pub fn get_member_u32(obj: &[u8], offset: usize) -> u32 {
    read_member::<u32>(obj, offset)
}

#[inline]
#[must_use]
pub fn get_member_i32(obj: &[u8], offset: usize) -> i32 {
    read_member::<i32>(obj, offset)
}

#[inline]
#[must_use]
pub fn get_member_i64(obj: &[u8], offset: usize) -> i64 {
    read_member::<i64>(obj, offset)
}

#[inline]
#[must_use]
pub fn get_member_usize(obj: &[u8], offset: usize) -> usize {
    read_member::<usize>(obj, offset)
}

#[inline]
#[must_use]
pub fn get_member_address(obj: &[u8], offset: usize) -> RemoteAddress {
    RemoteAddress::new(read_member::<usize>(obj, offset))
}

#[inline]
#[must_use]
pub fn get_member_isize(obj: &[u8], offset: usize) -> isize {
    read_member::<isize>(obj, offset)
}

#[inline]
#[must_use]
pub fn get_member_i8(obj: &[u8], offset: usize) -> i8 {
    read_member::<i8>(obj, offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_get_member_functions() {
        // GIVEN
        let data = 0x1234_5678_9ABC_DEF0_u64.to_ne_bytes();

        // WHEN / THEN
        assert_eq!(get_member_u64(&data, 0), 0x1234_5678_9ABC_DEF0);

        // GIVEN
        let data = 0xDEAD_BEEF_u32.to_ne_bytes();

        // WHEN / THEN
        assert_eq!(get_member_u32(&data, 0), 0xDEAD_BEEF);

        // GIVEN
        let data = (-12345i32).to_ne_bytes();

        // WHEN / THEN
        assert_eq!(get_member_i32(&data, 0), -12345);

        // GIVEN
        // Bounds checking - should return 0 for out of bounds
        let small_data = [0u8; 4];

        // WHEN / THEN
        assert_eq!(get_member_u64(&small_data, 0), 0);
    }

    #[test]
    fn test_get_member_with_offset() {
        // GIVEN
        let mut data = vec![0u8; 32];
        data[8..12].copy_from_slice(&0xCAFE_BABE_u32.to_ne_bytes());
        data[16..24].copy_from_slice(&0x0123_4567_89AB_CDEF_u64.to_ne_bytes());

        // WHEN / THEN
        assert_eq!(get_member_u32(&data, 8), 0xCAFE_BABE);
        assert_eq!(get_member_u64(&data, 16), 0x0123_4567_89AB_CDEF);
    }
}
