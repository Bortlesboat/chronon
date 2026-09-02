//! Passive Python frame records shared by unwinders and output consumers.

use std::rc::Rc;

use crate::RemoteAddress;

/// Marker string used for synthetic frames without a source location.
pub const SYNTHETIC_FILENAME: &str = "~";

/// Source code location information. Negative values mean unknown.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LocationInfo {
    pub lineno: i32,
    pub end_lineno: i32,
    pub column: i32,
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
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct EntryFrameState(usize);

impl EntryFrameState {
    pub const NONE: Self = Self(0);
    pub const PENDING: Self = Self(1);

    #[inline]
    #[must_use]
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
    pub fn address(self) -> Option<RemoteAddress> {
        (self.0 > Self::PENDING.0).then(|| RemoteAddress::new(self.0))
    }

    #[inline]
    #[must_use]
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
    pub file_name: Rc<str>,
    pub location: LocationInfo,
    pub func_name: Rc<str>,
    pub opcode: Option<u8>,
    pub entry_frame: EntryFrameState,
    pub basename_start: u32,
}

impl FrameInfo {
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
    pub fn basename(&self) -> &str {
        &self.file_name[self.basename_start()..]
    }

    #[inline]
    #[must_use]
    pub fn basename_start(&self) -> usize {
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
