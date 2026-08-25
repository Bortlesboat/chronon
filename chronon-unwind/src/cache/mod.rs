//! Caches that reduce repeated remote-memory work during unwinding.
//!
//! Repeated sampling revisits the same code objects and often the same Python
//! frame chains. This module keeps the caches that make that fast:
//! `frame.rs` reuses previously seen stacks, `code_object.rs` memoizes parsed
//! code-object metadata, and `tlbc.rs` caches thread-local bytecode copies for
//! free-threaded Python runtimes.

mod code_object;
mod frame;
mod python;
mod tlbc;

pub use code_object::CodeObjectCacheStats;
pub(crate) use code_object::{CachedCodeMetadata, CodeObjectCache};
pub(crate) use frame::{FrameCache, FrameCacheExtension};
pub use frame::{FrameCacheConfig, FrameCacheStats};
pub(crate) use python::PythonCaches;
pub use tlbc::TLBCCacheStats;
pub(crate) use tlbc::{TLBCCache, TLBCCacheEntry, MAX_TLBC_SIZE};
