//! Newtype wrappers for type-safe address handling.
//!
//! Type-safe wrappers for memory addresses, offsets, and identifiers to prevent
//! mixing incompatible values when dealing with remote processes.

use std::fmt;
use std::num::{NonZeroU64, NonZeroUsize};
use std::ops::{Add, BitAnd, Neg, Rem, Sub};

/// A memory address in the remote (target) process address space.
///
/// This is distinct from local addresses to prevent accidentally mixing them.
/// Use this type for any pointer read from or used to access the remote process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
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

impl Sub for RemoteAddress {
    type Output = AddressDiff;

    #[inline]
    fn sub(self, rhs: Self) -> AddressDiff {
        AddressDiff(self.0 as i128 - rhs.0 as i128)
    }
}

impl BitAnd<usize> for RemoteAddress {
    type Output = usize;

    #[inline]
    fn bitand(self, rhs: usize) -> usize {
        self.0 & rhs
    }
}

impl Rem<usize> for RemoteAddress {
    type Output = usize;

    #[inline]
    fn rem(self, rhs: usize) -> usize {
        self.0 % rhs
    }
}

impl RemoteAddress {
    /// Check if the address is aligned to the given alignment.
    #[inline]
    #[must_use]
    pub const fn is_aligned(self, alignment: NonZeroUsize) -> bool {
        self.0.is_multiple_of(alignment.get())
    }

    #[inline]
    #[must_use]
    pub fn is_aligned_for<T>(self) -> bool {
        self.0.is_multiple_of(std::mem::align_of::<T>())
    }
}

/// A signed difference between two addresses.
///
/// This type represents the result of subtracting one address from another,
/// which can be negative. It's useful for calculating bytecode offsets and
/// other signed address arithmetic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[repr(transparent)]
pub struct AddressDiff(i128);

impl AddressDiff {
    pub const ZERO: Self = Self(0);

    #[inline]
    #[must_use]
    pub const fn new(diff: isize) -> Self {
        Self(diff as i128)
    }

    #[inline]
    #[must_use]
    pub const fn as_i128(self) -> i128 {
        self.0
    }

    /// Convert to an instruction offset by dividing by 2.
    ///
    /// Python 3.11+ uses 16-bit instruction words, so byte offsets need to be
    /// divided by 2 to get instruction indices for line table lookups.
    #[inline]
    #[must_use]
    pub const fn as_instruction_offset(self) -> i128 {
        self.0 / 2
    }
}

impl fmt::Display for AddressDiff {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0 >= 0 {
            write!(f, "+{}", self.0)
        } else {
            write!(f, "{}", self.0)
        }
    }
}

impl Neg for AddressDiff {
    type Output = Self;

    #[inline]
    fn neg(self) -> Self {
        Self(-self.0)
    }
}

impl Add for AddressDiff {
    type Output = Self;

    #[inline]
    fn add(self, rhs: Self) -> Self {
        Self(self.0 + rhs.0)
    }
}

impl Sub for AddressDiff {
    type Output = Self;

    #[inline]
    fn sub(self, rhs: Self) -> Self {
        Self(self.0 - rhs.0)
    }
}

impl From<isize> for AddressDiff {
    #[inline]
    fn from(diff: isize) -> Self {
        Self(diff as i128)
    }
}

impl From<usize> for RemoteAddress {
    #[inline]
    fn from(addr: usize) -> Self {
        Self(addr)
    }
}

impl From<RemoteAddress> for usize {
    #[inline]
    fn from(addr: RemoteAddress) -> Self {
        addr.0
    }
}

/// An offset within a structure (always non-negative).
///
/// Used for accessing fields within Python objects. This type ensures
/// you don't accidentally use an absolute address where an offset is expected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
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

    #[inline]
    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0 as u64
    }
}

impl fmt::Display for StructOffset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "+{}", self.0)
    }
}

impl From<usize> for StructOffset {
    #[inline]
    fn from(offset: usize) -> Self {
        Self(offset)
    }
}

impl From<StructOffset> for u64 {
    #[inline]
    fn from(offset: StructOffset) -> Self {
        offset.0 as u64
    }
}

impl From<StructOffset> for usize {
    #[inline]
    fn from(offset: StructOffset) -> Self {
        offset.0
    }
}

