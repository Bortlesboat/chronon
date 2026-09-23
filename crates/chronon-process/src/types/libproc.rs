//! macOS libproc thread handles.

use std::fmt;

/// A libproc thread handle used by macOS process-info APIs.
///
/// This is distinct from the system-wide [`NativeThreadId`](crate::NativeThreadId) reported by Mach.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct LibprocThreadHandle(u64);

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

impl fmt::Display for LibprocThreadHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}
