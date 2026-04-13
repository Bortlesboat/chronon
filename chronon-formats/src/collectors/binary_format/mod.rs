//! Binary profile format for profiling data.

pub mod encoding;
pub mod error;
pub mod header;
pub mod reader;
mod sample_sink;
pub mod tables;
pub mod types;
pub mod varint;
pub mod writer;

pub use error::{Error, Result};
pub use header::{
    CompressionType, Footer, Header, COMPRESSION_NONE, COMPRESSION_ZSTD, MAGIC, VERSION,
};
pub use reader::{LendingIterator, ProfileReader, ReaderStats, ReplayCursor, SampleCursor};
pub use types::{
    FrameKind, ProfileFrame, ProfileFramePosition, ProfileFramePosition as FramePosition,
    ProfileSample, RepeatRunRef, ReplayRecordRef, SampleRef, StackEncoding, StatusFlags,
};
pub use writer::{Compression, ProfileWriter, WriteOptions};
