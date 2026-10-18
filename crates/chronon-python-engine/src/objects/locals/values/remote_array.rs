//! Bounded, windowed reads for fixed-width arrays in a remote process.

use crate::objects::capture::CaptureBudget;
use chronon_process::{ProcessMemory, RemoteAddress};
use std::ops::Range;

/// Maximum items requested by an automatic window refill.
const CHUNK_ITEMS: usize = 32;

/// A fixed-width remote array with a reusable, bounded read window.
///
/// A failed wide read is retried for the requested item only. A failed item
/// remains an error, so callers cannot mistake unreadable storage for its end.
pub(super) struct RemoteArray {
    /// Target base address. A nonempty array requires a non-null base.
    base: RemoteAddress,
    /// Byte offset from `base` to the first item.
    base_offset: usize,
    /// Fixed byte width of one item, also used as the target stride.
    item_size: usize,
    /// Logical item bound, which a caller may reduce with a scan limit.
    len: usize,
    /// Half-open logical item indexes represented by `bytes`.
    loaded: Range<usize>,
    /// Local copy of the loaded window, retaining capacity across refills.
    bytes: Vec<u8>,
}

impl RemoteArray {
    /// Creates an array whose item-read failures are returned to the caller.
    pub(super) fn new(base: RemoteAddress, item_size: usize, len: usize) -> Self {
        Self::new_at_offset(base, 0, item_size, len)
    }

    /// Creates an error-propagating array at an offset from `base`.
    pub(super) fn new_at_offset(
        base: RemoteAddress,
        base_offset: usize,
        item_size: usize,
        len: usize,
    ) -> Self {
        Self {
            base,
            base_offset,
            item_size,
            len,
            loaded: 0..0,
            bytes: Vec::new(),
        }
    }

    pub(super) const fn len(&self) -> usize {
        self.len
    }

    /// Reduces the readable length and clips any loaded window to the new bound.
    pub(super) fn limit_len(&mut self, len: usize) {
        self.len = self.len.min(len);
        if self.loaded.end > self.len {
            let loaded = self.len.saturating_sub(self.loaded.start);
            self.truncate_loaded(loaded);
        }
    }

    /// Returns one item, loading a bounded window when necessary.
    pub(super) fn get<P: ProcessMemory>(
        &mut self,
        handle: &P,
        index: usize,
        budget: &CaptureBudget,
    ) -> crate::Result<Option<&[u8]>> {
        if !self.ensure(handle, index, budget)? {
            return Ok(None);
        }
        Ok(self.item(index))
    }

    /// Ensures that the window contains `index`.
    pub(super) fn ensure<P: ProcessMemory>(
        &mut self,
        handle: &P,
        index: usize,
        budget: &CaptureBudget,
    ) -> crate::Result<bool> {
        if self.loaded.contains(&index) {
            return Ok(true);
        }
        self.reload(handle, index, CHUNK_ITEMS, budget)
    }

    pub(super) fn contains(&self, index: usize) -> bool {
        self.loaded.contains(&index)
    }

    /// Replaces the window with at most `max_items` items starting at `index`.
    ///
    /// If the wide read fails, this retries only the requested item and returns that error if the item is unreadable.
    pub(super) fn reload<P: ProcessMemory>(
        &mut self,
        handle: &P,
        index: usize,
        max_items: usize,
        budget: &CaptureBudget,
    ) -> crate::Result<bool> {
        if index >= self.len || max_items == 0 {
            self.clear_at(index);
            return Ok(false);
        }
        if self.base.is_null() || self.item_size == 0 {
            return Err(crate::Error::InvalidData(
                "nonempty remote array has an invalid base or stride".into(),
            ));
        }

        let offset = index
            .checked_mul(self.item_size)
            .ok_or_else(|| crate::Error::InvalidData("remote array offset overflow".to_string()))?;
        let base = crate::types::checked_remote_add(self.base, self.base_offset)?;
        let addr = crate::types::checked_remote_add(base, offset)?;
        let requested = (self.len - index).min(max_items);
        let bytes_len = requested
            .checked_mul(self.item_size)
            .ok_or_else(|| crate::Error::InvalidData("remote array window size overflow".into()))?;
        if bytes_len > self.bytes.capacity() {
            if !budget.reserve_storage(bytes_len) {
                return Err(crate::Error::InvalidData(
                    "remote array storage budget exhausted".into(),
                ));
            }
            self.bytes
                .try_reserve_exact(bytes_len - self.bytes.len())
                .map_err(|_| crate::Error::InvalidData("remote array allocation failed".into()))?;
        }
        self.bytes.resize(bytes_len, 0);

        let loaded = match handle.read(addr, &mut self.bytes) {
            Ok(()) => requested,
            Err(error) if requested == 1 => return self.handle_read_error(index, error.into()),
            Err(_) => {
                self.bytes.resize(self.item_size, 0);
                match handle.read(addr, &mut self.bytes) {
                    Ok(()) => 1,
                    Err(error) => return self.handle_read_error(index, error.into()),
                }
            }
        };
        self.loaded = index..index + loaded;
        Ok(true)
    }

