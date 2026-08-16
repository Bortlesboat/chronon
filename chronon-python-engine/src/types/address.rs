//! Python-specific address types.
//!
//! Typed wrappers keep code, frame, thread, interpreter, and object addresses
//! distinct while reading a remote Python process.

use std::fmt;
use std::marker::PhantomData;

use crate::{Error, Result};
use chronon_process::{RemoteAddress, StructOffset};

pub(crate) fn checked_remote_add(address: RemoteAddress, bytes: usize) -> Result<RemoteAddress> {
    address
        .checked_add(bytes)
        .ok_or_else(|| Error::InvalidData(format!("remote address overflow: {address} + {bytes}")))
}

pub(crate) fn checked_remote_sub(address: RemoteAddress, bytes: usize) -> Result<RemoteAddress> {
    address
        .checked_sub(bytes)
        .ok_or_else(|| Error::InvalidData(format!("remote address underflow: {address} - {bytes}")))
}

pub(crate) fn checked_remote_offset(
    address: RemoteAddress,
    offset: StructOffset,
) -> Result<RemoteAddress> {
    address.checked_offset(offset).ok_or_else(|| {
        Error::InvalidData(format!(
            "remote address overflow: {address} + {}",
            offset.as_usize()
        ))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CodeObjectMarker;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FrameMarker;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ThreadStateMarker;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct InterpreterStateMarker;

/// A typed address for a specific Python object type.
///
/// This is a zero-cost wrapper around `RemoteAddress` that adds compile-time
/// type safety to prevent mixing addresses of different object types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct ObjectAddr<T> {
    addr: RemoteAddress,
    _marker: PhantomData<T>,
}

impl<T> ObjectAddr<T> {
    pub const NULL: Self = Self {
        addr: RemoteAddress::NULL,
        _marker: PhantomData,
    };

    #[inline]
    #[must_use]
    pub const fn new(addr: usize) -> Self {
        Self {
            addr: RemoteAddress::new(addr),
            _marker: PhantomData,
        }
    }

    #[inline]
    #[must_use]
    pub const fn as_remote(&self) -> RemoteAddress {
        self.addr
    }

    #[inline]
    #[must_use]
    pub const fn as_usize(&self) -> usize {
        self.addr.as_usize()
    }

    #[inline]
    #[must_use]
    pub const fn is_null(&self) -> bool {
        self.addr.is_null()
    }

    /// Clear the low bits of the address using a bitmask.
    ///
    /// This is useful for clearing tag bits in tagged pointers (e.g., immortal flags
    /// in free-threaded Python).
    /// The `bits` parameter is the mask of bits to clear (e.g., 0b11 for low 2 bits).
    #[inline]
    #[must_use]
    pub(crate) const fn clear_low_bits(self, bits: usize) -> Self {
        Self {
            addr: self.addr.clear_low_bits(bits),
            _marker: PhantomData,
        }
    }
}

impl<T> fmt::Display for ObjectAddr<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.addr)
    }
}

impl<T> fmt::LowerHex for ObjectAddr<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::LowerHex::fmt(&self.addr, f)
    }
}

impl<T> From<ObjectAddr<T>> for RemoteAddress {
    #[inline]
    fn from(addr: ObjectAddr<T>) -> Self {
        addr.as_remote()
    }
}

pub type CodeObjectAddr = ObjectAddr<CodeObjectMarker>;
pub type FrameAddr = ObjectAddr<FrameMarker>;
pub type ThreadStateAddr = ObjectAddr<ThreadStateMarker>;
pub type InterpreterStateAddr = ObjectAddr<InterpreterStateMarker>;

/// The identifier stored in `PyThreadState.thread_id` and returned by
/// `PyThread_get_thread_ident` (pthread-derived on macOS).
///
/// This is distinct from the operating system's native thread identifier.
#[derive(Debug, Clone, Copy, PartialEq)]
#[repr(transparent)]
pub struct PythonThreadId(u64);

impl PythonThreadId {
    #[inline]
    #[must_use]
    pub(crate) const fn new(id: u64) -> Self {
        Self(id)
    }

    #[inline]
    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0
    }
}

impl fmt::Display for PythonThreadId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_object_addr_basic() {
        // GIVEN
        let frame: FrameAddr = FrameAddr::new(0x1000);

        // WHEN / THEN
        assert_eq!(frame.as_usize(), 0x1000);
        assert!(!frame.is_null());

        // GIVEN
        let null_frame = FrameAddr::NULL;

        // WHEN / THEN
        assert!(null_frame.is_null());

        // GIVEN
        let code: CodeObjectAddr = CodeObjectAddr::new(0x2000);

        // WHEN / THEN
        assert_eq!(code.as_usize(), 0x2000);
    }

    #[test]
    fn test_object_addr_to_remote_conversion() {
        // GIVEN
        let frame: FrameAddr = FrameAddr::new(0x1000);

        // WHEN / THEN
        let remote: RemoteAddress = frame.into();
        assert_eq!(remote.as_usize(), 0x1000);
    }

    #[test]
    fn test_object_addr_type_safety() {
        // GIVEN
        let frame: FrameAddr = FrameAddr::new(0x1000);
        let code: CodeObjectAddr = CodeObjectAddr::new(0x1000);
        let tstate: ThreadStateAddr = ThreadStateAddr::new(0x1000);
        let interp: InterpreterStateAddr = InterpreterStateAddr::new(0x1000);

        // WHEN / THEN
        assert_eq!(frame.as_usize(), code.as_usize());
        assert_eq!(code.as_usize(), tstate.as_usize());
        assert_eq!(tstate.as_usize(), interp.as_usize());

        let _: RemoteAddress = frame.into();
        let _: RemoteAddress = code.into();
        let _: RemoteAddress = tstate.into();
        let _: RemoteAddress = interp.into();
    }

    #[test]
    fn test_object_addr_clear_low_bits() {
        // GIVEN
        let tagged_code: CodeObjectAddr = CodeObjectAddr::new(0x7fff_1234_5679);

        // WHEN
        let cleared = tagged_code.clear_low_bits(0b11);

        // THEN
        assert_eq!(cleared.as_usize(), 0x7fff_1234_5678);
    }
}
