//! Python-specific address types.
//!
//! These are overkill (but cool!) type-safe wrappers for Python object addresses
//! and identifiers to prevent mixing incompatible values when dealing with remote
//! Python processes.
//!
//! They prevent you to shoot yourself in the foot treating addresses as random
//! numbers. You may think you are better than this but you are not ;)

use std::fmt;
use std::marker::PhantomData;
use std::ops::Sub;

use chronon_process::{AddressDiff, Error, RemoteAddress, Result, StructOffset};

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

/// Marker trait for Python object types.
///
/// This trait is used with `ObjectAddr<T>` to create type-safe addresses
/// that prevent mixing different kinds of Python object pointers.
pub trait ObjectType: Copy + Clone {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct CodeObjectMarker;
impl ObjectType for CodeObjectMarker {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct FrameMarker;
impl ObjectType for FrameMarker {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ThreadStateMarker;
impl ObjectType for ThreadStateMarker {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct InterpreterStateMarker;
impl ObjectType for InterpreterStateMarker {}

/// A typed address for a specific Python object type.
///
/// This is a zero-cost wrapper around `RemoteAddress` that adds compile-time
/// type safety to prevent mixing addresses of different object types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct ObjectAddr<T: ObjectType> {
    addr: RemoteAddress,
    _marker: PhantomData<T>,
}

impl<T: ObjectType> ObjectAddr<T> {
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
    pub const fn from_remote(addr: RemoteAddress) -> Self {
        Self {
            addr,
            _marker: PhantomData,
        }
    }

    #[inline]
    #[must_use]
    pub const fn as_remote(self) -> RemoteAddress {
        self.addr
    }

    #[inline]
    #[must_use]
    pub const fn as_usize(self) -> usize {
        self.addr.as_usize()
    }

    #[inline]
    #[must_use]
    pub const fn is_null(self) -> bool {
        self.addr.is_null()
    }

    /// Clear the low bits of the address using a bitmask.
    ///
    /// This is useful for clearing tag bits in tagged pointers (e.g., immortal flags
    /// in free-threaded Python).
    /// The `bits` parameter is the mask of bits to clear (e.g., 0b11 for low 2 bits).
    #[inline]
    #[must_use]
    pub const fn clear_low_bits(self, bits: usize) -> Self {
        Self {
            addr: self.addr.clear_low_bits(bits),
            _marker: PhantomData,
        }
    }

    #[inline]
    #[must_use]
    pub fn checked_add(self, bytes: usize) -> Option<Self> {
        self.addr.checked_add(bytes).map(Self::from_remote)
    }

    #[inline]
    #[must_use]
    pub fn checked_sub(self, bytes: usize) -> Option<Self> {
        self.addr.checked_sub(bytes).map(Self::from_remote)
    }
}

impl<T: ObjectType> Default for ObjectAddr<T> {
    fn default() -> Self {
        Self::NULL
    }
}

impl<T: ObjectType> fmt::Display for ObjectAddr<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.addr)
    }
}

impl<T: ObjectType> fmt::LowerHex for ObjectAddr<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::LowerHex::fmt(&self.addr, f)
    }
}

impl<T: ObjectType> Sub for ObjectAddr<T> {
    type Output = AddressDiff;

    #[inline]
    fn sub(self, rhs: Self) -> AddressDiff {
        self.addr - rhs.addr
    }
}

impl<T: ObjectType> From<usize> for ObjectAddr<T> {
    #[inline]
    fn from(addr: usize) -> Self {
        Self::new(addr)
    }
}

impl<T: ObjectType> From<RemoteAddress> for ObjectAddr<T> {
    #[inline]
    fn from(addr: RemoteAddress) -> Self {
        Self::from_remote(addr)
    }
}

impl<T: ObjectType> From<ObjectAddr<T>> for usize {
    #[inline]
    fn from(addr: ObjectAddr<T>) -> Self {
        addr.as_usize()
    }
}

impl<T: ObjectType> From<ObjectAddr<T>> for RemoteAddress {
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(transparent)]
pub struct PythonThreadId(u64);

impl PythonThreadId {
    #[inline]
    #[must_use]
    pub const fn new(id: u64) -> Self {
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
    fn test_object_addr_conversions() {
        // GIVEN
        let frame: FrameAddr = FrameAddr::new(0x1000);

        // WHEN / THEN
        let remote: RemoteAddress = frame.into();
        assert_eq!(remote.as_usize(), 0x1000);

        let frame2: FrameAddr = remote.into();
        assert_eq!(frame2.as_usize(), 0x1000);

        let raw: usize = frame.into();
        assert_eq!(raw, 0x1000);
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

    #[test]
    fn test_object_addr_arithmetic() {
        // GIVEN
        let code1: CodeObjectAddr = CodeObjectAddr::new(0x3000);
        let code2: CodeObjectAddr = CodeObjectAddr::new(0x2000);

        // WHEN / THEN
        let diff = code1 - code2;
        assert_eq!(diff.as_i128(), 0x1000);

        let result = code1.checked_sub(0x500).expect("address remains valid");
        assert_eq!(result.as_usize(), 0x2b00);

        let result = code2.checked_add(0x500).expect("address remains valid");
        assert_eq!(result.as_usize(), 0x2500);
    }
}
