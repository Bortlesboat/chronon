use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use super::error::{Error, Result};

static SAMPLE_SPOOL_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Disk-backed sink for encoded sample bytes.
///
/// Keeps peak resident memory bounded regardless of profile duration.
pub(super) struct SampleSink {
    path: PathBuf,
    file: File,
    write_error: Option<String>,
}

impl SampleSink {
    pub(super) fn new() -> Result<Self> {
        let mut attempts = 0u32;
        let temp_dir = std::env::temp_dir();
        loop {
            let counter = SAMPLE_SPOOL_COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let path = temp_dir.join(format!("chronon-samples-{pid}-{counter}-{attempts}.tmp"));
            let opened = OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path);
            match opened {
                Ok(file) => {
                    return Ok(Self {
                        path,
                        file,
                        write_error: None,
                    });
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    attempts = attempts.saturating_add(1);
                    continue;
                }
                Err(err) => return Err(err.into()),
            }
        }
    }

    pub(super) fn write_chunk(&mut self, bytes: &[u8]) {
        if self.write_error.is_some() || bytes.is_empty() {
            return;
        }
        if let Err(err) = self.file.write_all(bytes) {
            self.write_error = Some(err.to_string());
        }
    }

    pub(super) fn has_write_error(&self) -> bool {
        self.write_error.is_some()
    }

    pub(super) fn take_write_error(&mut self) -> Option<Error> {
        self.write_error
            .take()
            .map(|msg| Error::Io(std::io::Error::other(msg)))
    }

    pub(super) fn copy_plain_into<W: Write + Seek>(&mut self, out: &mut W) -> Result<u64> {
        self.file.seek(SeekFrom::Start(0))?;
        let start = out.stream_position()?;
        std::io::copy(&mut self.file, out)?;
        let end = out.stream_position()?;
        Ok(end.saturating_sub(start))
    }

    #[cfg(feature = "compression")]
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

impl Drop for SampleSink {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}
