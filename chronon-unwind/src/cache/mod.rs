//! Caches that reduce repeated remote-memory work during unwinding.
//!
//! Repeated sampling revisits the same code objects and often the same Python
//! frame chains. This module keeps the caches that make that fast:
//! `frame.rs` reuses previously seen stacks, `code_object.rs` memoizes parsed
//! code-object metadata, and `tlbc.rs` caches thread-local bytecode copies for
//! free-threaded Python runtimes.

pub mod code_object;
pub mod frame;
pub mod tlbc;

pub use code_object::{CachedCodeMetadata, CodeObjectCache};
pub use frame::{FrameCache, FrameCacheConfig, FrameCacheLookup};
pub use tlbc::{TLBCCache, TLBCCacheEntry, MAX_TLBC_SIZE};
