//! Binary profile writer.
//!
//! High-performance writer for the binary profile format with support for
//! zstd compression and delta encoding.

use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::Path;
use std::rc::Rc;

use chronon_process::NativeThreadId;
use rustc_hash::FxHashMap;

use super::copy_string;
use super::encoding::{self, ThreadEncoderState};
use super::error::{Error, Result};
use super::header::COMPRESSION_ZSTD;
use super::header::{Footer, Header, COMPRESSION_NONE, FOOTER_SIZE, HEADER_SIZE};
use super::metadata;
use super::sample_sink::SampleSink;
use super::tables;
use super::types::{FrameKind, ProfileFrame, ProfileFramePosition, ProfileProcessId, StatusFlags};
use crate::collectors::capture::CaptureMetadata;

/// Buffer size for writing (512KB, same as C implementation).
const WRITE_BUFFER_SIZE: usize = 512 * 1024;

/// Default zstd compression level (balance of speed vs ratio).
const DEFAULT_ZSTD_LEVEL: i32 = 3;

struct FinalizeParts<'a> {
    compression: Compression,
    header: Header,
    strings: &'a [Rc<str>],
    frames: &'a [ProfileFrame],
    metadata: &'a CaptureMetadata,
    sample_sink: &'a mut SampleSink,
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
        sample_sink,
        table_scratch,
        sample_count,
        thread_count,
    } = parts;

    let sample_data_size = match compression {
        Compression::None => sample_sink.copy_plain_into(out)?,
        Compression::Zstd => sample_sink.copy_zstd_into(out, DEFAULT_ZSTD_LEVEL)?,
    };
    let string_table_offset = u64::try_from(HEADER_SIZE)
        .map_err(|_| Error::IntegerOverflow("header size"))?
        .checked_add(sample_data_size)
        .ok_or(Error::IntegerOverflow("string table offset"))?;

    table_scratch.clear();
    tables::write_string_table(strings, table_scratch)?;
    out.write_all(table_scratch)?;

    let string_table_size = u64::try_from(table_scratch.len())
        .map_err(|_| Error::IntegerOverflow("string table size"))?;
    let frame_table_offset = string_table_offset
        .checked_add(string_table_size)
        .ok_or(Error::IntegerOverflow("frame table offset"))?;

    table_scratch.clear();
    tables::write_frame_table(frames, table_scratch)?;
    out.write_all(table_scratch)?;

    let frame_table_size = u64::try_from(table_scratch.len())
        .map_err(|_| Error::IntegerOverflow("frame table size"))?;
    let frame_table_end = frame_table_offset
        .checked_add(frame_table_size)
        .ok_or(Error::IntegerOverflow("frame table end"))?;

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
    /// Encoded bytes for one write tick before spooling to disk.
    sample_encode_buffer: Vec<u8>,
    /// Disk-backed sink for encoded sample bytes.
    sample_sink: SampleSink,
    /// Shared scratch buffer for serializing tables during finalize.
    table_scratch: Vec<u8>,
    /// Per-thread encoder state.
    thread_states: FxHashMap<(NativeThreadId, ProfileProcessId), ThreadEncoderState>,
    /// Sample count.
    sample_count: u32,
    /// Last thread key written to (for RLE ordering).
    last_thread_key: Option<(NativeThreadId, ProfileProcessId)>,
    metadata: CaptureMetadata,
}

impl ProfileWriter<BufWriter<File>> {
    /// Create a new profile writer to a file.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be created or the header write fails.
    pub fn create<P: AsRef<Path>>(path: P, options: WriteOptions) -> Result<Self> {
        let sample_sink = SampleSink::new()?;
        let file = File::create(path)?;
        let writer = BufWriter::with_capacity(WRITE_BUFFER_SIZE, file);
        Self::new_with_sample_sink(writer, options, sample_sink)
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
        let sample_sink = SampleSink::new()?;
        let writer = BufWriter::with_capacity(WRITE_BUFFER_SIZE, file);
        Self::new_with_sample_sink(writer, options, sample_sink)
    }
}

impl<W: Write + Seek> ProfileWriter<W> {
    pub(in crate::collectors) fn sample_count(&self) -> u32 {
        self.sample_count
    }

    /// Create a new profile writer with the given output.
    ///
    /// # Errors
    ///
    /// Returns an error if writing the placeholder header fails.
    #[cfg(test)]
    pub(super) fn new(writer: W, options: WriteOptions) -> Result<Self> {
        let sample_sink = SampleSink::new()?;
        Self::new_with_sample_sink(writer, options, sample_sink)
    }

    fn new_with_sample_sink(
        mut writer: W,
        options: WriteOptions,
        sample_sink: SampleSink,
    ) -> Result<Self> {
        Header::write_placeholder(&mut writer)?;

        let header = Header::new();

        Ok(Self {
            writer,
            options,
            header,
            string_intern: FxHashMap::default(),
            strings: Vec::with_capacity(4096),
            frame_intern: FxHashMap::default(),
            frames: Vec::with_capacity(4096),
            sample_encode_buffer: Vec::with_capacity(WRITE_BUFFER_SIZE),
            sample_sink,
            table_scratch: Vec::with_capacity(WRITE_BUFFER_SIZE),
            thread_states: FxHashMap::default(),
            sample_count: 0,
            last_thread_key: None,
            metadata: CaptureMetadata::default(),
        })
    }

