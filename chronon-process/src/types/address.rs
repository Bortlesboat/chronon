//! Newtype wrappers for type-safe address handling.
//!
//! Type-safe wrappers for memory addresses, offsets, and identifiers to prevent
//! mixing incompatible values when dealing with remote processes.

use std::fmt;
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
    pub const fn offset(self, offset: StructOffset) -> Self {
        Self(self.0 + offset.as_usize())
    }

    #[inline]
    #[must_use]
    pub const fn offset_bytes(self, bytes: usize) -> Self {
        Self(self.0 + bytes)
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

impl Add<StructOffset> for RemoteAddress {
    type Output = Self;

    #[inline]
    fn add(self, rhs: StructOffset) -> Self {
        Self(self.0 + rhs.as_usize())
    }
}

impl Add<usize> for RemoteAddress {
    type Output = Self;

    #[inline]
    fn add(self, rhs: usize) -> Self {
        Self(self.0 + rhs)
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
        // Addresses on 64-bit systems won't exceed isize::MAX
        AddressDiff(self.0 as isize - rhs.0 as isize)
    }
}

impl Sub<usize> for RemoteAddress {
    type Output = Self;

    #[inline]
    fn sub(self, rhs: usize) -> Self {
        Self(self.0 - rhs)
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
    #[allow(clippy::manual_is_multiple_of)]
    pub const fn is_aligned(self, alignment: usize) -> bool {
        self.0 % alignment == 0
    }
}

/// A signed difference between two addresses.
///
/// This type represents the result of subtracting one address from another,
/// which can be negative. It's useful for calculating bytecode offsets and
/// other signed address arithmetic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[repr(transparent)]
pub struct AddressDiff(isize);

impl AddressDiff {
    pub const ZERO: Self = Self(0);

    #[inline]
    #[must_use]
    pub const fn new(diff: isize) -> Self {
        Self(diff)
    }

    #[inline]
    #[must_use]
    pub const fn as_isize(self) -> isize {
        self.0
    }

    /// Convert to an instruction offset by dividing by 2.
    ///
    /// Python 3.11+ uses 16-bit instruction words, so byte offsets need to be
    /// divided by 2 to get instruction indices for line table lookups.
    #[inline]
    #[must_use]
    pub const fn as_instruction_offset(self) -> isize {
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
        Self(diff)
    }
}

impl From<AddressDiff> for isize {
    #[inline]
    fn from(diff: AddressDiff) -> Self {
        diff.0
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
pub struct StructOffset(u64);

impl StructOffset {
    pub const ZERO: Self = Self(0);

    #[inline]
    #[must_use]
    pub const fn new(offset: u64) -> Self {
        Self(offset)
    }

    #[inline]
    #[must_use]
    // 64-bit platform: u64 fits in usize
    pub const fn as_usize(self) -> usize {
        self.0 as usize
    }

    #[inline]
    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0
    }
}

impl Add for StructOffset {
    type Output = Self;

    #[inline]
    fn add(self, rhs: Self) -> Self {
        Self(self.0 + rhs.0)
    }
}

impl Add<usize> for StructOffset {
    type Output = Self;

    #[inline]
    fn add(self, rhs: usize) -> Self {
        Self(self.0 + rhs as u64)
    }
}

impl Sub for StructOffset {
    type Output = Self;

    #[inline]
    fn sub(self, rhs: Self) -> Self {
        Self(self.0 - rhs.0)
    }
}

impl Sub<usize> for StructOffset {
    type Output = Self;

    #[inline]
    fn sub(self, rhs: usize) -> Self {
        Self(self.0 - rhs as u64)
    }
}

impl fmt::Display for StructOffset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "+{}", self.0)
    }
}

impl From<u64> for StructOffset {
    #[inline]
    fn from(offset: u64) -> Self {
        Self(offset)
    }
}

impl From<StructOffset> for u64 {
    #[inline]
    fn from(offset: StructOffset) -> Self {
        offset.0
    }
}

impl From<StructOffset> for usize {
    #[inline]
    // 64-bit platform: u64 fits in usize
    fn from(offset: StructOffset) -> Self {
        offset.0 as usize
    }
}

