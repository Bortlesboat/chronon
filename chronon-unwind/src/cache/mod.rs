//! Cached state used while unwinding.
//!
//! `frame_store.rs` keeps caller chains, `CodeTable` keeps parsed code-object
//! metadata, and `tlbc.rs` maps free-threaded bytecode copies.

mod frame_store;
mod python;
mod tlbc;

pub use chronon_python_engine::intern::{CodeTableStats, InternerStats};
pub(crate) use frame_store::{
    CacheLookup, CachedTailCandidate, FrameBookmark, FrameCache, FrameWalkBuffer,
};
pub use frame_store::{FrameCacheConfig, FrameCacheStats, MissCause};
pub(crate) use python::PythonCaches;
pub use tlbc::TLBCCacheStats;
pub(crate) use tlbc::{TLBCCache, TLBCCacheEntry, MAX_TLBC_SIZE};
