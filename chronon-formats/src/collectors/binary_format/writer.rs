//! Binary profile writer.
//!
//! High-performance writer for the binary profile format with support for
//! zstd compression and delta encoding.

use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::Path;

use rustc_hash::{FxHashMap, FxHashSet};

use super::encoding::{self, ThreadEncoderState};
use super::error::Result;
use super::header::{Footer, Header, COMPRESSION_NONE, COMPRESSION_ZSTD, HEADER_SIZE};
use super::sample_sink::SampleSink;
use super::tables;
use super::types::{ProfileFrame, StatusFlags};

/// Source position information for a frame.
///
/// Groups line, column, and opcode data that describe where in the source
/// a frame is located.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FramePosition {
    pub lineno: i32,
    pub end_lineno: i32,
    pub column: i32,
    pub end_column: i32,
    pub opcode: Option<u8>,
}

impl FramePosition {
    /// Position with only a line number (no end line, columns, or opcode).
    #[inline]
    #[must_use]
    pub fn line_only(lineno: i32) -> Self {
        Self {
            lineno,
            end_lineno: -1,
            column: -1,
            end_column: -1,
            opcode: None,
        }
    }

    /// Position with a line number and opcode.
    #[inline]
    #[must_use]
    pub fn with_opcode(lineno: i32, opcode: Option<u8>) -> Self {
        Self {
            lineno,
            end_lineno: -1,
            column: -1,
            end_column: -1,
            opcode,
        }
    }
}

/// Buffer size for writing (512KB, same as C implementation).
const WRITE_BUFFER_SIZE: usize = 512 * 1024;

/// Default zstd compression level (balance of speed vs ratio).
const DEFAULT_ZSTD_LEVEL: i32 = 3;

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
            compression: Compression::None,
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
    #[cfg(feature = "compression")]
    #[must_use]
    pub fn zstd() -> Self {
        Self {
            compression: Compression::Zstd,
            ..Default::default()
        }
    }

    /// Create options with zstd compression at specified level.
    #[cfg(feature = "compression")]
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
    #[cfg(feature = "compression")]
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
    string_intern: FxHashMap<String, u32>,
    /// Strings in order of interning.
    strings: Vec<String>,
    /// Frame interning: (`file_idx`, `func_idx`, position) -> index.
    frame_intern: FxHashMap<(u32, u32, FramePosition), u32>,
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
    thread_states: FxHashMap<(u64, u32), ThreadEncoderState>,
    /// Unique thread IDs seen.
    thread_ids: FxHashSet<u64>,
    /// Sample count.
    sample_count: u32,
    /// Last thread key written to (for RLE ordering).
    last_thread_key: Option<(u64, u32)>,
}

