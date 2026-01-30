//! Cache module - optimizations for repeated remote memory reads.
//!
//! Reading remote process memory is expensive (~1μs per syscall). Without caching,
//! collecting a 50-frame stack trace would require ~250 memory reads taking ~250μs,
//! limiting us to ~4000 samples/sec. With caching, we can achieve 10,000+ samples/sec.
//!
//! The frame cache (`frame.rs`) caches entire stack traces per thread, using Python's
//! `last_profiled_frame` field to detect unchanged stacks. The code object cache
//! (`code_object.rs`) caches parsed code object metadata since code objects are
//! immutable in Python. The TLBC cache (`tlbc.rs`) handles free-threaded Python
//! (3.13+ nogil) where each thread has its own bytecode copy. The buffer pool
//! (`pool.rs`) pre-allocates byte buffers for zero-allocation operation.

pub mod code_object;
pub mod frame;
pub mod tlbc;

pub use code_object::{CachedCodeMetadata, CodeObjectCache};
pub use frame::{FrameCache, FrameCacheConfig, FrameCacheLookup};
pub use tlbc::{TLBCCache, TLBCCacheEntry, MAX_TLBC_SIZE};
