//! Binary profile writer.
//!
//! Interns strings and frames, appends sample blocks, and finalizes file metadata.

use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::rc::Rc;

use chronon_model::{NativeThreadId, ThreadStatus};
use rustc_hash::FxHashMap;

use super::columnar::BlockEncoder;
use super::copy_string;
use super::error::{Error, Result};
use super::header::COMPRESSION_ZSTD;
#[cfg(test)]
use super::header::HEADER_SIZE;
use super::header::{Footer, Header, COMPRESSION_NONE, FOOTER_SIZE};
use super::metadata;
use super::tables;
use super::types::{
    DecodedSample, FrameKind, ProfileFrame, ProfileFramePosition, ProfileProcessId,
};
use crate::collectors::capture::CaptureMetadata;

/// Buffer size for writing (512 KiB).
const WRITE_BUFFER_SIZE: usize = 512 * 1024;

struct FinalizeParts<'a> {
    compression: Compression,
    header: Header,
    strings: &'a [Rc<str>],
    frames: &'a [ProfileFrame],
    metadata: &'a CaptureMetadata,
    table_scratch: &'a mut Vec<u8>,
    sample_count: u32,
    thread_count: u32,
}

fn write_finalized<W: Write + Seek>(out: &mut W, parts: FinalizeParts<'_>) -> Result<()> {
    let FinalizeParts {
        compression,
        mut header,
        strings,
        frames,
        metadata,
        table_scratch,
        sample_count,
        thread_count,
    } = parts;

    // The writer already contains a placeholder header. Append variable-size
    // sections first so their offsets and the final file size are known.
    let string_table_offset = out.stream_position()?;

    table_scratch.clear();
    tables::write_string_table(strings, table_scratch)?;
    tables::write_table_section(out, table_scratch, compression == Compression::Zstd)?;
    let frame_table_offset = out.stream_position()?;

    table_scratch.clear();
    tables::write_frame_table(frames, table_scratch)?;
    tables::write_table_section(out, table_scratch, compression == Compression::Zstd)?;
    let frame_table_end = out.stream_position()?;

    let footer_offset = if metadata.is_empty() {
        header.metadata_offset = 0;
        frame_table_end
    } else {
        table_scratch.clear();
        metadata::write_capture_metadata(metadata, table_scratch)?;
        out.write_all(table_scratch)?;
        header.metadata_offset = frame_table_end;
        let metadata_size = u64::try_from(table_scratch.len())
            .map_err(|_| Error::IntegerOverflow("metadata size"))?;
        frame_table_end
            .checked_add(metadata_size)
            .ok_or(Error::IntegerOverflow("footer offset"))?
    };
    let total_file_size = footer_offset
        .checked_add(u64::try_from(FOOTER_SIZE).map_err(|_| Error::IntegerOverflow("footer size"))?)
        .ok_or(Error::IntegerOverflow("file size"))?;
    let string_count =
        u32::try_from(strings.len()).map_err(|_| Error::IntegerOverflow("string count"))?;
    let frame_count =
        u32::try_from(frames.len()).map_err(|_| Error::IntegerOverflow("frame count"))?;
    Footer::new(string_count, frame_count, total_file_size).write(out)?;

    header.sample_count = sample_count;
    header.thread_count = thread_count;
    header.string_table_offset = string_table_offset;
    header.frame_table_offset = frame_table_offset;
    header.compression = match compression {
        Compression::None => COMPRESSION_NONE,
        Compression::Zstd => COMPRESSION_ZSTD,
    };

    // Backfill the header after every count and offset is final.
    out.seek(SeekFrom::Start(0))?;
    header.write(out)?;
    out.flush()?;
    Ok(())
}

/// Write options for profile output.
#[derive(Debug, PartialEq)]
pub struct WriteOptions {
    /// Compression type (None or Zstd).
    compression: Compression,
}

impl Default for WriteOptions {
    fn default() -> Self {
        Self {
            compression: Compression::Zstd,
        }
    }
}

