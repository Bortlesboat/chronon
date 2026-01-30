//! Binary profile format for profiling data.

pub mod encoding;
pub mod error;
pub mod header;
pub mod reader;
pub mod tables;
pub mod types;
pub mod varint;
pub mod writer;

pub use error::{Error, Result};
pub use header::{
    CompressionType, Footer, Header, COMPRESSION_NONE, COMPRESSION_ZSTD, MAGIC, VERSION,
};
pub use reader::{read_profile, ProfileReader, ReaderStats, SampleIterator};
pub use types::{
    Profile, ProfileFrame, ProfileSample, ResolvedFrame, ResolvedSample, StackEncoding, StatusFlags,
};
pub use writer::{Compression, FramePosition, ProfileWriter, WriteOptions};
