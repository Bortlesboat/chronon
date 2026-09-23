//! OS-specific handles and captured CPU registers.
//!
//! Platform-independent frame, stack, and address types live in `chronon-model`.

#[cfg(target_os = "macos")]
pub(crate) mod libproc;
pub(crate) mod registers;
