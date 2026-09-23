//! Captured CPython stack-chunk types.

use chronon_process::RemoteAddress;

/// Information about a captured stack chunk.
pub struct StackChunkInfo {
    pub remote_addr: RemoteAddress,
    pub size: usize,
    /// Complete local copy. Its length is equal to `size`.
    pub local_copy: Vec<u8>,
}

/// Stack chunk list - just a Vec of chunks.
pub type StackChunkList = Vec<StackChunkInfo>;
