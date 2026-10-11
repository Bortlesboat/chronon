//! Binary profile format for profiling data.
//!
//! `writer` and `reader` handle file framing, interned tables, and metadata.
//! `columnar` owns the independent sample-block protocol and stack history.

mod columnar;
mod error;
mod frame_encoding;
mod header;
mod metadata;
mod reader;
mod tables;
mod types;
mod varint;
mod writer;

#[cfg(test)]
use chronon_model::{NativeThreadId, ThreadStatus};
pub use error::{Error, Result};
pub use frame_encoding::FrameEncoding;
pub use reader::{ProfileReader, ReaderStats, ReplayCursor, SampleCursor};
pub use types::{
    DecodedSample, FrameKind, ProfileFrame, ProfileFramePosition, ProfileProcessId, ProfileSample,
    RepeatRunRef, ReplayRecordRef, ResolvedFrame, SampleRef, StatusCounts,
};
pub use writer::{ProfileWriter, WriteOptions};

fn copy_string(value: &str) -> Result<String> {
    let mut owned = String::new();
    owned
        .try_reserve_exact(value.len())
        .map_err(|_| Error::ResourceLimit("string byte length"))?;
    owned.push_str(value);
    Ok(owned)
}

#[cfg(test)]
fn write_test_sample<W: std::io::Write + std::io::Seek>(
    writer: &mut ProfileWriter<W>,
    thread_id: NativeThreadId,
    process_id: ProfileProcessId,
    timestamp_us: u64,
    status: ThreadStatus,
    frames: &[(&str, &str, i32)],
) -> Result<()> {
    let frame_indices = frames
        .iter()
        .map(|(file, func, line)| {
            writer.intern_frame_with_position(file, func, ProfileFramePosition::line_only(*line))
        })
        .collect::<Result<Vec<_>>>()?;
    writer.write_sample_raw(thread_id, process_id, timestamp_us, status, &frame_indices)
}