impl WriteOptions {
    /// Create options with no compression.
    #[must_use]
    pub fn no_compression() -> Self {
        Self {
            compression: Compression::None,
        }
    }
}

/// Compression type for output.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Compression {
    None,
    Zstd,
}

/// Binary profile writer.
pub struct ProfileWriter<W: Write + Seek> {
    /// Underlying writer (buffered).
    writer: W,
    /// Write options.
    options: WriteOptions,
    /// Header to be finalized at end.
    header: Header,
    /// String interning: string -> index.
    string_intern: FxHashMap<Rc<str>, u32>,
    /// Strings in order of interning.
    strings: Vec<Rc<str>>,
    /// Frame interning: (`file_idx`, `func_idx`, position, kind) -> index.
    frame_intern: FxHashMap<(u32, u32, ProfileFramePosition, FrameKind), u32>,
    /// Frames in order of interning.
    frames: Vec<ProfileFrame>,
    /// Bounded column buffers compressed directly into the output.
    blocks: BlockEncoder,
    /// Shared scratch buffer for serializing tables during finalize.
    table_scratch: Vec<u8>,
    /// Distinct stream identities across all blocks, for the header count.
    threads: rustc_hash::FxHashSet<(NativeThreadId, ProfileProcessId)>,
    sample_count: u32,
    metadata: CaptureMetadata,
    sample_interval_ns: Option<f64>,
}

impl ProfileWriter<BufWriter<File>> {
    /// Create a new profile writer to a file.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be created or the header write fails.
    pub fn create<P: AsRef<Path>>(path: P, options: WriteOptions) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)?;
        let writer = BufWriter::with_capacity(WRITE_BUFFER_SIZE, file);
        Self::new(writer, options)
    }

    /// Create a profile writer over an already-open file.
    ///
    /// Lets callers that must open the destination themselves (e.g. to reserve a
    /// collision-free temporary name) hand the file over without reopening it.
    ///
    /// # Errors
    ///
    /// Returns an error if the placeholder header write fails.
    pub(crate) fn from_file(file: File, options: WriteOptions) -> Result<Self> {
        let writer = BufWriter::with_capacity(WRITE_BUFFER_SIZE, file);
        Self::new(writer, options)
    }
}

impl<W: Write + Seek> ProfileWriter<W> {
    /// Return the number of accepted samples, including the buffered block.
    pub fn sample_count(&self) -> u32 {
        self.sample_count
    }

    /// Create a new profile writer with the given output.
    ///
    /// # Errors
    ///
    /// Returns an error if writing the placeholder header fails.
    pub(super) fn new(mut writer: W, options: WriteOptions) -> Result<Self> {
        Header::write_placeholder(&mut writer)?;

        let header = Header::new();

        Ok(Self {
            writer,
            blocks: BlockEncoder::new(options.compression == Compression::Zstd)?,
            options,
            header,
            string_intern: FxHashMap::default(),
            strings: Vec::with_capacity(4096),
            frame_intern: FxHashMap::default(),
            frames: Vec::with_capacity(4096),
            table_scratch: Vec::with_capacity(WRITE_BUFFER_SIZE),
            threads: rustc_hash::FxHashSet::default(),
            sample_count: 0,
            metadata: CaptureMetadata::default(),
            sample_interval_ns: None,
        })
    }

    /// Set Python version.
    pub fn set_python_version(&mut self, major: u8, minor: u8, micro: u8) {
        self.header.set_python_version(major, minor, micro);
    }

    /// Set start timestamp (microseconds).
    pub fn set_start_timestamp(&mut self, us: u64) {
        self.header.start_timestamp_us = us;
    }

    /// Set sample interval (microseconds).
    pub fn set_sample_interval(&mut self, interval: Option<std::num::NonZeroU64>) {
        self.header.sample_interval_us = interval.map_or(0, std::num::NonZeroU64::get);
    }

    /// Attach capture metadata to the finalized file.
    pub fn set_capture_metadata(&mut self, metadata: CaptureMetadata) {
        self.sample_interval_ns = metadata.sample_interval_ns().or(self.sample_interval_ns);
        self.metadata = metadata;
    }