impl ProfileWriter<BufWriter<File>> {
    /// Create a new profile writer to a file.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be created or the header write fails.
    pub fn create<P: AsRef<Path>>(path: P, options: WriteOptions) -> Result<Self> {
        let file = File::create(path)?;
        let writer = BufWriter::with_capacity(WRITE_BUFFER_SIZE, file);
        Self::new(writer, options)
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
            thread_ids: FxHashSet::default(),
            sample_count: 0,
            last_thread_key: None,
        })
    }

    fn flush_encode_buffer_to_sink(&mut self) {
        if self.sample_encode_buffer.is_empty() {
            return;
        }
        self.sample_sink.write_chunk(&self.sample_encode_buffer);
        self.sample_encode_buffer.clear();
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
    pub fn set_sample_interval(&mut self, us: u64) {
        self.header.sample_interval_us = us;
    }

    /// Intern a string, returning its index.
    ///
    /// If the string was already interned, returns the existing index.
    #[inline]
    pub fn intern_string(&mut self, s: &str) -> u32 {
        if let Some(&idx) = self.string_intern.get(s) {
            return idx;
        }

        // String count fits in u32
        let idx = self.strings.len() as u32;
        let owned = s.to_owned();
        // Insert clone into hashmap first, then move original into vec
        // This eliminates one allocation compared to calling to_owned() twice
        self.string_intern.insert(owned.clone(), idx);
        self.strings.push(owned);
        idx
    }

    /// Intern a frame, returning its index.
    ///
    /// Automatically interns the file and function names.
    #[inline]
    pub fn intern_frame(&mut self, file_name: &str, func_name: &str, lineno: i32) -> u32 {
        self.intern_frame_with_position(file_name, func_name, FramePosition::line_only(lineno))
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
    ) -> u32 {
        self.intern_frame_with_position(
            file_name,
            func_name,
            FramePosition::with_opcode(lineno, opcode),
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
        pos: FramePosition,
    ) -> u32 {
        let file_idx = self.intern_string(file_name);
        let func_idx = self.intern_string(func_name);

        let key = (file_idx, func_idx, pos);
        if let Some(&idx) = self.frame_intern.get(&key) {
            return idx;
        }

        // Frame count fits in u32
        let idx = self.frames.len() as u32;
        self.frames.push(ProfileFrame::with_position(
            file_idx,
            func_idx,
            pos.lineno,
            pos.end_lineno,
            pos.column,
            pos.end_column,
            pos.opcode,
        ));
        self.frame_intern.insert(key, idx);
        idx
    }

    /// Write a sample with pre-interned frame indices.
    ///
    /// `frame_indices` should be innermost-first (leaf function at index 0).
    pub fn write_sample_raw(
        &mut self,
        thread_id: u64,
        interpreter_id: u32,
        timestamp_us: u64,
        status: StatusFlags,
        frame_indices: &[u32],
    ) {
        if self.sample_sink.has_write_error() {
            return;
        }
        self.thread_ids.insert(thread_id);
        let key = (thread_id, interpreter_id);

        // Flush RLE of previous thread if switching threads to maintain sample order
        if let Some(prev_key) = self.last_thread_key {
            if prev_key != key {
                if let Some(prev_state) = self.thread_states.get_mut(&prev_key) {
                    encoding::flush_rle(
                        &mut self.sample_encode_buffer,
                        prev_key.0,
                        prev_key.1,
                        prev_state,
                    );
                    self.flush_encode_buffer_to_sink();
                }
            }
        }
        self.last_thread_key = Some(key);

        let state = self
            .thread_states
            .entry(key)
            .or_insert_with(|| ThreadEncoderState {
                prev_timestamp: self.header.start_timestamp_us,
                prev_stack: Vec::with_capacity(64),
                pending_rle: Vec::with_capacity(64),
            });

        let delta = timestamp_us.saturating_sub(state.prev_timestamp);
        encoding::encode_sample(
            &mut self.sample_encode_buffer,
            thread_id,
            interpreter_id,
            delta,
            status,
            frame_indices,
            state,
        );
        self.flush_encode_buffer_to_sink();

        self.sample_count += 1;
    }

    /// Write a sample with string frame data.
    ///
    /// Convenience method that interns frames automatically.
    /// `frames` should be innermost-first, each tuple is (`file_name`, `func_name`, lineno).
    pub fn write_sample(
        &mut self,
        thread_id: u64,
        interpreter_id: u32,
        timestamp_us: u64,
        status: StatusFlags,
        frames: &[(&str, &str, i32)],
    ) {
        let mut frame_indices = std::mem::take(&mut self.frame_indices_scratch);
        frame_indices.clear();
        frame_indices.extend(
            frames
                .iter()
                .map(|(file, func, line)| self.intern_frame(file, func, *line)),
        );
        self.write_sample_raw(
            thread_id,
            interpreter_id,
            timestamp_us,
            status,
            &frame_indices,
        );
        self.frame_indices_scratch = frame_indices;
    }

    /// Write a sample with string frame data including opcodes.
    ///
    /// Convenience method that interns frames automatically.
    /// `frames` should be innermost-first, each tuple is (`file_name`, `func_name`, lineno, opcode).
    pub fn write_sample_with_opcodes(
        &mut self,
        thread_id: u64,
        interpreter_id: u32,
        timestamp_us: u64,
        status: StatusFlags,
        frames: &[(&str, &str, i32, Option<u8>)],
    ) {
        let mut frame_indices = std::mem::take(&mut self.frame_indices_scratch);
        frame_indices.clear();
        frame_indices.extend(frames.iter().map(|(file, func, line, opcode)| {
            self.intern_frame_with_position(file, func, FramePosition::with_opcode(*line, *opcode))
        }));
        self.write_sample_raw(
            thread_id,
            interpreter_id,
            timestamp_us,
            status,
            &frame_indices,
        );
        self.frame_indices_scratch = frame_indices;
    }

    /// Write a sample with string frame data including full position info.
    ///
    /// Convenience method that interns frames automatically.
    /// `frames` should be innermost-first, each tuple is (`file_name`, `func_name`, position).
    pub fn write_sample_with_positions(
        &mut self,
        thread_id: u64,
        interpreter_id: u32,
        timestamp_us: u64,
        status: StatusFlags,
        frames: &[(&str, &str, FramePosition)],
    ) {
        let mut frame_indices = std::mem::take(&mut self.frame_indices_scratch);
        frame_indices.clear();
        frame_indices.extend(
            frames
                .iter()
                .map(|(file, func, pos)| self.intern_frame_with_position(file, func, *pos)),
        );
        self.write_sample_raw(
            thread_id,
            interpreter_id,
            timestamp_us,
            status,
            &frame_indices,
        );
        self.frame_indices_scratch = frame_indices;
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
        if let Some(err) = self.sample_sink.take_write_error() {
            return Err(err);
        }

        // Flush pending RLE for all threads into the sample sink
        for ((thread_id, interpreter_id), state) in &mut self.thread_states {
            encoding::flush_rle(
                &mut self.sample_encode_buffer,
                *thread_id,
                *interpreter_id,
                state,
            );
        }
        self.flush_encode_buffer_to_sink();
        if let Some(err) = self.sample_sink.take_write_error() {
            return Err(err);
        }

        let file = File::create(path)?;
        let mut out = BufWriter::with_capacity(WRITE_BUFFER_SIZE, file);
        Header::write_placeholder(&mut out)?;

        let sample_data_size = match self.options.compression {
            Compression::None => self.sample_sink.copy_plain_into(&mut out)?,
            #[cfg(feature = "compression")]
            Compression::Zstd => self
                .sample_sink
                .copy_zstd_into(&mut out, self.options.zstd_level)?,
        };
        let string_table_offset = HEADER_SIZE as u64 + sample_data_size;

        self.table_scratch.clear();
        tables::write_string_table(&self.strings, &mut self.table_scratch);
        out.write_all(&self.table_scratch)?;

        let frame_table_offset = string_table_offset + self.table_scratch.len() as u64;

        self.table_scratch.clear();
        tables::write_frame_table(&self.frames, &mut self.table_scratch);
        out.write_all(&self.table_scratch)?;

        let footer_offset = frame_table_offset + self.table_scratch.len() as u64;
        let total_file_size = footer_offset + super::header::FOOTER_SIZE as u64;
        let string_count = self.strings.len() as u32;
        let frame_count = self.frames.len() as u32;
        let footer = Footer::new(string_count, frame_count, total_file_size);
        footer.write(&mut out)?;

        let mut header = self.header;
        header.sample_count = self.sample_count;
        header.thread_count = self.thread_ids.len() as u32;
        header.string_table_offset = string_table_offset;
        header.frame_table_offset = frame_table_offset;
        header.compression = match self.options.compression {
            Compression::None => COMPRESSION_NONE,
            #[cfg(feature = "compression")]
            Compression::Zstd => COMPRESSION_ZSTD,
        };

        out.seek(SeekFrom::Start(0))?;
        header.write(&mut out)?;
        out.flush()?;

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
        if let Some(err) = self.sample_sink.take_write_error() {
            return Err(err);
        }

        // Flush pending RLE for all threads
        for ((thread_id, interpreter_id), state) in &mut self.thread_states {
            encoding::flush_rle(
                &mut self.sample_encode_buffer,
                *thread_id,
                *interpreter_id,
                state,
            );
        }
        self.flush_encode_buffer_to_sink();
        if let Some(err) = self.sample_sink.take_write_error() {
            return Err(err);
        }

        let sample_data_size = match self.options.compression {
            Compression::None => self.sample_sink.copy_plain_into(&mut self.writer)?,
            #[cfg(feature = "compression")]
            Compression::Zstd => self
                .sample_sink
                .copy_zstd_into(&mut self.writer, self.options.zstd_level)?,
        };
        let string_table_offset = HEADER_SIZE as u64 + sample_data_size;

        self.table_scratch.clear();
        tables::write_string_table(&self.strings, &mut self.table_scratch);
        self.writer.write_all(&self.table_scratch)?;

        let frame_table_offset = string_table_offset + self.table_scratch.len() as u64;

        self.table_scratch.clear();
        tables::write_frame_table(&self.frames, &mut self.table_scratch);
        self.writer.write_all(&self.table_scratch)?;

        let footer_offset = frame_table_offset + self.table_scratch.len() as u64;
        let total_file_size = footer_offset + super::header::FOOTER_SIZE as u64;
        // String/frame count fits in u32
        let string_count = self.strings.len() as u32;
        // String/frame count fits in u32
        let frame_count = self.frames.len() as u32;
        let footer = Footer::new(string_count, frame_count, total_file_size);
        footer.write(&mut self.writer)?;

        // Update header with final values
        self.header.sample_count = self.sample_count;
        // Thread count fits in u32
        let thread_count = self.thread_ids.len() as u32;
        self.header.thread_count = thread_count;
        self.header.string_table_offset = string_table_offset;
        self.header.frame_table_offset = frame_table_offset;
        self.header.compression = match self.options.compression {
            Compression::None => COMPRESSION_NONE,
            #[cfg(feature = "compression")]
            Compression::Zstd => COMPRESSION_ZSTD,
        };

        // Seek back and write header
        self.writer.seek(SeekFrom::Start(0))?;
        self.header.write(&mut self.writer)?;
        self.writer.flush()?;

        Ok(())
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

    #[test]
    fn test_intern_string() {
        let cursor = Cursor::new(Vec::new());
        let mut writer = ProfileWriter::new(cursor, WriteOptions::no_compression()).unwrap();

        let idx1 = writer.intern_string("test.py");
        let idx2 = writer.intern_string("main");
        let idx3 = writer.intern_string("test.py"); // Duplicate

        assert_eq!(idx1, 0);
        assert_eq!(idx2, 1);
        assert_eq!(idx3, 0); // Same as idx1
        assert_eq!(writer.string_count(), 2);
    }

    #[test]
    fn test_intern_frame() {
        let cursor = Cursor::new(Vec::new());
        let mut writer = ProfileWriter::new(cursor, WriteOptions::no_compression()).unwrap();

        let idx1 = writer.intern_frame("test.py", "main", 10);
        let idx2 = writer.intern_frame("test.py", "helper", 20);
        let idx3 = writer.intern_frame("test.py", "main", 10); // Duplicate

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
            writer.set_sample_interval(1000);

            // Write samples
            writer.write_sample(
                123,
                0,
                1_001_000,
                StatusFlags::HAS_GIL,
                &[("test.py", "main", 10), ("test.py", "helper", 20)],
            );
            writer.write_sample(
                123,
                0,
                1_002_000,
                StatusFlags::ON_CPU,
                &[("test.py", "main", 10), ("test.py", "helper", 25)],
            );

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
        assert_eq!(reader.sample_interval(), 1000);
        assert_eq!(reader.sample_count(), 2);

        let mut cursor = reader.samples();
        let first = cursor.next().unwrap().unwrap();
        assert_eq!(first.thread_id, 123);
        assert_eq!(first.frames.len(), 2);
        let second = cursor.next().unwrap().unwrap();
        assert!(second.thread_id > 0);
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
    #[cfg(feature = "compression")]
    fn test_write_options_zstd() {
        let opts = WriteOptions::zstd();
        let expected = WriteOptions {
            compression: Compression::Zstd,
            zstd_level: DEFAULT_ZSTD_LEVEL,
        };
        assert_eq!(opts, expected);
    }

    #[test]
    #[cfg(feature = "compression")]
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

        let idx = writer.intern_string("");
        assert_eq!(idx, 0);

        // Interning empty string again should return same index
        let idx2 = writer.intern_string("");
        assert_eq!(idx2, 0);
        assert_eq!(writer.string_count(), 1);
    }

    #[test]
    fn test_intern_string_unicode() {
        let cursor = Cursor::new(Vec::new());
        let mut writer = ProfileWriter::new(cursor, WriteOptions::no_compression()).unwrap();

        let idx1 = writer.intern_string("日本語.py");
        let idx2 = writer.intern_string("функция");
        let idx3 = writer.intern_string("🦀");
        let idx4 = writer.intern_string("日本語.py"); // Duplicate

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
        let idx1 = writer.intern_string(&large);
        let idx2 = writer.intern_string(&large); // Duplicate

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
            let idx = writer.intern_string(&s);
            assert_eq!(idx, i);
        }
        assert_eq!(writer.string_count(), 1000);
    }

    #[test]
    fn test_intern_frame_with_opcode() {
        let cursor = Cursor::new(Vec::new());
        let mut writer = ProfileWriter::new(cursor, WriteOptions::no_compression()).unwrap();

        let idx1 = writer.intern_frame_with_opcode("test.py", "func", 10, Some(100));
        let idx2 = writer.intern_frame_with_opcode("test.py", "func", 10, Some(100)); // Duplicate
        let idx3 = writer.intern_frame_with_opcode("test.py", "func", 10, None); // Different opcode

        assert_eq!(idx1, 0);
        assert_eq!(idx2, 0); // Same
        assert_eq!(idx3, 1); // Different (opcode differs)
        assert_eq!(writer.frame_count(), 2);
    }

    #[test]
    fn test_intern_frame_with_position() {
        let cursor = Cursor::new(Vec::new());
        let mut writer = ProfileWriter::new(cursor, WriteOptions::no_compression()).unwrap();

        let idx1 = writer.intern_frame_with_position(
            "test.py",
            "func",
            FramePosition {
                lineno: 10,
                end_lineno: 15,
                column: 5,
                end_column: 20,
                opcode: Some(42),
            },
        );
        let idx2 = writer.intern_frame_with_position(
            "test.py",
            "func",
            FramePosition {
                lineno: 10,
                end_lineno: 15,
                column: 5,
                end_column: 20,
                opcode: Some(42),
            },
        ); // Duplicate
        let idx3 = writer.intern_frame_with_position(
            "test.py",
            "func",
            FramePosition {
                lineno: 10,
                end_lineno: 15,
                column: 5,
                end_column: 25,
                opcode: Some(42),
            },
        ); // Different end_column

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
        let idx1 = writer.intern_frame_with_opcode("test.py", "main", 10, Some(0));
        let idx2 = writer.intern_frame_with_opcode("test.py", "main", 10, Some(1));
        let idx3 = writer.intern_frame_with_opcode("test.py", "main", 10, Some(254));
        let idx4 = writer.intern_frame_with_opcode("test.py", "main", 10, None);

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
        let idx1 = writer.intern_frame("test.py", "<module>", -1);
        let idx2 = writer.intern_frame("test.py", "<module>", -1); // Duplicate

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

        writer.write_sample(1, 0, 1_001_000, StatusFlags::empty(), &[("a.py", "f", 1)]);
        assert_eq!(writer.sample_count(), 1);

        writer.write_sample(1, 0, 1_002_000, StatusFlags::empty(), &[("a.py", "f", 1)]);
        assert_eq!(writer.sample_count(), 2);

        writer.write_sample(2, 0, 1_003_000, StatusFlags::empty(), &[("b.py", "g", 2)]);
        assert_eq!(writer.sample_count(), 3);
    }

    #[test]
    fn test_write_sample_raw() {
        let cursor = Cursor::new(Vec::new());
        let mut writer = ProfileWriter::new(cursor, WriteOptions::no_compression()).unwrap();
        writer.set_start_timestamp(1_000_000);

        // Pre-intern strings and frames
        let file_idx = writer.intern_string("test.py");
        let func_idx = writer.intern_string("main");
        let frame_idx = writer.intern_frame("test.py", "main", 10);

        assert_eq!(file_idx, 0);
        assert_eq!(func_idx, 1);
        assert_eq!(frame_idx, 0);

        // Write sample with raw frame indices
        writer.write_sample_raw(123, 0, 1_001_000, StatusFlags::HAS_GIL, &[frame_idx]);
        assert_eq!(writer.sample_count(), 1);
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
            writer.set_sample_interval(500);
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
        assert_eq!(reader.sample_interval(), 500);
        assert_eq!(reader.sample_count(), 0);
        assert_eq!(reader.thread_count(), 0);

        let mut cursor = reader.samples();
        assert!(cursor.next().is_none());
        assert!(reader.strings().is_empty());
        assert!(reader.frames().is_empty());

        std::fs::remove_file(&temp_path).ok();
    }

    #[test]
    fn test_write_sample_with_opcodes() {
        use crate::collectors::binary_format::reader::ProfileReader;

        let mut buf = Cursor::new(Vec::new());
        {
            let mut writer = ProfileWriter::new(&mut buf, WriteOptions::no_compression()).unwrap();
            writer.set_python_version(3, 12, 0);
            writer.set_start_timestamp(1_000_000);
            writer.set_sample_interval(1000);

            writer.write_sample_with_opcodes(
                1,
                0,
                1_001_000,
                StatusFlags::empty(),
                &[
                    ("test.py", "func1", 10, Some(100)),
                    ("test.py", "func2", 20, None),
                ],
            );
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
            writer.set_sample_interval(1000);

            writer.write_sample_with_positions(
                1,
                0,
                1_001_000,
                StatusFlags::empty(),
                &[(
                    "test.py",
                    "func",
                    FramePosition {
                        lineno: 10,
                        end_lineno: 15,
                        column: 5,
                        end_column: 20,
                        opcode: Some(42),
                    },
                )],
            );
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
            writer.set_sample_interval(1000);

            // Write samples with multiple unique frames
            writer.write_sample(
                1,
                0,
                1_001_000,
                StatusFlags::empty(),
                &[("a.py", "f1", 1), ("b.py", "f2", 2), ("c.py", "f3", 3)],
            );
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
