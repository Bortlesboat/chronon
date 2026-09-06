//! Binary profile format for profiling data.

mod encoding;
mod error;
mod fields;
mod frame_encoding;
mod header;
mod metadata;
mod reader;
mod sample_sink;
mod tables;
mod types;
mod varint;
mod writer;

#[cfg(test)]
use chronon_process::{NativeThreadId, ThreadStatus};
pub use encoding::DecodedSample;
pub use error::{Error, Result};
pub use frame_encoding::FrameEncoding;
pub use reader::{ProfileReader, ReaderStats, ReplayCursor, SampleCursor};
pub use types::{
    FrameKind, ProfileFrame, ProfileFramePosition, ProfileProcessId, ProfileSample, RepeatRunRef,
    ReplayRecordRef, ResolvedFrame, SampleRef, StatusCounts,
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
