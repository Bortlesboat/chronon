//! Remapped virtual memory access for reading another process's address space.
//!
//! Uses `mach_vm_remap` to map pages from a foreign task into the current
//! address space, providing zero-copy read access to remote memory.

use super::check_kern_return;
use crate::error::{Error, Result};
use mach2::port::mach_port_t;
use mach2::traps::mach_task_self;
use mach2::vm::{mach_vm_deallocate, mach_vm_remap};
use mach2::vm_inherit::VM_INHERIT_SHARE;
use mach2::vm_page_size::{mach_vm_trunc_page, vm_page_size};
use mach2::vm_prot::{vm_prot_t, VM_PROT_NONE, VM_PROT_READ};
use mach2::vm_types::{mach_vm_address_t, mach_vm_size_t};
use std::ops::{Deref, Range};
use std::ptr::NonNull;
use std::sync::Arc;

/// Section bytes stored as either zero-copy remapped memory or owned data.
#[derive(Clone)]
pub struct SectionBytes(SectionBytesStorage);

#[derive(Clone)]
enum SectionBytesStorage {
    Remapped(VmSubData),
    Owned(Arc<[u8]>),
}

impl SectionBytes {
    pub(super) fn remapped(data: VmSubData) -> Self {
        Self(SectionBytesStorage::Remapped(data))
    }

    pub(super) fn owned(data: Arc<[u8]>) -> Self {
        Self(SectionBytesStorage::Owned(data))
    }
}

impl Deref for SectionBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match &self.0 {
            SectionBytesStorage::Remapped(data) => data.deref(),
            SectionBytesStorage::Owned(data) => data.deref(),
        }
    }
}

impl AsRef<[u8]> for SectionBytes {
    fn as_ref(&self) -> &[u8] {
        self.deref()
    }
}

/// Subrange of a page-aligned virtual memory mapping from a foreign task.
#[derive(Clone)]
pub(super) struct VmSubData {
    mapping: Arc<VmMapping>,
    slice_offset: usize,
    slice_len: usize,
}

impl VmSubData {
    /// Remap a memory range from the target task with automatic page alignment.
    ///
    /// # Errors
    /// Returns an error if the range overflows or the remap fails.
    pub(super) fn map_from_task(task: mach_port_t, address: u64, size: u64) -> Result<Self> {
        if size == 0 {
            return Err(remote_memory_error(
                "range validation",
                "cannot remap an empty range",
            ));
        }

        let last_byte = address
            .checked_add(size - 1)
            .ok_or_else(|| remote_memory_error("range validation", "range overflowed"))?;
        let aligned_start_addr = trunc_page(address);
        let aligned_end_addr = page_end(last_byte)?;
        let aligned_size = aligned_end_addr
            .checked_sub(aligned_start_addr)
            .ok_or_else(|| remote_memory_error("range alignment", "range overflowed"))?;
        let slice_offset = usize::try_from(address - aligned_start_addr)
            .map_err(|_| Error::IntegerOverflow("remote memory offset"))?;
        let slice_len =
            usize::try_from(size).map_err(|_| Error::IntegerOverflow("remote memory size"))?;

        let (_, mapping) = map_remote_range(task, aligned_start_addr, aligned_size)?;
        Ok(Self {
            mapping: Arc::new(mapping),
            slice_offset,
            slice_len,
        })
    }

    /// Extend the visible range without remapping when it fits in the pages
    /// already mapped for this subrange.
    pub(super) fn with_len(&self, len: usize) -> Option<Self> {
        (self.slice_offset.checked_add(len)? <= self.mapping.data_size).then(|| Self {
            mapping: Arc::clone(&self.mapping),
            slice_offset: self.slice_offset,
            slice_len: len,
        })
    }
}

impl Deref for VmSubData {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        self.mapping
            .validated_slice(self.slice_offset, self.slice_len)
    }
}

impl AsRef<[u8]> for VmSubData {
    fn as_ref(&self) -> &[u8] {
        self.deref()
    }
}

/// One target address range and its local Mach remap.
struct ForeignVmData {
    address_range: Range<u64>,
    mapping: VmMapping,
}

impl ForeignVmData {
    fn map_from_task(task: mach_port_t, original_address: u64, size: u64) -> Result<Self> {
        let (address_range, mapping) = map_remote_range(task, original_address, size)?;
        Ok(Self {
            address_range,
            mapping,
        })
    }

    fn get_slice(&self, address_range: Range<u64>) -> Result<&[u8]> {
        slice_from_mapping(&self.mapping, &self.address_range, address_range)
    }
}

fn current_task() -> mach_port_t {
    // SAFETY: this getter takes no pointers and returns the current task port.
    unsafe { mach_task_self() }
}

