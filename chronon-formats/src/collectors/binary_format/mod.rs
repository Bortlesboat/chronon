//! Binary profile format for profiling data.

pub mod encoding;
pub mod error;
mod fields;
pub mod header;
pub mod metadata;
pub mod reader;
mod sample_sink;
pub mod tables;
pub mod types;
pub mod varint;
pub mod writer;

pub use chronon_unwind::NativeThreadId;
pub use error::{Error, Result};
pub use header::{Footer, Header, COMPRESSION_NONE, COMPRESSION_ZSTD, MAGIC, VERSION};
pub use metadata::{read_capture_metadata, write_capture_metadata};
pub use reader::{LendingIterator, ProfileReader, ReaderStats, ReplayCursor, SampleCursor};
pub use types::{
    FrameKind, ProfileFrame, ProfileFramePosition, ProfileFramePosition as FramePosition,
    ProfileProcessId, ProfileSample, RepeatRunRef, ReplayRecordRef, ResolvedFrame, SampleRef,
    StackEncoding, StatusCounts, StatusFlags,
};
pub use writer::{Compression, ProfileWriter, WriteOptions};

pub(crate) fn copy_string(value: &str) -> Result<String> {
    let mut owned = String::new();
    owned
        .try_reserve_exact(value.len())
        .map_err(|_| Error::ResourceLimit("string byte length"))?;
    owned.push_str(value);
    Ok(owned)
}
