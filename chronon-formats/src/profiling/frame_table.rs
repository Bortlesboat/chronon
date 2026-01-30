//! Frame interning table.
//!
//! Stores unique frames (Python and native) with compact indices.

use rustc_hash::{FxBuildHasher, FxHashMap};

use super::StringId;

/// Index into the frame table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct FrameId(u32);

impl FrameId {
    /// Sentinel for invalid/uninitialized frame ID.
    pub const INVALID: FrameId = FrameId(u32::MAX);

    /// Get the index into the frame table.
    #[inline]
    #[must_use]
    pub fn index(self) -> usize {
        self.0 as usize
    }

    /// Check if this is the invalid sentinel.
    #[inline]
    #[must_use]
    pub fn is_invalid(self) -> bool {
        self.0 == u32::MAX
    }

    /// Create a new `FrameId` from a raw index.
    #[inline]
    pub(crate) fn new(index: usize) -> Self {
        debug_assert!(index < usize::try_from(u32::MAX).expect("u32 fits in usize"));
        FrameId(u32::try_from(index).expect("frame index must fit into u32"))
    }
}

impl std::fmt::Display for FrameId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.is_invalid() {
            write!(f, "FrameId(INVALID)")
        } else {
            write!(f, "FrameId({})", self.0)
        }
    }
}

impl From<usize> for FrameId {
    fn from(val: usize) -> Self {
        Self::new(val)
    }
}

/// Key for Python frame interning.
///
/// A Python frame is uniquely identified by its file, function, and location.
/// We use `StringId` values instead of strings for efficient hashing and comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PythonFrameKey {
    pub file_name_id: StringId,
    pub func_name_id: StringId,
    pub lineno: i32,
    pub end_lineno: i32,
    pub column: i32,
    pub end_column: i32,
    pub opcode: Option<u8>,
}

/// Stored frame data.
#[derive(Debug, Clone)]
pub enum StoredFrame {
    /// Python frame with interned strings.
    Python {
        file_name_id: StringId,
        func_name_id: StringId,
        lineno: i32,
        end_lineno: i32,
        column: i32,
        end_column: i32,
        opcode: Option<u8>,
        /// Whether this is an entry frame (boundary marker).
        is_entry: bool,
        /// Cached basename start offset.
        basename_start: u16,
    },
    /// Native frame before symbolization (just PC).
    NativeUnsymbolized { pc: u64 },
    /// Native frame after symbolization.
    NativeSymbolized {
        func_name_id: StringId,
        module_id: StringId,
        file_id: Option<StringId>,
        line: Option<u32>,
        pc: u64,
    },
}

impl StoredFrame {
    /// Check if this is a Python frame.
    #[inline]
    #[must_use]
    pub fn is_python(&self) -> bool {
        matches!(self, StoredFrame::Python { .. })
    }

    /// Check if this is a native frame (symbolized or not).
    #[inline]
    #[must_use]
    pub fn is_native(&self) -> bool {
        matches!(
            self,
            StoredFrame::NativeUnsymbolized { .. } | StoredFrame::NativeSymbolized { .. }
        )
    }

    /// Check if this is a symbolized native frame.
    #[inline]
    #[must_use]
    pub fn is_native_symbolized(&self) -> bool {
        matches!(self, StoredFrame::NativeSymbolized { .. })
    }

    /// Get PC if this is a native frame.
    #[inline]
    #[must_use]
    pub fn pc(&self) -> Option<u64> {
        match self {
            StoredFrame::NativeUnsymbolized { pc } | StoredFrame::NativeSymbolized { pc, .. } => {
                Some(*pc)
            }
            StoredFrame::Python { .. } => None,
        }
    }
}

/// Frame interning table.
///
/// Maps frame content to `FrameId` for deduplication.
pub struct FrameTable {
    /// Map from Python frame key to index.
    python_map: FxHashMap<PythonFrameKey, FrameId>,
    /// Map from PC to frame ID (for unsymbolized native frames).
    native_pc_map: FxHashMap<u64, FrameId>,
    /// Frames in insertion order.
    frames: Vec<StoredFrame>,
}

