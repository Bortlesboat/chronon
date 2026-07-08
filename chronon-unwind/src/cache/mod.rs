//! Caches that reduce repeated remote-memory work during unwinding.
//!
//! Repeated sampling revisits the same code objects and often the same Python
//! frame chains. This module keeps the caches that make that fast:
//! `frame.rs` reuses previously seen stacks, `code_object.rs` memoizes parsed
//! code-object metadata, and `tlbc.rs` caches thread-local bytecode copies for
//! free-threaded Python runtimes.

pub mod code_object;
pub mod frame;
mod python;
pub mod tlbc;

pub use code_object::{CachedCodeMetadata, CodeObjectCache, CodeObjectCacheStats};
pub use frame::{FrameCache, FrameCacheConfig, FrameCacheStats};
pub(crate) use python::PythonCaches;
pub use tlbc::{TLBCCache, TLBCCacheEntry, TLBCCacheStats, MAX_TLBC_SIZE};