    /// Set the measured capture mean without changing the version 5 sample layout.
    pub fn set_sample_interval_ns(&mut self, interval: f64) {
        self.sample_interval_ns = Some(interval);
    }

    fn sync_sample_interval(&mut self) {
        if let Some(interval) = self.sample_interval_ns {
            if self.metadata.processes.is_empty() {
                if let Some((_, pid)) = self.threads.iter().next() {
                    self.metadata
                        .processes
                        .push(crate::collectors::ProcessCaptureInfo {
                            pid: pid.as_u32(),
                            ..Default::default()
                        });
                }
            }
            self.metadata.set_sample_interval_ns(interval);
        }
    }

    /// Persist the last observed OS name of a native thread.
    pub fn set_thread_name(&mut self, pid: i32, tid: u64, name: &str) {
        self.metadata.set_thread_name(pid, tid, name);
    }

    /// Intern a string, returning its index.
    ///
    /// If the string was already interned, returns the existing index.
    #[inline]
    fn intern_string(&mut self, s: &str) -> Result<u32> {
        if let Some(&idx) = self.string_intern.get(s) {
            return Ok(idx);
        }
        u32::try_from(s.len()).map_err(|_| Error::IntegerOverflow("string byte length"))?;
        let idx = u32::try_from(self.strings.len())
            .map_err(|_| Error::IntegerOverflow("string count"))?;
        self.strings
            .try_reserve(1)
            .map_err(|_| Error::ResourceLimit("string table"))?;
        self.string_intern
            .try_reserve(1)
            .map_err(|_| Error::ResourceLimit("string table"))?;
        let string = Rc::<str>::from(copy_string(s)?);
        self.string_intern.insert(string.clone(), idx);
        self.strings.push(string);
        Ok(idx)
    }

    /// Intern a frame with full position info, returning its index.
    ///
    /// Automatically interns the file and function names.
    #[inline]
    pub fn intern_frame_with_position(
        &mut self,
        file_name: &str,
        func_name: &str,
        pos: ProfileFramePosition,
    ) -> Result<u32> {
        self.intern_frame_with_position_and_kind(file_name, func_name, pos, FrameKind::Python)
    }

    /// Intern a native frame with full position info, returning its index.
    #[inline]
    pub fn intern_native_frame_with_position(
        &mut self,
        file_name: &str,
        func_name: &str,
        pos: ProfileFramePosition,
    ) -> Result<u32> {
        self.intern_frame_with_position_and_kind(file_name, func_name, pos, FrameKind::Native)
    }

    pub(crate) fn intern_frame_with_position_and_kind(
        &mut self,
        file_name: &str,
        func_name: &str,
        pos: ProfileFramePosition,
        kind: FrameKind,
    ) -> Result<u32> {
        let file_idx = self.intern_string(file_name)?;
        let func_idx = self.intern_string(func_name)?;

        let key = (file_idx, func_idx, pos, kind);
        if let Some(&idx) = self.frame_intern.get(&key) {
            return Ok(idx);
        }

        let idx =
            u32::try_from(self.frames.len()).map_err(|_| Error::IntegerOverflow("frame count"))?;
        self.frames
            .try_reserve(1)
            .map_err(|_| Error::ResourceLimit("frame table"))?;
        self.frame_intern
            .try_reserve(1)
            .map_err(|_| Error::ResourceLimit("frame table"))?;
        self.frames.push(ProfileFrame {
            file_name_idx: file_idx,
            func_name_idx: func_idx,
            position: pos,
            kind,
        });
        self.frame_intern.insert(key, idx);
        Ok(idx)
    }