/// A native thread ID from the operating system.
///
/// This is the OS-level thread identifier, distinct from Python's thread ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(transparent)]
pub struct NativeThreadId(u64);

impl NativeThreadId {
    pub const INVALID: Self = Self(0);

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

    #[inline]
    #[must_use]
    pub const fn is_valid(self) -> bool {
        self.0 != 0
    }
}

impl fmt::Display for NativeThreadId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<u64> for NativeThreadId {
    #[inline]
    fn from(id: u64) -> Self {
        Self(id)
    }
}

impl From<i64> for NativeThreadId {
    #[inline]
    fn from(id: i64) -> Self {
        Self(id as u64)
    }
}

impl From<isize> for NativeThreadId {
    #[inline]
    fn from(id: isize) -> Self {
        Self(id as u64)
    }
}

impl From<NativeThreadId> for u64 {
    #[inline]
    fn from(id: NativeThreadId) -> Self {
        id.0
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

        let result = addr + offset;
        assert_eq!(result.as_usize(), 0x1010);

        let result2 = addr.offset(offset);
        assert_eq!(result2.as_usize(), 0x1010);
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
        let tid = NativeThreadId::new(12345);
        assert_eq!(tid.as_u64(), 12345);
        assert!(tid.is_valid());

        let invalid = NativeThreadId::INVALID;
        assert!(!invalid.is_valid());
    }

    #[test]
    fn test_display_formatting() {
        let addr = RemoteAddress::new(0x1234);
        assert_eq!(format!("{addr}"), "0x1234");

        let offset = StructOffset::new(16);
        assert_eq!(format!("{offset}"), "+16");

        let tid = NativeThreadId::new(42);
        assert_eq!(format!("{tid}"), "42");
    }

    #[test]
    fn test_address_diff_basic() {
        // GIVEN
        let diff = AddressDiff::new(100);

        // THEN
        assert_eq!(diff.as_isize(), 100);
        assert_eq!(diff.as_instruction_offset(), 50);

        // GIVEN
        let neg_diff = AddressDiff::new(-100);

        // THEN
        assert_eq!(neg_diff.as_isize(), -100);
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
        assert_eq!(diff.as_isize(), 0x1000);
        assert_eq!(diff.as_instruction_offset(), 0x800);

        // Test negative difference
        let neg_diff = addr2 - addr1;
        assert_eq!(neg_diff.as_isize(), -0x1000);
    }

    #[test]
    fn test_remote_address_sub_usize() {
        // GIVEN
        let addr = RemoteAddress::new(0x2000);

        // WHEN
        let result = addr - 0x500;

        // THEN
        assert_eq!(result.as_usize(), 0x1b00);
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
        assert_eq!(negated.as_isize(), -100);

        // Negating negative should give positive
        assert_eq!((-AddressDiff::new(-50)).as_isize(), 50);
    }

    #[test]
    fn test_address_diff_add_sub() {
        // GIVEN
        let a = AddressDiff::new(100);
        let b = AddressDiff::new(50);

        // WHEN/THEN
        assert_eq!((a + b).as_isize(), 150);
        assert_eq!((a - b).as_isize(), 50);

        // With negative values
        let neg = AddressDiff::new(-30);
        assert_eq!((a + neg).as_isize(), 70);
    }

    #[test]
    fn test_remote_address_alignment() {
        // GIVEN
        let aligned = RemoteAddress::new(0x1000);
        let unaligned = RemoteAddress::new(0x1001);

        // THEN
        assert!(aligned.is_aligned(0x1000));
        assert!(aligned.is_aligned(0x100));
        assert!(aligned.is_aligned(16));
        assert!(!unaligned.is_aligned(0x1000));
        assert!(!unaligned.is_aligned(2));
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

    #[test]
    fn test_struct_offset_add_usize() {
        // GIVEN
        let offset = StructOffset::new(100);

        // WHEN
        let result = offset + 50usize;

        // THEN
        assert_eq!(result.as_usize(), 150);
    }

    #[test]
    fn test_struct_offset_sub() {
        // GIVEN
        let a = StructOffset::new(100);
        let b = StructOffset::new(30);

        // WHEN/THEN
        assert_eq!((a - b).as_usize(), 70);
        assert_eq!((a - 25usize).as_usize(), 75);
    }
}
