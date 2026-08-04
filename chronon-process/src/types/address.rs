//! Newtype wrappers for type-safe address handling.
//!
//! Type-safe wrappers for memory addresses, offsets, and identifiers to prevent
//! mixing incompatible values when dealing with remote processes.

use std::fmt;
use std::num::NonZeroU64;

/// A memory address in the remote (target) process address space.
///
/// This is distinct from local addresses to prevent accidentally mixing them.
/// Use this type for any pointer read from or used to access the remote process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct RemoteAddress(usize);

impl RemoteAddress {
    pub const NULL: Self = Self(0);

    #[inline]
    #[must_use]
    pub const fn new(addr: usize) -> Self {
        Self(addr)
    }

    #[inline]
    #[must_use]
    pub const fn as_usize(self) -> usize {
        self.0
    }

    #[inline]
    #[must_use]
    pub const fn is_null(self) -> bool {
        self.0 == 0
    }

    #[inline]
    #[must_use]
    pub const fn checked_offset(self, offset: StructOffset) -> Option<Self> {
        match self.0.checked_add(offset.as_usize()) {
            Some(address) => Some(Self(address)),
            None => None,
        }
    }

    #[inline]
    #[must_use]
    pub const fn checked_add(self, bytes: usize) -> Option<Self> {
        match self.0.checked_add(bytes) {
            Some(address) => Some(Self(address)),
            None => None,
        }
    }

    #[inline]
    #[must_use]
    pub const fn checked_sub(self, bytes: usize) -> Option<Self> {
        match self.0.checked_sub(bytes) {
            Some(address) => Some(Self(address)),
            None => None,
        }
    }

    /// Clear the low bits of the address using a bitmask.
    ///
    /// This is useful for clearing tag bits in tagged pointers.
    /// The `bits` parameter is the mask of bits to clear (e.g., 0b11 for low 2 bits).
    #[inline]
    #[must_use]
    pub const fn clear_low_bits(self, bits: usize) -> Self {
        Self(self.0 & !bits)
    }

    /// Return the signed 16-bit instruction offset from `base`.
    #[inline]
    #[must_use]
    pub const fn instruction_offset_from(self, base: Self) -> i128 {
        (self.0 as i128 - base.0 as i128) / 2
    }
}

impl fmt::Display for RemoteAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "0x{:x}", self.0)
    }
}

impl fmt::LowerHex for RemoteAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::LowerHex::fmt(&self.0, f)
    }
}

impl RemoteAddress {
    #[inline]
    #[must_use]
    pub fn is_aligned_for<T>(self) -> bool {
        self.0.is_multiple_of(std::mem::align_of::<T>())
    }
}

/// An offset within a structure (always non-negative).
///
/// Used for accessing fields within Python objects. This type ensures
/// you don't accidentally use an absolute address where an offset is expected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct StructOffset(usize);

impl StructOffset {
    pub const ZERO: Self = Self(0);

    #[inline]
    #[must_use]
    pub const fn new(offset: usize) -> Self {
        Self(offset)
    }

    #[inline]
    #[must_use]
    pub fn try_new(offset: u64) -> Option<Self> {
        usize::try_from(offset).ok().map(Self)
    }

    #[inline]
    #[must_use]
    pub const fn as_usize(self) -> usize {
        self.0
    }
}

/// A native thread ID from the operating system.
///
/// This is the OS-level thread identifier, distinct from Python's thread ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct NativeThreadId(NonZeroU64);

impl NativeThreadId {
    #[cfg(target_os = "linux")]
    #[inline]
    #[must_use]
    pub(crate) const fn new(id: NonZeroU64) -> Self {
        Self(id)
    }

    #[inline]
    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0.get()
    }
}

impl fmt::Display for NativeThreadId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0.get())
    }
}

impl TryFrom<u64> for NativeThreadId {
    type Error = super::error::Error;

    #[inline]
    fn try_from(id: u64) -> Result<Self, Self::Error> {
        NonZeroU64::new(id)
            .map(Self)
            .ok_or(super::error::Error::InvalidNativeThreadId {
                tid: i128::from(id),
            })
    }
}

impl TryFrom<i32> for NativeThreadId {
    type Error = super::error::Error;

    #[inline]
    fn try_from(id: i32) -> Result<Self, Self::Error> {
        let id = u64::try_from(id).map_err(|_| super::error::Error::InvalidNativeThreadId {
            tid: i128::from(id),
        })?;
        Self::try_from(id)
    }
}