/// A native thread ID from the operating system.
///
/// This is the OS-level thread identifier, distinct from Python's thread ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct NativeThreadId(NonZeroU64);

impl NativeThreadId {
    #[inline]
    #[must_use]
    pub const fn new(id: NonZeroU64) -> Self {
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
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
        assert_eq!(offset.as_u64(), 16);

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

        let offset = StructOffset::new(16);
        assert_eq!(format!("{offset}"), "+16");

        let Ok(tid) = NativeThreadId::try_from(42) else {
            panic!("valid native thread id was rejected");
        };
        assert_eq!(format!("{tid}"), "42");
    }

    #[test]
    fn test_address_diff_basic() {
        // GIVEN
        let diff = AddressDiff::new(100);

        // THEN
        assert_eq!(diff.as_i128(), 100);
        assert_eq!(diff.as_instruction_offset(), 50);

        // GIVEN
        let neg_diff = AddressDiff::new(-100);

        // THEN
        assert_eq!(neg_diff.as_i128(), -100);
        assert_eq!(neg_diff.as_instruction_offset(), -50);
    }

    #[test]
    fn test_address_diff_display() {
        assert_eq!(format!("{}", AddressDiff::new(100)), "+100");
        assert_eq!(format!("{}", AddressDiff::new(-100)), "-100");
        assert_eq!(format!("{}", AddressDiff::ZERO), "+0");
    }

    #[test]
    fn test_remote_address_subtraction() {
        // GIVEN
        let addr1 = RemoteAddress::new(0x2000);
        let addr2 = RemoteAddress::new(0x1000);

        // WHEN
        let diff = addr1 - addr2;

        // THEN
        assert_eq!(diff.as_i128(), 0x1000);
        assert_eq!(diff.as_instruction_offset(), 0x800);

        // Test negative difference
        let neg_diff = addr2 - addr1;
        assert_eq!(neg_diff.as_i128(), -0x1000);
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
    fn address_difference_preserves_full_unsigned_range() {
        let difference = RemoteAddress::new(usize::MAX) - RemoteAddress::NULL;
        assert_eq!(difference.as_i128(), usize::MAX as i128);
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

    #[test]
    fn test_address_diff_neg() {
        // GIVEN
        let diff = AddressDiff::new(100);

        // WHEN
        let negated = -diff;

        // THEN
        assert_eq!(negated.as_i128(), -100);

        // Negating negative should give positive
        assert_eq!((-AddressDiff::new(-50)).as_i128(), 50);
    }

    #[test]
    fn test_address_diff_add_sub() {
        // GIVEN
        let a = AddressDiff::new(100);
        let b = AddressDiff::new(50);

        // WHEN/THEN
        assert_eq!((a + b).as_i128(), 150);
        assert_eq!((a - b).as_i128(), 50);

        // With negative values
        let neg = AddressDiff::new(-30);
        assert_eq!((a + neg).as_i128(), 70);
    }

    #[test]
    fn test_remote_address_alignment() {
        // GIVEN
        let aligned = RemoteAddress::new(0x1000);
        let unaligned = RemoteAddress::new(0x1001);

        // THEN
        assert!(aligned.is_aligned(NonZeroUsize::new(0x1000).unwrap_or(NonZeroUsize::MIN)));
        assert!(aligned.is_aligned(NonZeroUsize::new(0x100).unwrap_or(NonZeroUsize::MIN)));
        assert!(aligned.is_aligned(NonZeroUsize::new(16).unwrap_or(NonZeroUsize::MIN)));
        assert!(!unaligned.is_aligned(NonZeroUsize::new(0x1000).unwrap_or(NonZeroUsize::MIN)));
        assert!(!unaligned.is_aligned(NonZeroUsize::new(2).unwrap_or(NonZeroUsize::MIN)));
    }

    #[test]
    fn test_remote_address_bitand() {
        // GIVEN
        let addr = RemoteAddress::new(0x1234_5678);

        // THEN
        assert_eq!(addr & 0xFFF, 0x678);
        assert_eq!(addr & 0xFF, 0x78);
        assert_eq!(addr & 0xFFFF_0000, 0x1234_0000);
    }

    #[test]
    fn test_remote_address_rem() {
        // GIVEN
        let addr = RemoteAddress::new(0x1005);

        // THEN
        assert_eq!(addr % 0x1000, 5);
        assert_eq!(addr % 16, 5);
    }
}