fn page_size_u64() -> u64 {
    // SAFETY: `vm_page_size` is initialized by the Mach runtime before use.
    unsafe { vm_page_size as u64 }
}

fn trunc_page(address: u64) -> u64 {
    // SAFETY: this Mach helper only rounds the supplied integer address.
    unsafe { mach_vm_trunc_page(address) }
}

fn remote_memory_error(operation: &'static str, detail: impl Into<String>) -> Error {
    Error::RemoteMemory {
        operation,
        detail: detail.into(),
    }
}

fn checked_range_end(start: u64, len: u64, context: &str) -> Result<u64> {
    start.checked_add(len).ok_or_else(|| {
        remote_memory_error(
            "range calculation",
            format!("{context} overflowed: start=0x{start:x}, len={len}"),
        )
    })
}

fn page_end(last_byte: u64) -> Result<u64> {
    checked_range_end(trunc_page(last_byte), page_size_u64(), "Remote page end")
}

fn deallocate_pages(data: mach_vm_address_t, size: mach_vm_size_t) {
    // SAFETY: callers pass a mapping returned in this task by
    // `mach_vm_remap`. There is no recovery action if deallocation fails.
    let _ = unsafe { mach_vm_deallocate(current_task(), data, size) };
}

/// Raw local address and protection returned by `mach_vm_remap`.
struct RemappedPages {
    data: mach_vm_address_t,
    cur_protection: vm_prot_t,
}

fn remap_pages(task: mach_port_t, original_address: u64, size: u64) -> Result<RemappedPages> {
    let mut data: mach_vm_address_t = 0;
    let mut cur_protection: vm_prot_t = VM_PROT_NONE;
    let mut max_protection: vm_prot_t = VM_PROT_NONE;
    let range_end = checked_range_end(original_address, size, "Remote remap range")?;

    // SAFETY: output pointers refer to initialized writable values. The source
    // range belongs to `task`; Mach validates its address and size.
    let kr = unsafe {
        mach_vm_remap(
            current_task(),
            &mut data,
            size,
            0,
            1,
            task,
            original_address,
            0,
            &mut cur_protection,
            &mut max_protection,
            VM_INHERIT_SHARE,
        )
    };
    check_kern_return(
        kr,
        &format!(
            "mach_vm_remap failed for remote range 0x{original_address:x}..0x{:x}",
            range_end
        ),
    )?;

    Ok(RemappedPages {
        data,
        cur_protection,
    })
}

fn map_remote_range(
    task: mach_port_t,
    original_address: u64,
    size: u64,
) -> Result<(Range<u64>, VmMapping)> {
    // This lower-level helper accepts only complete target pages. `VmSubData`
    // performs alignment when callers request an arbitrary subrange.
    let aligned_addr = trunc_page(original_address);
    let page_size = page_size_u64();
    if aligned_addr != original_address {
        return Err(remote_memory_error(
            "range alignment",
            format!("mach_vm_remap requires a page-aligned address, got 0x{original_address:x}"),
        ));
    }
    if size == 0 || !size.is_multiple_of(page_size) {
        return Err(remote_memory_error(
            "range alignment",
            format!("mach_vm_remap requires a non-zero page-aligned size, got {size}"),
        ));
    }

    let remapped = remap_pages(task, original_address, size)?;

    if remapped.cur_protection & VM_PROT_READ == 0 {
        deallocate_pages(remapped.data, size);
        return Err(remote_memory_error(
            "protection validation",
            format!("Remapped remote range 0x{original_address:x} is not readable"),
        ));
    }

    let range_end = checked_range_end(original_address, size, "Remote mapping range")?;

    Ok((
        original_address..range_end,
        VmMapping::new(remapped.data, size as usize)?,
    ))
}

fn slice_from_mapping<'a>(
    mapping: &'a VmMapping,
    base_range: &Range<u64>,
    address_range: Range<u64>,
) -> Result<&'a [u8]> {
    let (offset, len) = resolve_subrange(base_range, &address_range)?;
    mapping.get_slice(offset, len)
}

fn resolve_subrange(base_range: &Range<u64>, address_range: &Range<u64>) -> Result<(usize, usize)> {
    if address_range.start > address_range.end {
        return Err(remote_memory_error(
            "subrange validation",
            format!(
                "Remote subrange start exceeds end: 0x{:x}..0x{:x}",
                address_range.start, address_range.end
            ),
        ));
    }
    if address_range.start < base_range.start || address_range.end > base_range.end {
        return Err(remote_memory_error(
            "subrange validation",
            format!(
                "Remote subrange 0x{:x}..0x{:x} is outside mapping 0x{:x}..0x{:x}",
                address_range.start, address_range.end, base_range.start, base_range.end
            ),
        ));
    }

    let offset = usize::try_from(address_range.start - base_range.start).map_err(|_| {
        remote_memory_error(
            "subrange conversion",
            format!(
                "Remote subrange offset does not fit usize: 0x{:x}..0x{:x}",
                address_range.start, address_range.end
            ),
        )
    })?;
    let len = usize::try_from(address_range.end - address_range.start).map_err(|_| {
        remote_memory_error(
            "subrange conversion",
            format!(
                "Remote subrange length does not fit usize: 0x{:x}..0x{:x}",
                address_range.start, address_range.end
            ),
        )
    })?;

    Ok((offset, len))
}

