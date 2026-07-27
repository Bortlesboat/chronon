//! Binary profile writer.
//!
//! High-performance writer for the binary profile format with support for
//! zstd compression and delta encoding.

use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::Path;
use std::rc::Rc;

use chronon_unwind::NativeThreadId;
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
    zstd_level: i32,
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
        zstd_level: _zstd_level,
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
        Compression::Zstd => sample_sink.copy_zstd_into(out, _zstd_level)?,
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

    // The metadata section, when present, sits between the frame table and the
    // footer. `metadata_offset` stays 0 when there is nothing worth persisting,
    // keeping the file byte-identical to a version-3 profile.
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
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WriteOptions {
    /// Compression type (None or Zstd).
    pub compression: Compression,
    /// Zstd compression level (1-22, default 3).
    pub zstd_level: i32,
}

impl Default for WriteOptions {
    fn default() -> Self {
        Self {
            compression: Compression::Zstd,
            zstd_level: DEFAULT_ZSTD_LEVEL,
        }
    }
}

impl WriteOptions {
    /// Create options with no compression.
    #[must_use]
    pub fn no_compression() -> Self {
        Self {
            compression: Compression::None,
            ..Default::default()
        }
    }

    /// Create options with zstd compression.
    #[must_use]
    pub fn zstd() -> Self {
        Self {
            compression: Compression::Zstd,
            ..Default::default()
        }
    }

    /// Create options with zstd compression at specified level.
    #[must_use]
    pub fn zstd_level(level: i32) -> Self {
        Self {
            compression: Compression::Zstd,
            zstd_level: level,
        }
    }
}

/// Compression type for output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compression {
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
    /// Shared reusable frame-index buffer for convenience write methods.
    frame_indices_scratch: Vec<u32>,
    /// Per-thread encoder state.
    thread_states: FxHashMap<(NativeThreadId, ProfileProcessId), ThreadEncoderState>,
    /// Sample count.
    sample_count: u32,
    /// Last thread key written to (for RLE ordering).
    last_thread_key: Option<(NativeThreadId, ProfileProcessId)>,
    /// Optional capture metadata written into the finalized file.
    metadata: CaptureMetadata,
}

impl ProfileWriter<BufWriter<File>> {
    /// Create a new profile writer to a file.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be created or the header write fails.
    pub fn create<P: AsRef<Path>>(path: P, options: WriteOptions) -> Result<Self> {
        Self::from_file(File::create(path)?, options)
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
        Self::new(BufWriter::with_capacity(WRITE_BUFFER_SIZE, file), options)
    }
}