    pub(super) fn loaded_len(&self) -> usize {
        self.loaded.len()
    }

    /// Keeps at most the first `len` items in the current window.
    pub(super) fn truncate_loaded(&mut self, len: usize) {
        let len = len.min(self.loaded.len());
        self.loaded.end = self.loaded.start.saturating_add(len);
        self.bytes.truncate(len.saturating_mul(self.item_size));
    }

    /// Borrows an item from the current window without reading remote memory.
    pub(super) fn item(&self, index: usize) -> Option<&[u8]> {
        if !self.loaded.contains(&index) {
            return None;
        }
        let offset = (index - self.loaded.start) * self.item_size;
        self.bytes.get(offset..offset + self.item_size)
    }

    /// Clears the failed window and preserves its read error.
    fn handle_read_error(&mut self, index: usize, error: crate::Error) -> crate::Result<bool> {
        self.clear_at(index);
        Err(error)
    }

    /// Clears the buffered bytes and leaves an empty window at `index`.
    fn clear_at(&mut self, index: usize) {
        self.bytes.clear();
        self.loaded = index..index;
    }
}

#[cfg(test)]
mod tests {
    use super::RemoteArray;
    use crate::objects::capture::{CaptureBudget, CaptureLimits};
    use chronon_process::RemoteAddress;
    use chronon_test_support::MockProcess;

    fn budget() -> CaptureBudget {
        CaptureBudget::new(CaptureLimits {
            work: 4096,
            storage: 4096,
            occurrences: 32,
        })
    }

    #[test]
    fn unreadable_item_is_not_the_end_of_a_nonempty_array() {
        let memory = MockProcess::new(0);
        let mut array = RemoteArray::new(RemoteAddress::new(0x1000), 8, 2);
        assert!(array.get(&memory, 0, &budget()).is_err());
        assert!(array.get(&memory, 2, &budget()).unwrap().is_none());
    }

    #[test]
    fn wide_read_fallback_preserves_the_readable_prefix() {
        let memory = MockProcess::new(0);
        memory.set_memory(0x1000, &17usize.to_ne_bytes());
        let mut array = RemoteArray::new(RemoteAddress::new(0x1000), 8, 2);
        assert_eq!(
            array.get(&memory, 0, &budget()).unwrap().unwrap(),
            &17usize.to_ne_bytes()
        );
        assert!(array.get(&memory, 1, &budget()).is_err());
    }

    #[test]
    fn null_storage_is_valid_only_for_an_empty_array() {
        let memory = MockProcess::new(0);
        let mut empty = RemoteArray::new(RemoteAddress::new(0), 8, 0);
        assert!(empty.get(&memory, 0, &budget()).unwrap().is_none());
        let mut nonempty = RemoteArray::new(RemoteAddress::new(0), 8, 1);
        assert!(nonempty.get(&memory, 0, &budget()).is_err());
    }

    #[test]
    fn denied_window_storage_does_not_allocate() {
        let memory = MockProcess::new(0);
        let budget = CaptureBudget::new(CaptureLimits {
            work: 100,
            storage: 0,
            occurrences: 1,
        });
        let mut array = RemoteArray::new(RemoteAddress::new(0x1000), 8, 2);
        assert!(array.get(&memory, 0, &budget).is_err());
        assert_eq!(array.bytes.capacity(), 0);
    }
}