/// Locally mapped pages released with `mach_vm_deallocate` on drop.
struct VmMapping {
    data: NonNull<u8>,
    data_size: usize,
}

impl VmMapping {
    fn new(data: mach_vm_address_t, data_size: usize) -> Result<Self> {
        let data = NonNull::new(data as *mut u8).ok_or_else(|| {
            deallocate_pages(data, data_size as mach_vm_size_t);
            remote_memory_error("mapping", "mach_vm_remap returned a null mapping")
        })?;
        Ok(Self { data, data_size })
    }

    fn get_slice(&self, offset: usize, len: usize) -> Result<&[u8]> {
        let end = offset.checked_add(len).ok_or_else(|| {
            remote_memory_error(
                "slice validation",
                format!(
                    "VmMapping slice overflow: offset={offset}, len={len}, size={}",
                    self.data_size
                ),
            )
        })?;
        if end > self.data_size {
            return Err(remote_memory_error(
                "slice validation",
                format!(
                    "VmMapping slice out of bounds: offset={offset}, len={len}, size={}",
                    self.data_size
                ),
            ));
        }

        // SAFETY: `VmMapping` keeps this in-bounds local range accessible. This
        // assumes the target does not modify the shared remap while the slice lives.
        Ok(unsafe { std::slice::from_raw_parts(self.data.as_ptr().add(offset), len) })
    }

    fn validated_slice(&self, offset: usize, len: usize) -> &[u8] {
        debug_assert!(offset
            .checked_add(len)
            .is_some_and(|end| end <= self.data_size));
        // SAFETY: VmSubData computes this range from the remapped pages and keeps
        // them accessible. This assumes the target does not modify the shared remap
        // while the slice lives.
        unsafe { std::slice::from_raw_parts(self.data.as_ptr().add(offset), len) }
    }
}

impl Drop for VmMapping {
    fn drop(&mut self) {
        deallocate_pages(
            self.data.as_ptr() as mach_vm_address_t,
            self.data_size as mach_vm_size_t,
        );
    }
}

// SAFETY: moving `VmMapping` transfers its local mapping. The pointer stays valid
// until drop, and no slice can outlive the mapping.
unsafe impl Send for VmMapping {}

// SAFETY: Rust access through `&VmMapping` only creates shared slices. This relies
// on the target not modifying the shared remap while any such slice lives. The type
// does not enforce that condition.
unsafe impl Sync for VmMapping {}

/// Cached read-only access to memory in a foreign process.
///
/// Remapped pages are cached and reused across reads to avoid repeated
/// `mach_vm_remap` calls for the same address ranges.
/// Caches sorted, non-overlapping remapped ranges from a foreign process.
pub(crate) struct ForeignMemory {
    task: mach_port_t,
    epoch: u64,
    data: Vec<CachedForeignVmData>,
}

/// A cached remap tagged with its most recent capture epoch.
struct CachedForeignVmData {
    memory: ForeignVmData,
    last_used: u64,
}

impl ForeignMemory {
    /// Create a new memory accessor for the given Mach task.
    #[must_use]
    pub(crate) fn new(task: mach_port_t) -> Self {
        Self {
            task,
            epoch: 0,
            data: Vec::new(),
        }
    }

    /// Start a new capture and drop mappings that were not used by the
    /// immediately preceding capture.
    pub(crate) fn begin_capture(&mut self) {
        if self.epoch == u64::MAX {
            self.data.clear();
            self.epoch = 1;
            return;
        }
        self.epoch += 1;
        let previous = self.epoch - 1;
        self.data.retain(|cached| cached.last_used >= previous);
    }

    /// Read a u64 from the target process at the given address.
    ///
    /// # Errors
    /// Returns an error if the memory cannot be remapped or read.
    pub(crate) fn read_u64_at_address(&mut self, address: u64) -> Result<u64> {
        let end = checked_range_end(address, 8, "Address overflow reading u64")?;
        let slice = self.get_slice(address..end)?;
        let bytes: [u8; 8] = slice.try_into().map_err(|_| {
            remote_memory_error("decode", format!("failed to decode u64 at 0x{address:x}"))
        })?;
        Ok(u64::from_ne_bytes(bytes))
    }

