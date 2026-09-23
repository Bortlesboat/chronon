//! Bounded, windowed reads for fixed-width arrays in a remote process.

use chronon_process::{ProcessMemory, RemoteAddress};
use std::ops::Range;

/// Maximum items requested by an automatic window refill.
const CHUNK_ITEMS: usize = 32;

#[derive(Clone, Copy)]
/// Decides what a cursor observes when the requested item cannot be read.
enum ReadFailure {
    /// Return the read error to the caller.
    Propagate,
    /// Treat the unreadable item as the end of the array.
    ReturnEnd,
}

/// A fixed-width remote array with a reusable, bounded read window.
///
/// A failed wide read is retried for the requested item only. The caller picks
/// whether failure of that item is an error or the end of the remote array.
pub(super) struct RemoteArray {
    /// Target base address; null is treated as an empty array.
    base: RemoteAddress,
    /// Byte offset from `base` to the first item.
    base_offset: usize,
    /// Fixed byte width of one item, also used as the target stride.
    item_size: usize,
    /// Logical item bound, which a caller may reduce with a scan limit.
    len: usize,
    /// Result to expose after the single-item fallback also fails.
    failure: ReadFailure,
    /// Half-open logical item indexes represented by `bytes`.
    loaded: Range<usize>,
    /// Local copy of the loaded window, retaining capacity across refills.
    bytes: Vec<u8>,
}

impl RemoteArray {
    /// Creates an array whose item-read failures are returned to the caller.
    pub(super) fn new(base: RemoteAddress, item_size: usize, len: usize) -> Self {
        Self::with_failure(base, 0, item_size, len, ReadFailure::Propagate)
    }

    /// Creates an array whose item-read failures end iteration.
    pub(super) fn ending_on_error(base: RemoteAddress, item_size: usize, len: usize) -> Self {
        Self::with_failure(base, 0, item_size, len, ReadFailure::ReturnEnd)
    }

    /// Creates an error-propagating array at an offset from `base`.
    pub(super) fn new_at_offset(
        base: RemoteAddress,
        base_offset: usize,
        item_size: usize,
        len: usize,
    ) -> Self {
        Self::with_failure(base, base_offset, item_size, len, ReadFailure::Propagate)
    }

    fn with_failure(
        base: RemoteAddress,
        base_offset: usize,
        item_size: usize,
        len: usize,
        failure: ReadFailure,
    ) -> Self {
        Self {
            base,
            base_offset,
            item_size,
            len,
            failure,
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
    ) -> crate::Result<Option<&[u8]>> {
        if !self.ensure(handle, index)? {
            return Ok(None);
        }
        Ok(self.item(index))
    }

    /// Ensures that the window contains `index`.
    pub(super) fn ensure<P: ProcessMemory>(
        &mut self,
        handle: &P,
        index: usize,
    ) -> crate::Result<bool> {
        if self.loaded.contains(&index) {
            return Ok(true);
        }
        self.reload(handle, index, CHUNK_ITEMS)
    }

    pub(super) fn contains(&self, index: usize) -> bool {
        self.loaded.contains(&index)
    }

    /// Replaces the window with at most `max_items` items starting at `index`.
    ///
    /// If the wide read fails, this retries only the requested item before
    /// applying the configured failure policy.
    pub(super) fn reload<P: ProcessMemory>(
        &mut self,
        handle: &P,
        index: usize,
        max_items: usize,
    ) -> crate::Result<bool> {
        if self.base.is_null() || index >= self.len || max_items == 0 {
            self.clear_at(index);
            return Ok(false);
        }

        let offset = index
            .checked_mul(self.item_size)
            .ok_or_else(|| crate::Error::InvalidData("remote array offset overflow".to_string()))?;
        let base = crate::types::checked_remote_add(self.base, self.base_offset)?;
        let addr = crate::types::checked_remote_add(base, offset)?;
        let requested = (self.len - index).min(max_items);
        self.bytes
            .resize(requested.saturating_mul(self.item_size), 0);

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

    /// Clears the failed window and applies the configured failure policy.
    fn handle_read_error(&mut self, index: usize, error: crate::Error) -> crate::Result<bool> {
        self.clear_at(index);
        match self.failure {
            ReadFailure::Propagate => Err(error),
            ReadFailure::ReturnEnd => Ok(false),
        }
    }

    /// Clears the buffered bytes and leaves an empty window at `index`.
    fn clear_at(&mut self, index: usize) {
        self.bytes.clear();
        self.loaded = index..index;
    }
}
