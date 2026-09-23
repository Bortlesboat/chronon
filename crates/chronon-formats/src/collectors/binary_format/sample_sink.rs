use std::fs::File;
use std::io::{Seek, SeekFrom, Write};

use super::error::{Error, Result};

/// Disk-backed sink for encoded sample bytes.
///
/// Keeps peak resident memory bounded regardless of profile duration.
///
/// The operating system unlinks the temporary file when it closes. Each copy
/// rewinds the file first, so the same sample stream can be used for repeated
/// snapshots. Copy methods return the number of bytes written to the output.
pub(super) struct SampleSink {
    file: File,
    committed_len: u64,
}

impl SampleSink {
    pub(super) fn new() -> Result<Self> {
        Ok(Self {
            file: tempfile::tempfile_in(std::env::temp_dir())?,
            committed_len: 0,
        })
    }

    pub(super) fn write_chunk(&mut self, bytes: &[u8]) -> Result<()> {
        self.file.seek(SeekFrom::Start(self.committed_len))?;
        if let Err(error) = self.file.write_all(bytes) {
            self.file.set_len(self.committed_len)?;
            return Err(error.into());
        }
        self.committed_len += bytes.len() as u64;
        Ok(())
    }

    pub(super) fn copy_plain_into<W: Write + Seek>(&mut self, out: &mut W) -> Result<u64> {
        self.file.seek(SeekFrom::Start(0))?;
        let start = out.stream_position()?;
        std::io::copy(&mut self.file, out)?;
        let end = out.stream_position()?;
        Ok(end.saturating_sub(start))
    }

    pub(super) fn copy_zstd_into<W: Write + Seek>(
        &mut self,
        out: &mut W,
        level: i32,
    ) -> Result<u64> {
        self.file.seek(SeekFrom::Start(0))?;
        let start = out.stream_position()?;
        let mut encoder = zstd::stream::Encoder::new(&mut *out, level)
            .map_err(|e| Error::Io(std::io::Error::other(e)))?;
        std::io::copy(&mut self.file, &mut encoder)?;
        encoder
            .finish()
            .map_err(|e| Error::Io(std::io::Error::other(e)))?;
        let end = out.stream_position()?;
        Ok(end.saturating_sub(start))
    }
}