    /// Copy up to `max_len` bytes starting at `address`, stopping at the first unreadable page.
    ///
    /// This intentionally remaps the prefix one page-bounded chunk at a time.
    /// Large aligned stack windows often cross guard pages on macOS, so a
    /// whole-range remap is less robust than gathering the readable prefix.
    ///
    /// # Errors
    /// Returns an error if no bytes can be read at all.
    pub(super) fn copy_prefix_into(
        &mut self,
        address: u64,
        max_len: usize,
        mut buffer: Vec<u8>,
    ) -> Result<Vec<u8>> {
        buffer.clear();
        if max_len == 0 {
            return Ok(buffer);
        }

        if buffer.capacity() < max_len {
            buffer.reserve(max_len);
        }
        let mut offset = 0usize;
        let requested_end = address
            .checked_add(max_len as u64)
            .ok_or_else(|| remote_memory_error("range validation", "range overflowed"))?;

        while offset < max_len {
            let start = address + offset as u64;
            let end = requested_end.min(page_end(start)?);

            match self.get_slice(start..end) {
                Ok(slice) => {
                    buffer.extend_from_slice(slice);
                    offset += slice.len();
                }
                Err(_) => break,
            }
        }

        if buffer.is_empty() {
            Err(remote_memory_error(
                "remap",
                format!("Failed to remap any remote memory at 0x{address:x}"),
            ))
        } else {
            Ok(buffer)
        }
    }

    /// Get a read-only slice of memory in the target process.
    ///
    /// # Errors
    /// Returns an error if the range cannot be remapped.
    fn get_slice(&mut self, range: Range<u64>) -> Result<&[u8]> {
        let vm_data = self.get_data_for_range(range.clone())?;
        vm_data.get_slice(range)
    }

    fn get_data_for_range(&mut self, address_range: Range<u64>) -> Result<&ForeignVmData> {
        let first_byte_addr = address_range.start;
        let last_byte_addr = address_range
            .end
            .checked_sub(1)
            .ok_or_else(|| remote_memory_error("range validation", "empty range"))?;
        if let Some(index) = self.data.iter().position(|cached| {
            cached.memory.address_range.start <= first_byte_addr
                && cached.memory.address_range.end > last_byte_addr
        }) {
            // A hit keeps the mapping for this capture and the next one.
            self.data[index].last_used = self.epoch;
            return Ok(&self.data[index].memory);
        }

        let start_addr = trunc_page(first_byte_addr);
        let end_addr = page_end(last_byte_addr)?;
        let data = ForeignVmData::map_from_task(self.task, start_addr, end_addr - start_addr)?;

        // Preserve sorted, non-overlapping cache ranges. The new page range
        // replaces every cached range that intersects it.
        let replace_from = self
            .data
            .partition_point(|cached| cached.memory.address_range.end <= start_addr);
        let replace_to = self
            .data
            .partition_point(|cached| cached.memory.address_range.start < end_addr);
        self.data.splice(
            replace_from..replace_to,
            std::iter::once(CachedForeignVmData {
                memory: data,
                last_used: self.epoch,
            }),
        );
        Ok(&self.data[replace_from].memory)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_subrange_accepts_in_bounds_ranges() {
        let (offset, len) = resolve_subrange(&(0x1000..0x2000), &(0x1080..0x10a0)).unwrap();
        assert_eq!((offset, len), (0x80, 0x20));
    }

    #[test]
    fn resolve_subrange_rejects_start_before_base() {
        let err = resolve_subrange(&(0x1000..0x2000), &(0x0fff..0x1010)).unwrap_err();
        assert!(err.to_string().contains("outside mapping"));
    }

    #[test]
    fn resolve_subrange_rejects_end_after_base() {
        let err = resolve_subrange(&(0x1000..0x2000), &(0x1ff0..0x2001)).unwrap_err();
        assert!(err.to_string().contains("outside mapping"));
    }

    #[test]
    fn resolve_subrange_rejects_reversed_ranges() {
        let ascending = 0x1000..0x1100;
        let reversed = ascending.end..ascending.start;
        let err = resolve_subrange(&(0x1000..0x2000), &reversed).unwrap_err();
        assert!(err.to_string().contains("start exceeds end"));
    }

    #[test]
    fn read_u64_at_address_rejects_overflow() {
        let mut memory = ForeignMemory::new(0);
        let err = memory.read_u64_at_address(u64::MAX - 7).unwrap_err();
        assert!(err.to_string().contains("Address overflow reading u64"));
    }

    #[test]
    fn capture_epoch_overflow_drops_cached_state_and_restarts() {
        let mut memory = ForeignMemory::new(0);
        memory.epoch = u64::MAX;

        memory.begin_capture();

        assert_eq!(memory.epoch, 1);
        assert!(memory.data.is_empty());
    }
}
