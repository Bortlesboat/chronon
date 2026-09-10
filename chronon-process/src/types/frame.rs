//! Passive Python frame records shared by unwinders and output consumers.

use std::rc::Rc;

use crate::RemoteAddress;

/// Marker string used for synthetic frames without a source location.
pub const SYNTHETIC_FILENAME: &str = "~";

/// Source code location information. Negative values mean unknown.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LocationInfo {
    /// Start line, or a negative value when unknown.
    pub lineno: i32,
    /// End line, or a negative value when unknown.
    pub end_lineno: i32,
    /// Start column, or a negative value when unknown.
    pub column: i32,
    /// End column, or a negative value when unknown.
    pub end_column: i32,
}

impl LocationInfo {
    #[inline]
    #[must_use]
    pub fn line(&self) -> Option<i32> {
        Self::known(self.lineno)
    }

    #[inline]
    #[must_use]
    pub fn end_line(&self) -> Option<i32> {
        Self::known(self.end_lineno)
    }

    #[inline]
    #[must_use]
    pub fn column(&self) -> Option<i32> {
        Self::known(self.column)
    }

    #[inline]
    #[must_use]
    pub fn end_column(&self) -> Option<i32> {
        Self::known(self.end_column)
    }

    #[inline]
    fn known(value: i32) -> Option<i32> {
        (value >= 0).then_some(value)
    }
}

/// Structural metadata for the Python group that starts at a frame.
///
/// Zero means no group, one means that the group address is not known yet, and
/// larger values store the remote entry-frame address.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct EntryFrameState(usize);

impl EntryFrameState {
    /// The frame does not start a Python entry-frame group.
    pub const NONE: Self = Self(0);
    /// The frame starts a group, but its remote entry-frame address is unknown.
    pub const PENDING: Self = Self(1);

    #[inline]
    #[must_use]
    /// Store the aligned, non-null address of a complete entry frame.
    ///
    /// # Panics
    ///
    /// Panics if the address is zero or one. Valid remote pointers cannot use
    /// either reserved value.
    pub fn complete(address: impl Into<RemoteAddress>) -> Self {
        let address = address.into().as_usize();
        assert!(
            address > Self::PENDING.0,
            "entry frames are aligned non-null pointers"
        );
        Self(address)
    }

    #[inline]
    #[must_use]
    /// Return the completed remote address, if this state stores one.
    pub fn address(self) -> Option<RemoteAddress> {
        (self.0 > Self::PENDING.0).then(|| RemoteAddress::new(self.0))
    }

    #[inline]
    #[must_use]
    /// Test whether group completion still needs an entry-frame address.
    pub fn is_pending(self) -> bool {
        self == Self::PENDING
    }
}

impl std::fmt::Debug for EntryFrameState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            0 => f.write_str("None"),
            1 => f.write_str("Pending"),
            address => f
                .debug_tuple("Complete")
                .field(&RemoteAddress::new(address))
                .finish(),
        }
    }
}

/// Python stack frame information.
#[derive(Debug, Clone, PartialEq)]
pub struct FrameInfo {
    /// Python source path or the synthetic filename marker.
    pub file_name: Rc<str>,
    /// Source span reported by Python runtime metadata.
    pub location: LocationInfo,
    /// Python function name or synthetic frame text.
    pub func_name: Rc<str>,
    /// Bytecode opcode at the captured instruction, when available.
    pub opcode: Option<u8>,
    /// Python entry-frame grouping state.
    pub entry_frame: EntryFrameState,
    /// Byte offset of the basename, or `u32::MAX` when the offset did not fit.
    /// Other values must be valid UTF-8 boundaries within `file_name`.
    pub basename_start: u32,
}

impl FrameInfo {
    /// Create a marker frame with no source location or entry-frame group.
    #[must_use]
    pub fn synthetic(marker: &str) -> Self {
        Self {
            file_name: SYNTHETIC_FILENAME.into(),
            location: LocationInfo {
                lineno: -1,
                end_lineno: -1,
                column: -1,
                end_column: -1,
            },
            func_name: marker.into(),
            opcode: None,
            entry_frame: EntryFrameState::NONE,
            basename_start: 0,
        }
    }

    #[inline]
    #[must_use]
    /// Return the source basename cached by `basename_start`.
    ///
    /// # Panics
    ///
    /// Panics if a manually constructed frame contains an invalid cached offset.
    pub fn basename(&self) -> &str {
        &self.file_name[self.basename_start()..]
    }

    #[inline]
    #[must_use]
    pub fn basename_start(&self) -> usize {
        // Long paths use the sentinel and pay for a fresh scan only on access.
        if self.basename_start == u32::MAX {
            crate::basename_start(&self.file_name)
        } else {
            self.basename_start as usize
        }
    }

    #[inline]
    #[must_use]
    pub fn is_func(&self, name: &str) -> bool {
        self.func_name.as_ref() == name
    }

    #[inline]
    #[must_use]
    pub fn is_file(&self, name: &str) -> bool {
        self.file_name.as_ref() == name
    }

    #[inline]
    #[must_use]
    pub fn is_synthetic(&self) -> bool {
        self.file_name.as_ref() == SYNTHETIC_FILENAME
    }
}
