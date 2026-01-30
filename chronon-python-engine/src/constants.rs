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

pub const SIZEOF_BYTES_OBJ: usize = 64;
pub const SIZEOF_CODE_OBJ: usize = 256;
pub const SIZEOF_GEN_OBJ: usize = 256;
pub const SIZEOF_INTERP_FRAME: usize = 128;
pub const SIZEOF_LLIST_NODE: usize = 16;
pub const SIZEOF_PYOBJECT: usize = 16;
pub const SIZEOF_THREAD_STATE: usize = 1024;
pub const SIZEOF_TYPE_OBJ: usize = 512;
pub const SIZEOF_UNICODE_OBJ: usize = 80;
pub const SIZEOF_LONG_OBJ: usize = 48;
pub const SIZEOF_GC_RUNTIME_STATE: usize = 512;
pub const SIZEOF_INTERPRETER_STATE: usize = 4096;

pub const MAX_TLBC_SIZE: usize = 2048;
pub const MAX_PYLONG_DIGITS: usize = 10_000;
pub const INTERP_STATE_BUFFER_SIZE: usize = 8192;
pub const FRAME_CACHE_MAX_THREADS: usize = 32;
pub const FRAME_CACHE_MAX_FRAMES: usize = 1024;
pub const DEFAULT_NATIVE_STACK_SIZE: usize = 128 * 1024;