impl FrameTable {
    /// Create a new frame table with default capacity.
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(4096)
    }

    /// Create a new frame table with the specified capacity.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            python_map: FxHashMap::with_capacity_and_hasher(capacity, FxBuildHasher),
            native_pc_map: FxHashMap::with_capacity_and_hasher(capacity / 4, FxBuildHasher),
            frames: Vec::with_capacity(capacity),
        }
    }

    /// Intern a Python frame.
    ///
    /// If the frame already exists, returns the existing ID.
    /// Otherwise, stores the frame and returns a new ID.
    #[inline]
    pub fn intern_python(
        &mut self,
        key: PythonFrameKey,
        is_entry: bool,
        basename_start: u16,
    ) -> FrameId {
        if let Some(&id) = self.python_map.get(&key) {
            return id;
        }
        let id = FrameId::new(self.frames.len());
        self.python_map.insert(key, id);
        self.frames.push(StoredFrame::Python {
            file_name_id: key.file_name_id,
            func_name_id: key.func_name_id,
            lineno: key.lineno,
            end_lineno: key.end_lineno,
            column: key.column,
            end_column: key.end_column,
            opcode: key.opcode,
            is_entry,
            basename_start,
        });
        id
    }

    /// Intern an unsymbolized native frame (just PC).
    ///
    /// If the PC already exists, returns the existing ID.
    /// Otherwise, stores the frame and returns a new ID.
    #[inline]
    pub fn intern_native_pc(&mut self, pc: u64) -> FrameId {
        if let Some(&id) = self.native_pc_map.get(&pc) {
            return id;
        }
        let id = FrameId::new(self.frames.len());
        self.native_pc_map.insert(pc, id);
        self.frames.push(StoredFrame::NativeUnsymbolized { pc });
        id
    }

    #[inline]
    #[must_use]
    pub fn get(&self, id: FrameId) -> Option<&StoredFrame> {
        self.frames.get(id.index())
    }

    #[inline]
    pub fn get_mut(&mut self, id: FrameId) -> Option<&mut StoredFrame> {
        self.frames.get_mut(id.index())
    }

    /// Number of unique frames.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.frames.len()
    }

    /// Check if the table is empty.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// Iterate over all frames with their IDs.
    pub fn iter(&self) -> impl Iterator<Item = (FrameId, &StoredFrame)> {
        self.frames
            .iter()
            .enumerate()
            .map(|(i, f)| (FrameId::new(i), f))
    }

    /// Collect all unsymbolized PCs for batch symbolization.
    #[must_use]
    pub fn unsymbolized_pcs(&self) -> Vec<(FrameId, u64)> {
        self.frames
            .iter()
            .enumerate()
            .filter_map(|(i, f)| match f {
                StoredFrame::NativeUnsymbolized { pc } => Some((FrameId::new(i), *pc)),
                _ => None,
            })
            .collect()
    }

    /// Symbolize a native frame by ID.
    ///
    /// Converts an unsymbolized native frame to a symbolized one.
    pub fn symbolize_frame(
        &mut self,
        id: FrameId,
        func_name_id: StringId,
        module_id: StringId,
        file_id: Option<StringId>,
        line: Option<u32>,
    ) -> bool {
        if let Some(frame) = self.frames.get_mut(id.index()) {
            if let StoredFrame::NativeUnsymbolized { pc } = *frame {
                *frame = StoredFrame::NativeSymbolized {
                    func_name_id,
                    module_id,
                    file_id,
                    line,
                    pc,
                };
                return true;
            }
        }
        false
    }
}

impl Default for FrameTable {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_intern_python() {
        let mut table = FrameTable::new();

        let key1 = PythonFrameKey {
            file_name_id: StringId::INVALID, // pretend
            func_name_id: StringId::INVALID,
            lineno: 10,
            end_lineno: 10,
            column: 0,
            end_column: 0,
            opcode: None,
        };

        let id1 = table.intern_python(key1, false, 0);
        let id2 = table.intern_python(key1, false, 0); // duplicate

        assert_eq!(id1, id2);
        assert_eq!(table.len(), 1);
    }

    #[test]
    fn test_intern_native_pc() {
        let mut table = FrameTable::new();

        let id1 = table.intern_native_pc(0x1234_5678);
        let id2 = table.intern_native_pc(0x8765_4321);
        let id3 = table.intern_native_pc(0x1234_5678); // duplicate

        assert_eq!(id1, id3);
        assert_ne!(id1, id2);
        assert_eq!(table.len(), 2);

        let pcs = table.unsymbolized_pcs();
        assert_eq!(pcs.len(), 2);
    }

    #[test]
    fn test_symbolize_frame() {
        let mut table = FrameTable::new();

        let id = table.intern_native_pc(0x1234_5678);

        // Before symbolization
        assert!(matches!(
            table.get(id),
            Some(StoredFrame::NativeUnsymbolized { .. })
        ));

        // Symbolize
        let result =
            table.symbolize_frame(id, StringId::INVALID, StringId::INVALID, None, Some(42));
        assert!(result);

        // After symbolization
        assert!(matches!(
            table.get(id),
            Some(StoredFrame::NativeSymbolized { line: Some(42), .. })
        ));
    }

    #[test]
    fn test_frame_id_display() {
        let id = FrameId::from(42usize);
        assert_eq!(format!("{id}"), "FrameId(42)");
        assert_eq!(format!("{}", FrameId::INVALID), "FrameId(INVALID)");
    }

    #[test]
    fn test_frame_id_from_usize() {
        let id = FrameId::from(100usize);
        assert_eq!(id.index(), 100);
        assert!(!id.is_invalid());
    }
}