    /// Write a sample with pre-interned frame indices.
    ///
    /// `frame_indices` must be root-to-leaf (leaf function at the final index).
    /// A block-output I/O failure makes later sample writes and finalization
    /// fail: a partially written block cannot be retried.
    pub fn write_sample_raw(
        &mut self,
        thread_id: NativeThreadId,
        process_id: ProfileProcessId,
        timestamp_us: u64,
        status: ThreadStatus,
        frame_indices: &[u32],
    ) -> Result<()> {
        let next_sample_count = self
            .sample_count
            .checked_add(1)
            .ok_or(Error::IntegerOverflow("sample count"))?;
        self.blocks.write_sample(
            &mut self.writer,
            DecodedSample {
                thread_id,
                process_id,
                timestamp_us,
                status,
            },
            frame_indices,
            self.header.sample_interval_us,
        )?;
        self.threads.insert((thread_id, process_id));
        self.sample_count = next_sample_count;
        Ok(())
    }

    /// Finish writing and finalize the file.
    ///
    /// This flushes all buffers, writes tables, footer, and updates the header.
    ///
    /// # Errors
    ///
    /// Returns an error if flushing, writing tables, or updating the header fails.
    pub fn finish(mut self) -> Result<()> {
        self.blocks.flush(&mut self.writer)?;
        self.sync_sample_interval();
        let Self {
            mut writer,
            options,
            header,
            strings,
            frames,
            metadata,
            mut table_scratch,
            threads,
            sample_count,
            ..
        } = self;
        write_finalized(
            &mut writer,
            FinalizeParts {
                compression: options.compression,
                header,
                strings: &strings,
                frames: &frames,
                metadata: &metadata,
                table_scratch: &mut table_scratch,
                sample_count,
                thread_count: u32::try_from(threads.len())
                    .map_err(|_| Error::IntegerOverflow("thread count"))?,
            },
        )
    }
}

impl ProfileWriter<BufWriter<File>> {
    /// Write a complete snapshot of the profile to a separate file.
    ///
    /// The writer remains usable after this call. The current block is
    /// flushed and existing compressed blocks are copied without recompression.
    ///
    /// # Errors
    ///
    /// Returns an error if writing the snapshot file fails. On Unix, also rejects
    /// a destination that refers to the live profile, including file aliases.
    pub fn snapshot<P: AsRef<Path>>(&mut self, path: P) -> Result<()> {
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        // Compare open files before truncation, including hard-link and symlink aliases.
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let source = self.writer.get_ref().metadata()?;
            let destination = file.metadata()?;
            if (source.dev(), source.ino()) == (destination.dev(), destination.ino()) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "snapshot destination is the live profile",
                )
                .into());
            }
        }
        file.set_len(0)?;
        self.snapshot_to_file(file)
    }

    /// Write a self-contained snapshot to an already-open file.
    ///
    /// Like [`snapshot`](Self::snapshot) but for callers holding their own file
    /// (e.g. one opened to reserve a temporary name), avoiding a reopen.
    ///
    /// # Errors
    ///
    /// Returns an error if writing the snapshot fails.
    pub(crate) fn snapshot_to_file(&mut self, file: File) -> Result<()> {
        self.blocks.flush(&mut self.writer)?;
        self.sync_sample_interval();
        let mut out = BufWriter::with_capacity(WRITE_BUFFER_SIZE, file);
        self.writer.flush()?;
        let end = self.writer.stream_position()?;
        self.writer.seek(SeekFrom::Start(0))?;
        let copied = std::io::copy(&mut self.writer.get_mut().take(end), &mut out);
        // Restore the append position even if the snapshot destination fails.
        self.writer.seek(SeekFrom::Start(end))?;
        if copied? != end {
            return Err(Error::UnexpectedEof);
        }
        write_finalized(
            &mut out,
            FinalizeParts {
                compression: self.options.compression,
                header: self.header,
                strings: &self.strings,
                frames: &self.frames,
                metadata: &self.metadata,
                table_scratch: &mut self.table_scratch,
                sample_count: self.sample_count,
                thread_count: u32::try_from(self.threads.len())
                    .map_err(|_| Error::IntegerOverflow("thread count"))?,
            },
        )
    }
}

#[cfg(test)]
#[path = "writer_tests.rs"]
mod tests;