impl<W: Write + Seek> ProfileWriter<W> {
    /// Create a new profile writer with the given output.
    ///
    /// # Errors
    ///
    /// Returns an error if writing the placeholder header fails.
    pub fn new(mut writer: W, options: WriteOptions) -> Result<Self> {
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
            sample_sink: SampleSink::new()?,
            table_scratch: Vec::with_capacity(WRITE_BUFFER_SIZE),
            frame_indices_scratch: Vec::with_capacity(128),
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

    /// Attach capture metadata written into the finalized file.
    ///
    /// Empty metadata is elided at finalize time, so the output stays
    /// byte-identical to a profile written without any metadata.
    pub fn set_capture_metadata(&mut self, metadata: CaptureMetadata) {
        self.metadata = metadata;
    }

    /// Intern a string, returning its index.
    ///
    /// If the string was already interned, returns the existing index.
    #[inline]
    pub fn intern_string(&mut self, s: &str) -> Result<u32> {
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

    /// Intern a frame, returning its index.
    ///
    /// Automatically interns the file and function names.
    #[inline]
    pub fn intern_frame(&mut self, file_name: &str, func_name: &str, lineno: i32) -> Result<u32> {
        self.intern_frame_with_position(
            file_name,
            func_name,
            ProfileFramePosition::line_only(lineno),
        )
    }

    /// Intern a frame with opcode, returning its index.
    ///
    /// Automatically interns the file and function names.
    #[inline]
    pub fn intern_frame_with_opcode(
        &mut self,
        file_name: &str,
        func_name: &str,
        lineno: i32,
        opcode: Option<u8>,
    ) -> Result<u32> {
        self.intern_frame_with_position(
            file_name,
            func_name,
            ProfileFramePosition::with_opcode(lineno, opcode),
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

    fn intern_frame_with_position_and_kind(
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
                    self.flush_encode_buffer_to_sink()?;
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
        self.flush_encode_buffer_to_sink()?;

        self.sample_count = next_sample_count;
        Ok(())
    }

    /// Write a sample with string frame data.
    ///
    /// Convenience method that interns frames automatically.
    /// `frames` should be innermost-first, each tuple is (`file_name`, `func_name`, lineno).
    pub fn write_sample(
        &mut self,
        thread_id: NativeThreadId,
        process_id: ProfileProcessId,
        timestamp_us: u64,
        status: StatusFlags,
        frames: &[(&str, &str, i32)],
    ) -> Result<()> {
        let mut frame_indices = std::mem::take(&mut self.frame_indices_scratch);
        frame_indices.clear();
        let result = (|| {
            frame_indices
                .try_reserve(frames.len())
                .map_err(|_| Error::ResourceLimit("sample frame indices"))?;
            for (file, func, line) in frames {
                frame_indices.push(self.intern_frame(file, func, *line)?);
            }
            self.write_sample_raw(thread_id, process_id, timestamp_us, status, &frame_indices)
        })();
        self.frame_indices_scratch = frame_indices;
        result
    }

    /// Write a sample with string frame data including opcodes.
    ///
    /// Convenience method that interns frames automatically.
    /// `frames` should be innermost-first, each tuple is (`file_name`, `func_name`, lineno, opcode).
    pub fn write_sample_with_opcodes(
        &mut self,
        thread_id: NativeThreadId,
        process_id: ProfileProcessId,
        timestamp_us: u64,
        status: StatusFlags,
        frames: &[(&str, &str, i32, Option<u8>)],
    ) -> Result<()> {
        let mut frame_indices = std::mem::take(&mut self.frame_indices_scratch);
        frame_indices.clear();
        let result = (|| {
            frame_indices
                .try_reserve(frames.len())
                .map_err(|_| Error::ResourceLimit("sample frame indices"))?;
            for (file, func, line, opcode) in frames {
                frame_indices.push(self.intern_frame_with_opcode(file, func, *line, *opcode)?);
            }
            self.write_sample_raw(thread_id, process_id, timestamp_us, status, &frame_indices)
        })();
        self.frame_indices_scratch = frame_indices;
        result
    }

    /// Write a sample with string frame data including full position info.
    ///
    /// Convenience method that interns frames automatically.
    /// `frames` should be innermost-first, each tuple is (`file_name`, `func_name`, position).
    pub fn write_sample_with_positions(
        &mut self,
        thread_id: NativeThreadId,
        process_id: ProfileProcessId,
        timestamp_us: u64,
        status: StatusFlags,
        frames: &[(&str, &str, ProfileFramePosition)],
    ) -> Result<()> {
        let mut frame_indices = std::mem::take(&mut self.frame_indices_scratch);
        frame_indices.clear();
        let result = (|| {
            frame_indices
                .try_reserve(frames.len())
                .map_err(|_| Error::ResourceLimit("sample frame indices"))?;
            for (file, func, pos) in frames {
                frame_indices.push(self.intern_frame_with_position(file, func, *pos)?);
            }
            self.write_sample_raw(thread_id, process_id, timestamp_us, status, &frame_indices)
        })();
        self.frame_indices_scratch = frame_indices;
        result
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
                zstd_level: self.options.zstd_level,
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
                zstd_level: options.zstd_level,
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

    /// Get current sample count.
    #[inline]
    pub fn sample_count(&self) -> u32 {
        self.sample_count
    }

    /// Get current string count.
    #[inline]
    pub fn string_count(&self) -> usize {
        self.strings.len()
    }

    /// Get current frame count.
    #[inline]
    pub fn frame_count(&self) -> usize {
        self.frames.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn tid(value: u64) -> NativeThreadId {
        NativeThreadId::try_from(value).expect("nonzero test thread ID")
    }

    fn pid(value: u32) -> ProfileProcessId {
        ProfileProcessId::from_wire(value).expect("valid test process ID")
    }

    #[test]
    fn test_intern_string() {
        let cursor = Cursor::new(Vec::new());
        let mut writer = ProfileWriter::new(cursor, WriteOptions::no_compression()).unwrap();

        let idx1 = writer
            .intern_string("test.py")
            .expect("intern profile entry");
        let idx2 = writer.intern_string("main").expect("intern profile entry");
        let idx3 = writer
            .intern_string("test.py")
            .expect("intern profile entry"); // Duplicate

        assert_eq!(idx1, 0);
        assert_eq!(idx2, 1);
        assert_eq!(idx3, 0); // Same as idx1
        assert_eq!(writer.string_count(), 2);
    }

    #[test]
    fn test_intern_frame() {
        let cursor = Cursor::new(Vec::new());
        let mut writer = ProfileWriter::new(cursor, WriteOptions::no_compression()).unwrap();

        let idx1 = writer
            .intern_frame("test.py", "main", 10)
            .expect("intern profile entry");
        let idx2 = writer
            .intern_frame("test.py", "helper", 20)
            .expect("intern profile entry");
        let idx3 = writer
            .intern_frame("test.py", "main", 10)
            .expect("intern profile entry"); // Duplicate

        assert_eq!(idx1, 0);
        assert_eq!(idx2, 1);
        assert_eq!(idx3, 0); // Same as idx1
        assert_eq!(writer.frame_count(), 2);
        assert_eq!(writer.string_count(), 3); // test.py, main, helper
    }

    #[test]
    fn test_roundtrip() {
        use crate::collectors::binary_format::reader::{LendingIterator, ProfileReader};

        // Create profile in memory
        let mut buf = Cursor::new(Vec::new());
        {
            let mut writer = ProfileWriter::new(&mut buf, WriteOptions::no_compression()).unwrap();
            writer.set_python_version(3, 12, 0);
            writer.set_start_timestamp(1_000_000);
            writer.set_sample_interval(std::num::NonZeroU64::new(1000));

            // Write samples
            writer
                .write_sample(
                    tid(123),
                    pid(1),
                    1_001_000,
                    StatusFlags::HAS_GIL,
                    &[("test.py", "main", 10), ("test.py", "helper", 20)],
                )
                .expect("write profile sample");
            writer
                .write_sample(
                    tid(123),
                    pid(1),
                    1_002_000,
                    StatusFlags::ON_CPU,
                    &[("test.py", "main", 10), ("test.py", "helper", 25)],
                )
                .expect("write profile sample");

            writer.finish().unwrap();
        }

        // Write to temp file and read back
        let data = buf.into_inner();

        let temp_dir = std::env::temp_dir();
        let temp_path = temp_dir.join("test_roundtrip.bin");
        std::fs::write(&temp_path, &data).unwrap();

        let reader = ProfileReader::open(&temp_path).unwrap();
        assert_eq!(reader.python_version(), (3, 12, 0));
        assert_eq!(reader.start_timestamp(), 1_000_000);
        assert_eq!(reader.sample_interval(), std::num::NonZeroU64::new(1000));
        assert_eq!(reader.sample_count(), 2);

        let mut cursor = reader.samples().expect("open sample stream");
        let first = cursor.next().unwrap().unwrap();
        assert_eq!(first.thread_id.as_u64(), 123);
        assert_eq!(first.frames.len(), 2);
        let second = cursor.next().unwrap().unwrap();
        assert!(second.thread_id.as_u64() > 0);
        assert!(cursor.next().is_none());

        // Clean up
        std::fs::remove_file(&temp_path).ok();
    }

    #[test]
    fn test_write_options_no_compression() {
        let opts = WriteOptions::no_compression();
        let expected = WriteOptions {
            compression: Compression::None,
            zstd_level: DEFAULT_ZSTD_LEVEL,
        };
        assert_eq!(opts, expected);
    }

    #[test]
    fn test_write_options_default_to_zstd() {
        assert_eq!(WriteOptions::default(), WriteOptions::zstd());
    }

    #[test]
    fn test_write_options_zstd() {
        let opts = WriteOptions::zstd();
        let expected = WriteOptions {
            compression: Compression::Zstd,
            zstd_level: DEFAULT_ZSTD_LEVEL,
        };
        assert_eq!(opts, expected);
    }

    #[test]
    fn test_write_options_zstd_level() {
        let opts = WriteOptions::zstd_level(10);
        let expected = WriteOptions {
            compression: Compression::Zstd,
            zstd_level: 10,
        };
        assert_eq!(opts, expected);
    }

    #[test]
    fn test_intern_string_empty() {
        let cursor = Cursor::new(Vec::new());
        let mut writer = ProfileWriter::new(cursor, WriteOptions::no_compression()).unwrap();

        let idx = writer.intern_string("").expect("intern profile entry");
        assert_eq!(idx, 0);

        // Interning empty string again should return same index
        let idx2 = writer.intern_string("").expect("intern profile entry");
        assert_eq!(idx2, 0);
        assert_eq!(writer.string_count(), 1);
    }

    #[test]
    fn test_intern_string_unicode() {
        let cursor = Cursor::new(Vec::new());
        let mut writer = ProfileWriter::new(cursor, WriteOptions::no_compression()).unwrap();

        let idx1 = writer
            .intern_string("日本語.py")
            .expect("intern profile entry");
        let idx2 = writer
            .intern_string("функция")
            .expect("intern profile entry");
        let idx3 = writer.intern_string("🦀").expect("intern profile entry");
        let idx4 = writer
            .intern_string("日本語.py")
            .expect("intern profile entry"); // Duplicate

        assert_eq!(idx1, 0);
        assert_eq!(idx2, 1);
        assert_eq!(idx3, 2);
        assert_eq!(idx4, 0); // Same as idx1
        assert_eq!(writer.string_count(), 3);
    }

    #[test]
    fn test_intern_string_large() {
        let cursor = Cursor::new(Vec::new());
        let mut writer = ProfileWriter::new(cursor, WriteOptions::no_compression()).unwrap();

        // Very long string (over 16KB)
        let large = "x".repeat(20000);
        let idx1 = writer.intern_string(&large).expect("intern profile entry");
        let idx2 = writer.intern_string(&large).expect("intern profile entry"); // Duplicate

        assert_eq!(idx1, 0);
        assert_eq!(idx2, 0);
        assert_eq!(writer.string_count(), 1);
    }

    #[test]
    fn test_intern_string_many() {
        let cursor = Cursor::new(Vec::new());
        let mut writer = ProfileWriter::new(cursor, WriteOptions::no_compression()).unwrap();

        // Intern 1000 unique strings
        for i in 0..1000_u32 {
            let s = format!("string_{i}");
            let idx = writer.intern_string(&s).expect("intern profile entry");
            assert_eq!(idx, i);
        }
        assert_eq!(writer.string_count(), 1000);
    }

    #[test]
    fn test_intern_frame_with_opcode() {
        let cursor = Cursor::new(Vec::new());
        let mut writer = ProfileWriter::new(cursor, WriteOptions::no_compression()).unwrap();

        let idx1 = writer
            .intern_frame_with_opcode("test.py", "func", 10, Some(100))
            .expect("intern profile entry");
        let idx2 = writer
            .intern_frame_with_opcode("test.py", "func", 10, Some(100))
            .expect("intern profile entry"); // Duplicate
        let idx3 = writer
            .intern_frame_with_opcode("test.py", "func", 10, None)
            .expect("intern profile entry"); // Different opcode

        assert_eq!(idx1, 0);
        assert_eq!(idx2, 0); // Same
        assert_eq!(idx3, 1); // Different (opcode differs)
        assert_eq!(writer.frame_count(), 2);
    }

    #[test]
    fn test_intern_frame_with_position() {
        let cursor = Cursor::new(Vec::new());
        let mut writer = ProfileWriter::new(cursor, WriteOptions::no_compression()).unwrap();

        let idx1 = writer
            .intern_frame_with_position(
                "test.py",
                "func",
                ProfileFramePosition {
                    lineno: 10,
                    end_lineno: 15,
                    column: 5,
                    end_column: 20,
                    opcode: Some(42),
                },
            )
            .expect("intern profile entry");
        let idx2 = writer
            .intern_frame_with_position(
                "test.py",
                "func",
                ProfileFramePosition {
                    lineno: 10,
                    end_lineno: 15,
                    column: 5,
                    end_column: 20,
                    opcode: Some(42),
                },
            )
            .expect("intern profile entry"); // Duplicate
        let idx3 = writer
            .intern_frame_with_position(
                "test.py",
                "func",
                ProfileFramePosition {
                    lineno: 10,
                    end_lineno: 15,
                    column: 5,
                    end_column: 25,
                    opcode: Some(42),
                },
            )
            .expect("intern profile entry"); // Different end_column

        assert_eq!(idx1, 0);
        assert_eq!(idx2, 0); // Same
        assert_eq!(idx3, 1); // Different
        assert_eq!(writer.frame_count(), 2);
    }

    #[test]
    fn test_intern_frame_duplicate_with_different_opcode() {
        let cursor = Cursor::new(Vec::new());
        let mut writer = ProfileWriter::new(cursor, WriteOptions::no_compression()).unwrap();

        // Same file, func, line but different opcodes = different frames
        let idx1 = writer
            .intern_frame_with_opcode("test.py", "main", 10, Some(0))
            .expect("intern profile entry");
        let idx2 = writer
            .intern_frame_with_opcode("test.py", "main", 10, Some(1))
            .expect("intern profile entry");
        let idx3 = writer
            .intern_frame_with_opcode("test.py", "main", 10, Some(254))
            .expect("intern profile entry");
        let idx4 = writer
            .intern_frame_with_opcode("test.py", "main", 10, None)
            .expect("intern profile entry");

        assert_eq!(idx1, 0);
        assert_eq!(idx2, 1);
        assert_eq!(idx3, 2);
        assert_eq!(idx4, 3);
        assert_eq!(writer.frame_count(), 4);
        // But only 2 unique strings (test.py, main)
        assert_eq!(writer.string_count(), 2);
    }

    #[test]
    fn test_intern_frame_synthetic() {
        let cursor = Cursor::new(Vec::new());
        let mut writer = ProfileWriter::new(cursor, WriteOptions::no_compression()).unwrap();

        // Synthetic frame (lineno = -1)
        let idx1 = writer
            .intern_frame("test.py", "<module>", -1)
            .expect("intern profile entry");
        let idx2 = writer
            .intern_frame("test.py", "<module>", -1)
            .expect("intern profile entry"); // Duplicate

        assert_eq!(idx1, 0);
        assert_eq!(idx2, 0);
        assert_eq!(writer.frame_count(), 1);
    }

    #[test]
    fn test_sample_count_increments() {
        let cursor = Cursor::new(Vec::new());
        let mut writer = ProfileWriter::new(cursor, WriteOptions::no_compression()).unwrap();
        writer.set_start_timestamp(1_000_000);

        assert_eq!(writer.sample_count(), 0);

        writer
            .write_sample(
                tid(1),
                pid(1),
                1_001_000,
                StatusFlags::empty(),
                &[("a.py", "f", 1)],
            )
            .expect("write profile sample");
        assert_eq!(writer.sample_count(), 1);

        writer
            .write_sample(
                tid(1),
                pid(1),
                1_002_000,
                StatusFlags::empty(),
                &[("a.py", "f", 1)],
            )
            .expect("write profile sample");
        assert_eq!(writer.sample_count(), 2);

        writer
            .write_sample(
                tid(2),
                pid(1),
                1_003_000,
                StatusFlags::empty(),
                &[("b.py", "g", 2)],
            )
            .expect("write profile sample");
        assert_eq!(writer.sample_count(), 3);
    }

    #[test]
    fn test_write_sample_raw() {
        let cursor = Cursor::new(Vec::new());
        let mut writer = ProfileWriter::new(cursor, WriteOptions::no_compression()).unwrap();
        writer.set_start_timestamp(1_000_000);

        // Pre-intern strings and frames
        let file_idx = writer
            .intern_string("test.py")
            .expect("intern profile entry");
        let func_idx = writer.intern_string("main").expect("intern profile entry");
        let frame_idx = writer
            .intern_frame("test.py", "main", 10)
            .expect("intern profile entry");

        assert_eq!(file_idx, 0);
        assert_eq!(func_idx, 1);
        assert_eq!(frame_idx, 0);

        // Write sample with raw frame indices
        writer
            .write_sample_raw(
                tid(123),
                pid(1),
                1_001_000,
                StatusFlags::HAS_GIL,
                &[frame_idx],
            )
            .expect("write profile sample");
        assert_eq!(writer.sample_count(), 1);
    }

    #[test]
    fn public_mutation_methods_return_results() {
        let cursor = Cursor::new(Vec::new());
        let mut writer = ProfileWriter::new(cursor, WriteOptions::no_compression()).unwrap();
        let frame: u32 = writer
            .intern_frame("test.py", "main", 1)
            .expect("intern profile entry");
        let result: Result<()> =
            writer.write_sample_raw(tid(1), pid(1), 1, StatusFlags::empty(), &[frame]);
        assert!(result.is_ok());
    }

    #[test]
    fn sample_count_overflow_is_reported_by_write() {
        let cursor = Cursor::new(Vec::new());
        let mut writer = ProfileWriter::new(cursor, WriteOptions::no_compression()).unwrap();
        writer.sample_count = u32::MAX;

        assert!(matches!(
            writer.write_sample_raw(tid(1), pid(1), 1, StatusFlags::empty(), &[]),
            Err(Error::IntegerOverflow("sample count"))
        ));
    }

    #[test]
    fn test_empty_profile_roundtrip() {
        use crate::collectors::binary_format::reader::{LendingIterator, ProfileReader};

        // Create profile with no samples
        let mut buf = Cursor::new(Vec::new());
        {
            let mut writer = ProfileWriter::new(&mut buf, WriteOptions::no_compression()).unwrap();
            writer.set_python_version(3, 13, 0);
            writer.set_start_timestamp(5_000_000);
            writer.set_sample_interval(std::num::NonZeroU64::new(500));
            // No samples written
            writer.finish().unwrap();
        }

        // Write to temp file and read back
        let data = buf.into_inner();
        let temp_dir = std::env::temp_dir();
        let temp_path = temp_dir.join("test_empty_profile.bin");
        std::fs::write(&temp_path, &data).unwrap();

        let reader = ProfileReader::open(&temp_path).unwrap();
        assert_eq!(reader.python_version(), (3, 13, 0));
        assert_eq!(reader.start_timestamp(), 5_000_000);
        assert_eq!(reader.sample_interval(), std::num::NonZeroU64::new(500));
        assert_eq!(reader.sample_count(), 0);
        assert_eq!(reader.thread_count(), 0);

        let mut cursor = reader.samples().expect("open sample stream");
        assert!(cursor.next().is_none());
        assert!(reader.strings().is_empty());
        assert!(reader.frames().is_empty());

        std::fs::remove_file(&temp_path).ok();
    }

    #[test]
    fn test_snapshot_matches_finish_without_new_samples() {
        let mut output = Cursor::new(Vec::new());
        let snapshot_path = std::env::temp_dir().join(format!(
            "test_snapshot_matches_finish_{}.bin",
            std::process::id()
        ));
        {
            let mut writer =
                ProfileWriter::new(&mut output, WriteOptions::no_compression()).unwrap();
            writer.set_python_version(3, 13, 0);
            writer.set_start_timestamp(1_000_000);
            writer.set_sample_interval(std::num::NonZeroU64::new(1000));
            writer.set_capture_metadata(crate::collectors::capture::CaptureMetadata {
                profiler_version: Some("9.9.9".to_string()),
                ..crate::collectors::capture::CaptureMetadata::default()
            });
            writer
                .write_sample(
                    tid(1),
                    pid(1),
                    1_001_000,
                    StatusFlags::HAS_GIL,
                    &[("test.py", "main", 10)],
                )
                .expect("write profile sample");
            writer
                .write_sample(
                    tid(1),
                    pid(1),
                    1_002_000,
                    StatusFlags::HAS_GIL,
                    &[("test.py", "main", 10)],
                )
                .expect("write profile sample");
            writer.snapshot(&snapshot_path).unwrap();
            writer.finish().unwrap();
        }

        assert_eq!(std::fs::read(&snapshot_path).unwrap(), output.into_inner());
        std::fs::remove_file(snapshot_path).ok();
    }

    #[test]
    fn empty_metadata_is_byte_identical_to_none() {
        use crate::collectors::capture::CaptureMetadata;

        let write = |set_empty: bool| {
            let mut buf = Cursor::new(Vec::new());
            let mut writer = ProfileWriter::new(&mut buf, WriteOptions::no_compression()).unwrap();
            writer.set_start_timestamp(1_000_000);
            if set_empty {
                writer.set_capture_metadata(CaptureMetadata::default());
            }
            writer
                .write_sample(
                    tid(1),
                    pid(1),
                    1_001_000,
                    StatusFlags::HAS_GIL,
                    &[("test.py", "main", 10)],
                )
                .expect("write profile sample");
            writer.finish().unwrap();
            buf.into_inner()
        };

        assert_eq!(write(false), write(true));
    }

    #[test]
    fn test_write_sample_with_opcodes() {
        use crate::collectors::binary_format::reader::ProfileReader;

        let mut buf = Cursor::new(Vec::new());
        {
            let mut writer = ProfileWriter::new(&mut buf, WriteOptions::no_compression()).unwrap();
            writer.set_python_version(3, 12, 0);
            writer.set_start_timestamp(1_000_000);
            writer.set_sample_interval(std::num::NonZeroU64::new(1000));

            writer
                .write_sample_with_opcodes(
                    tid(1),
                    pid(1),
                    1_001_000,
                    StatusFlags::empty(),
                    &[
                        ("test.py", "func1", 10, Some(100)),
                        ("test.py", "func2", 20, None),
                    ],
                )
                .expect("write profile sample");
            writer.finish().unwrap();
        }

        let data = buf.into_inner();
        let temp_dir = std::env::temp_dir();
        let temp_path = temp_dir.join("test_write_with_opcodes.bin");
        std::fs::write(&temp_path, &data).unwrap();

        let reader = ProfileReader::open(&temp_path).unwrap();
        assert_eq!(reader.sample_count(), 1);
        assert_eq!(reader.frames().len(), 2);

        // Check frames have correct values
        let frame0 = reader.get_frame(0).unwrap();
        let frame1 = reader.get_frame(1).unwrap();
        // frame0: test.py, func1, line 10, opcode=100
        // frame1: test.py, func2, line 20, opcode=None
        let expected0 = ProfileFrame::with_opcode(0, 1, 10, Some(100));
        let expected1 = ProfileFrame::with_opcode(0, 2, 20, None);
        assert_eq!(frame0, &expected0);
        assert_eq!(frame1, &expected1);

        std::fs::remove_file(&temp_path).ok();
    }

    #[test]
    fn test_write_sample_with_positions() {
        use crate::collectors::binary_format::reader::ProfileReader;

        let mut buf = Cursor::new(Vec::new());
        {
            let mut writer = ProfileWriter::new(&mut buf, WriteOptions::no_compression()).unwrap();
            writer.set_python_version(3, 12, 0);
            writer.set_start_timestamp(1_000_000);
            writer.set_sample_interval(std::num::NonZeroU64::new(1000));

            writer
                .write_sample_with_positions(
                    tid(1),
                    pid(1),
                    1_001_000,
                    StatusFlags::empty(),
                    &[(
                        "test.py",
                        "func",
                        ProfileFramePosition {
                            lineno: 10,
                            end_lineno: 15,
                            column: 5,
                            end_column: 20,
                            opcode: Some(42),
                        },
                    )],
                )
                .expect("write profile sample");
            writer.finish().unwrap();
        }

        let data = buf.into_inner();
        let temp_dir = std::env::temp_dir();
        let temp_path = temp_dir.join("test_write_with_positions.bin");
        std::fs::write(&temp_path, &data).unwrap();

        let reader = ProfileReader::open(&temp_path).unwrap();
        let frame = reader.get_frame(0).unwrap();
        // file_name_idx=0 ("test.py"), func_name_idx=1 ("func")
        let expected = ProfileFrame::with_position(0, 1, 10, 15, 5, 20, Some(42));
        assert_eq!(frame, &expected);

        std::fs::remove_file(&temp_path).ok();
    }

    #[test]
    fn test_reader_frame_count() {
        use crate::collectors::binary_format::reader::ProfileReader;

        let mut buf = Cursor::new(Vec::new());
        {
            let mut writer = ProfileWriter::new(&mut buf, WriteOptions::no_compression()).unwrap();
            writer.set_python_version(3, 12, 0);
            writer.set_start_timestamp(1_000_000);
            writer.set_sample_interval(std::num::NonZeroU64::new(1000));

            // Write samples with multiple unique frames
            writer
                .write_sample(
                    tid(1),
                    pid(1),
                    1_001_000,
                    StatusFlags::empty(),
                    &[("a.py", "f1", 1), ("b.py", "f2", 2), ("c.py", "f3", 3)],
                )
                .expect("write profile sample");
            writer.finish().unwrap();
        }

        let data = buf.into_inner();
        let temp_dir = std::env::temp_dir();
        let temp_path = temp_dir.join("test_frame_count.bin");
        std::fs::write(&temp_path, &data).unwrap();

        let reader = ProfileReader::open(&temp_path).unwrap();
        assert_eq!(reader.frames().len(), 3);

        std::fs::remove_file(&temp_path).ok();
    }
}
