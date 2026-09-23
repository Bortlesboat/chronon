//! Buffer size constants for reading remote Python structures.
//!
//! These are hardcoded because either normally the actual structs
//! are much bigger that what we need and copying them is ridiculusly
//! expensive and because we still want to ensure we can have static
//! buffers in the stack for them, which makes handling so much easier.
//!
//! Note these sizes must be able to fit the bigger version of the struct
//! per Python version.
//!
//! You may think this is bad but I assure you is so much better than random
//! stupid vectors everywhere.

pub(crate) const SIZEOF_BYTES_OBJ: usize = 64;
pub(crate) const SIZEOF_CODE_OBJ: usize = 256;
pub(crate) const SIZEOF_GEN_OBJ: usize = 256;
/// Maximum interpreter-frame prefix copied from the target.
pub const SIZEOF_INTERP_FRAME: usize = 128;
/// Maximum thread-state prefix copied from the target.
pub const SIZEOF_THREAD_STATE: usize = 1024;
pub(crate) const SIZEOF_TYPE_OBJ: usize = 512;
pub(crate) const SIZEOF_UNICODE_OBJ: usize = 80;
pub(crate) const SIZEOF_LONG_OBJ: usize = 48;
pub(crate) const SIZEOF_GC_RUNTIME_STATE: usize = 512;

/// Reject corrupt `PyLong` values before they cause excessive work or allocation.
pub(crate) const MAX_PYLONG_DIGITS: usize = 10_000;
/// Maximum interpreter-state prefix copied from the target.
pub const INTERP_STATE_BUFFER_SIZE: usize = 8192;