impl TryFrom<u32> for NativeThreadId {
    type Error = super::error::Error;

    #[inline]
    fn try_from(id: u32) -> Result<Self, Self::Error> {
        Self::try_from(u64::from(id))
    }
}

impl From<NativeThreadId> for u64 {
    #[inline]
    fn from(id: NativeThreadId) -> Self {
        id.0.get()
    }
}

/// A libproc thread handle used by macOS process-info APIs.
///
/// This is distinct from the system-wide [`NativeThreadId`] reported by Mach.
#[cfg(target_os = "macos")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct LibprocThreadHandle(u64);

#[cfg(target_os = "macos")]
impl LibprocThreadHandle {
    #[inline]
    #[must_use]
    pub const fn new(handle: u64) -> Self {
        Self(handle)
    }

    #[inline]
    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0
    }
}

#[cfg(target_os = "macos")]
impl fmt::Display for LibprocThreadHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_remote_address_basic() {
        let addr = RemoteAddress::new(0x1000);
        assert_eq!(addr.as_usize(), 0x1000);
        assert!(!addr.is_null());

        let null = RemoteAddress::NULL;
        assert!(null.is_null());
    }

    #[test]
    fn test_remote_address_offset() {
        let addr = RemoteAddress::new(0x1000);
        let offset = StructOffset::new(0x10);

        let result = addr.checked_offset(offset);
        assert_eq!(result, Some(RemoteAddress::new(0x1010)));
    }

    #[test]
    fn test_struct_offset_basic() {
        let offset = StructOffset::new(16);
        assert_eq!(offset.as_usize(), 16);

        let zero = StructOffset::ZERO;
        assert_eq!(zero.as_usize(), 0);
    }

    #[test]
    fn test_native_thread_id_basic() {
        let Ok(tid) = NativeThreadId::try_from(12345) else {
            panic!("valid native thread id was rejected");
        };
        assert_eq!(tid.as_u64(), 12345);
        assert!(NativeThreadId::try_from(0).is_err());
    }

    #[test]
    fn test_display_formatting() {
        let addr = RemoteAddress::new(0x1234);
        assert_eq!(format!("{addr}"), "0x1234");

        let Ok(tid) = NativeThreadId::try_from(42) else {
            panic!("valid native thread id was rejected");
        };
        assert_eq!(format!("{tid}"), "42");
    }

    #[test]
    fn test_remote_address_subtraction() {
        // GIVEN
        let addr1 = RemoteAddress::new(0x2000);
        let addr2 = RemoteAddress::new(0x1000);

        // WHEN
        let diff = addr1.instruction_offset_from(addr2);

        // THEN
        assert_eq!(diff, 0x800);

        // Test negative difference
        let neg_diff = addr2.instruction_offset_from(addr1);
        assert_eq!(neg_diff, -0x800);

        let max_offset = (usize::MAX as i128) / 2;
        assert_eq!(
            RemoteAddress::new(usize::MAX).instruction_offset_from(RemoteAddress::NULL),
            max_offset
        );
        assert_eq!(
            RemoteAddress::NULL.instruction_offset_from(RemoteAddress::new(usize::MAX)),
            -max_offset
        );
    }

    #[test]
    fn test_remote_address_sub_usize() {
        // GIVEN
        let addr = RemoteAddress::new(0x2000);

        // WHEN
        let result = addr.checked_sub(0x500);

        // THEN
        assert_eq!(result, Some(RemoteAddress::new(0x1b00)));
    }

    #[test]
    fn checked_arithmetic_rejects_address_wraparound() {
        assert_eq!(RemoteAddress::new(usize::MAX).checked_add(1), None);
        assert_eq!(RemoteAddress::NULL.checked_sub(1), None);
        assert_eq!(
            RemoteAddress::new(usize::MAX).checked_offset(StructOffset::new(1)),
            None
        );
    }

    #[test]
    fn test_remote_address_clear_low_bits() {
        // GIVEN
        let tagged_addr = RemoteAddress::new(0x1234_5679); // Low bits: 01

        // WHEN
        let cleared = tagged_addr.clear_low_bits(0b11); // Clear low 2 bits

        // THEN
        assert_eq!(cleared.as_usize(), 0x1234_5678);

        // Already clean address should stay clean
        let clean_addr = RemoteAddress::new(0x1234_5678);
        assert_eq!(clean_addr.clear_low_bits(0b11).as_usize(), 0x1234_5678);
    }
}