    fn flush_encode_buffer_to_sink(&mut self) -> Result<()> {
        if self.sample_encode_buffer.is_empty() {
            return Ok(());
        }
        self.sample_sink.write_chunk(&self.sample_encode_buffer)?;
        self.sample_encode_buffer.clear();
        Ok(())
    }

    fn flush_encode_buffer_if_full(&mut self) -> Result<()> {
        if self.sample_encode_buffer.len() >= WRITE_BUFFER_SIZE {
            self.flush_encode_buffer_to_sink()?;
        }
        Ok(())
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
        self.metadata = metadata;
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

    /// Intern a frame with opcode, returning its index.
    ///
    /// Automatically interns the file and function names.
    #[inline]
    pub(in crate::collectors) fn intern_frame_with_opcode(
        &mut self,
        file_name: &str,
        func_name: &str,
        lineno: i32,
        opcode: Option<u8>,
    ) -> Result<u32> {
        self.intern_frame_with_position(
            file_name,
            func_name,
            ProfileFramePosition {
                opcode,
                ..ProfileFramePosition::line_only(lineno)
            },
        )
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
        self.frames.push(ProfileFrame::with_position_and_kind(
            file_idx, func_idx, pos, kind,
        ));
        self.frame_intern.insert(key, idx);
        Ok(idx)
    }

    /// Write a sample with pre-interned frame indices.
    ///
    /// `frame_indices` should be innermost-first (leaf function at index 0).
    pub fn write_sample_raw(
        &mut self,
        thread_id: NativeThreadId,
        process_id: ProfileProcessId,
        timestamp_us: u64,
        status: StatusFlags,
        frame_indices: &[u32],
    ) -> Result<()> {
        let next_sample_count = self
            .sample_count
            .checked_add(1)
            .ok_or(Error::IntegerOverflow("sample count"))?;
        let key = (thread_id, process_id);

        // Flush RLE of previous thread if switching threads to maintain sample order
        if let Some(prev_key) = self.last_thread_key {
            if prev_key != key {
                if let Some(prev_state) = self.thread_states.get_mut(&prev_key) {
                    encoding::flush_rle(
                        &mut self.sample_encode_buffer,
                        prev_key.0,
                        prev_key.1,
                        prev_state,
                    )?;
                    self.flush_encode_buffer_if_full()?;
                }
            }
        }
        self.last_thread_key = Some(key);

        if !self.thread_states.contains_key(&key) {
            self.thread_states
                .try_reserve(1)
                .map_err(|_| Error::ResourceLimit("thread state table"))?;
        }
        let state = self
            .thread_states
            .entry(key)
            .or_insert_with(|| ThreadEncoderState {
                prev_timestamp: self.header.start_timestamp_us,
                prev_stack: Vec::new(),
                pending_rle: Vec::new(),
            });

        let delta = timestamp_us.saturating_sub(state.prev_timestamp);
        encoding::encode_sample(
            &mut self.sample_encode_buffer,
            thread_id,
            process_id,
            delta,
            status,
            frame_indices,
            state,
        )?;
        self.flush_encode_buffer_if_full()?;

        self.sample_count = next_sample_count;
        Ok(())
    }

    fn flush_pending_samples(&mut self) -> Result<()> {
        for (key, state) in &mut self.thread_states {
            encoding::flush_rle(&mut self.sample_encode_buffer, key.0, key.1, state)?;
        }
        self.flush_encode_buffer_to_sink()
    }

    /// Write a complete snapshot of the profile to a separate file.
    ///
    /// The writer remains usable after this call. Pending RLE runs are
    /// flushed to the sample sink so the snapshot is complete, but
    /// encoding state is preserved for continued sampling.
    ///
    /// # Errors
    ///
    /// Returns an error if writing the snapshot file fails.
    pub fn snapshot<P: AsRef<Path>>(&mut self, path: P) -> Result<()> {
        self.snapshot_to_file(File::create(path)?)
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
        self.flush_pending_samples()?;
        let mut out = BufWriter::with_capacity(WRITE_BUFFER_SIZE, file);
        Header::write_placeholder(&mut out)?;
        write_finalized(
            &mut out,
            FinalizeParts {
                compression: self.options.compression,
                header: self.header,
                strings: &self.strings,
                frames: &self.frames,
                metadata: &self.metadata,
                sample_sink: &mut self.sample_sink,
                table_scratch: &mut self.table_scratch,
                sample_count: self.sample_count,
                thread_count: u32::try_from(self.thread_states.len())
                    .map_err(|_| Error::IntegerOverflow("thread count"))?,
            },
        )
    }

    /// Finish writing and finalize the file.
    ///
    /// This flushes all buffers, writes tables, footer, and updates the header.
    ///
    /// # Errors
    ///
    /// Returns an error if flushing, writing tables, or updating the header fails.
    pub fn finish(mut self) -> Result<()> {
        self.flush_pending_samples()?;
        let Self {
            mut writer,
            options,
            header,
            strings,
            frames,
            metadata,
            mut sample_sink,
            mut table_scratch,
            thread_states,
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
                sample_sink: &mut sample_sink,
                table_scratch: &mut table_scratch,
                sample_count,
                thread_count: u32::try_from(thread_states.len())
                    .map_err(|_| Error::IntegerOverflow("thread count"))?,
            },
        )
    }
}

#[cfg(test)]
#[path = "writer_tests.rs"]
mod tests;
