//! Binary profile reader.
//!
//! High-performance reader for the binary profile format with support for
//! zstd decompression and streaming sample iteration.

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use rustc_hash::FxHashMap;

use super::encoding::{self, DecodedRecordKind, DecodedSample, ThreadDecoderState};
use super::error::{Error, Result};
use super::header::{Footer, Header, COMPRESSION_NONE, COMPRESSION_ZSTD, FOOTER_SIZE, HEADER_SIZE};
use super::tables;
use super::types::{ProfileFrame, RepeatRunRef, ReplayRecordRef, SampleRef};
use super::varint::ReadCursor;

/// Buffer size for reading (512KB, same as C implementation).
const READ_BUFFER_SIZE: usize = 512 * 1024;

/// Binary profile reader.
pub struct ProfileReader {
    /// Profile file path, used to lazily stream sample data.
    path: PathBuf,
    /// File header.
    header: Header,
    /// Whether byte swapping is needed (cross-endian file).
    needs_swap: bool,
    /// String table.
    strings: Vec<String>,
    /// Frame table.
    frames: Vec<ProfileFrame>,
    /// Sample section size in file bytes.
    sample_data_size: u64,
    /// Total file size (from footer, used in stats).
    file_size: u64,
}

impl ProfileReader {
    /// Open a profile file for reading.
    ///
    /// # Errors
    /// Returns an error if the file cannot be opened, the header/footer is invalid,
    /// or the file size doesn't match.
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self> {
        let path = path.as_ref();
        let file = File::open(path)?;
        let file_size = file.metadata()?.len();
        let mut reader = BufReader::with_capacity(READ_BUFFER_SIZE, file);

        let (header, needs_swap) = Header::read(&mut reader)?;
        let footer = Footer::read(&mut reader, needs_swap)?;

        if footer.total_file_size != file_size {
            return Err(Error::FileSizeMismatch {
                expected: footer.total_file_size,
                actual: file_size,
            });
        }

        let header_size = HEADER_SIZE as u64;
        let footer_size = FOOTER_SIZE as u64;
        let min_file_size = header_size + footer_size;
        if file_size < min_file_size {
            return Err(Error::InvalidLayout("file too small for header and footer"));
        }
        if header.string_table_offset < header_size {
            return Err(Error::InvalidLayout(
                "string table offset before sample section",
            ));
        }
        if header.string_table_offset > header.frame_table_offset {
            return Err(Error::InvalidLayout(
                "string table offset after frame table offset",
            ));
        }
        let footer_start = file_size - footer_size;
        if header.frame_table_offset > footer_start {
            return Err(Error::InvalidLayout("frame table overlaps footer"));
        }

        let sample_data_size = header.string_table_offset - header_size;
        let string_table_size = header.frame_table_offset - header.string_table_offset;
        let frame_table_size = footer_start - header.frame_table_offset;

        reader.seek(SeekFrom::Start(header.string_table_offset))?;
        let mut string_reader = reader.by_ref().take(string_table_size);
        let strings =
            tables::read_string_table_from_reader(&mut string_reader, footer.string_count)?;

        reader.seek(SeekFrom::Start(header.frame_table_offset))?;
        let mut frame_reader = reader.by_ref().take(frame_table_size);
        let frames = tables::read_frame_table_from_reader_with_version(
            &mut frame_reader,
            footer.frame_count,
            header.version,
        )?;

        Ok(Self {
            path: path.to_path_buf(),
            header,
            needs_swap,
            strings,
            frames,
            sample_data_size,
            file_size,
        })
    }

    /// Get the file header.
    #[inline]
    #[must_use]
    pub fn header(&self) -> &Header {
        &self.header
    }

    /// Get Python version as (major, minor, micro).
    #[inline]
    #[must_use]
    pub fn python_version(&self) -> (u8, u8, u8) {
        self.header.python_version_tuple()
    }

    /// Get start timestamp in microseconds.
    #[inline]
    #[must_use]
    pub fn start_timestamp(&self) -> u64 {
        self.header.start_timestamp_us
    }

    /// Get sample interval in microseconds.
    #[inline]
    #[must_use]
    pub fn sample_interval(&self) -> u64 {
        self.header.sample_interval_us
    }

    /// Get total sample count.
    #[inline]
    #[must_use]
    pub fn sample_count(&self) -> u32 {
        self.header.sample_count
    }

    /// Get thread count.
    #[inline]
    #[must_use]
    pub fn thread_count(&self) -> u32 {
        self.header.thread_count
    }

    /// Get the string table.
    #[inline]
    #[must_use]
    pub fn strings(&self) -> &[String] {
        &self.strings
    }

    /// Get the frame table.
    #[inline]
    #[must_use]
    pub fn frames(&self) -> &[ProfileFrame] {
        &self.frames
    }

    /// Resolve a string index to its value.
    #[inline]
    #[must_use]
    pub fn get_string(&self, idx: u32) -> Option<&str> {
        self.strings.get(idx as usize).map(String::as_str)
    }

    /// Resolve a frame index to its components.
    #[inline]
    #[must_use]
    pub fn get_frame(&self, idx: u32) -> Option<&ProfileFrame> {
        self.frames.get(idx as usize)
    }

    /// Iterate over all samples (streaming, zero-copy).
    ///
    /// Returns a [`SampleCursor`] that yields [`SampleRef`] values whose
    /// frame slices borrow from internal decoder state — zero per-sample
    /// heap allocation. Call [`SampleRef::to_owned`] when the data must
    /// outlive the next [`LendingIterator::next`] call.
    ///
    /// # Usage
    ///
    /// ```ignore
    /// let mut cursor = reader.samples();
    /// while let Some(Ok(sample)) = cursor.next() {
    ///     // sample.frames is &[u32] — zero allocation
    /// }
    /// ```
    #[must_use]
    pub fn samples(&self) -> SampleCursor {
        SampleCursor {
            core: self.new_core(),
        }
    }

    /// Iterate over replay records while preserving REPEAT boundaries.
    #[must_use]
    pub fn replay_records(&self) -> ReplayCursor {
        ReplayCursor {
            core: self.new_core(),
        }
    }

    fn new_core(&self) -> IteratorCore {
        IteratorCore::new(
            self.open_sample_stream(),
            self.header.start_timestamp_us,
            self.needs_swap,
        )
    }

    /// Get compression type name.
    pub fn compression_type(&self) -> &'static str {
        super::header::CompressionType::from_u32(self.header.compression)
            .map_or("unknown", super::header::CompressionType::as_str)
    }

    /// Get statistics about the file.
    #[must_use]
    pub fn stats(&self) -> ReaderStats {
        ReaderStats {
            file_size: self.file_size,
            sample_count: self.header.sample_count,
            thread_count: self.header.thread_count,
            string_count: self.strings.len() as u32,
            frame_count: self.frames.len() as u32,
            sample_data_size: self.sample_data_size as usize,
            compression: self.compression_type(),
        }
    }

    fn open_sample_stream(&self) -> Result<Box<dyn Read>> {
        Self::open_sample_stream_from(&self.path, self.sample_data_size, self.header.compression)
    }

    fn open_sample_stream_from(
        path: &Path,
        sample_data_size: u64,
        compression: u32,
    ) -> Result<Box<dyn Read>> {
        let file = File::open(path)?;
        let mut reader = BufReader::with_capacity(READ_BUFFER_SIZE, file);
        reader.seek(SeekFrom::Start(HEADER_SIZE as u64))?;
        let sample_stream = reader.take(sample_data_size);

        match compression {
            COMPRESSION_NONE => Ok(Box::new(sample_stream)),
            COMPRESSION_ZSTD => {
                #[cfg(feature = "compression")]
                {
                    let decoder = zstd::Decoder::new(sample_stream)
                        .map_err(|e| Error::Decompression(e.to_string()))?;
                    Ok(Box::new(decoder))
                }
                #[cfg(not(feature = "compression"))]
                {
                    Err(Error::CompressionNotAvailable)
                }
            }
            code => Err(Error::UnsupportedCompression { code }),
        }
    }
}

/// Statistics about a profile file.
#[derive(Debug, PartialEq, Eq)]
pub struct ReaderStats {
    pub file_size: u64,
    pub sample_count: u32,
    pub thread_count: u32,
    pub string_count: u32,
    pub frame_count: u32,
    pub sample_data_size: usize,
    pub compression: &'static str,
}

/// An iterator that can yield items borrowing from its own state —
/// something `std::iter::Iterator` still can't do after 10 years.
///
/// The standard `Iterator` trait requires `Item` to be independent of
/// `&mut self`, so returning references into the iterator's own buffers
/// is impossible without this.  GATs (stable since 1.65) finally let us
/// tie the item lifetime to the borrow of `self`.
pub trait LendingIterator {
    /// The item type, parameterised over the borrow lifetime.
    type Item<'a>
    where
        Self: 'a;

    /// Advance and return the next item, borrowing from `self`.
    fn next(&mut self) -> Option<Self::Item<'_>>;
}

/// Lending cursor over samples.
///
/// Avoids per-sample heap allocation: frame indices are borrowed from
/// internal decoder state via [`SampleRef`].
pub struct SampleCursor {
    core: IteratorCore,
}

impl LendingIterator for SampleCursor {
    type Item<'a> = Result<SampleRef<'a>>;

    fn next(&mut self) -> Option<Self::Item<'_>> {
        let decoded = match self.core.next_decoded()? {
            Ok(d) => d,
            Err(e) => return Some(Err(e)),
        };
        let key = (decoded.thread_id, decoded.process_id);
        Some(Ok(SampleRef {
            thread_id: decoded.thread_id,
            process_id: decoded.process_id,
            timestamp_us: decoded.timestamp_us,
            status: decoded.status,
            frames: &self.core.thread_states[&key].current_stack,
        }))
    }
}

/// Lending cursor over replay records.
pub struct ReplayCursor {
    core: IteratorCore,
}

impl LendingIterator for ReplayCursor {
    type Item<'a> = Result<ReplayRecordRef<'a>>;

    fn next(&mut self) -> Option<Self::Item<'_>> {
        let kind = match self.core.decode_next_record()? {
            Ok(kind) => kind,
            Err(e) => return Some(Err(e)),
        };
        let first = self.core.decode_out.first().copied()?;
        let key = (first.thread_id, first.process_id);
        let frames = &self.core.thread_states[&key].current_stack;

        match kind {
            DecodedRecordKind::Single => Some(Ok(ReplayRecordRef::Sample(SampleRef {
                thread_id: first.thread_id,
                process_id: first.process_id,
                timestamp_us: first.timestamp_us,
                status: first.status,
                frames,
            }))),
            DecodedRecordKind::Repeat => Some(Ok(ReplayRecordRef::Repeat(RepeatRunRef {
                thread_id: first.thread_id,
                process_id: first.process_id,
                frames,
                entries: &self.core.decode_out,
            }))),
        }
    }
}

/// Chunked stream buffer that reads from a `Box<dyn Read>` in fixed-size
/// chunks, compacts consumed data, and tracks EOF.  This isolates all
/// buffer management from decode logic.
struct StreamBuffer {
    stream: Option<Box<dyn Read>>,
    /// Accumulated undecoded bytes.
    buf: Vec<u8>,
    /// Scratch space for `stream.read()`.
    read_buf: Vec<u8>,
    /// Current read position in `buf`.
    pos: usize,
    /// Whether the underlying stream has been exhausted.
    eof: bool,
}

struct IteratorCore {
    start_timestamp: u64,
    needs_swap: bool,
    stream_buf: StreamBuffer,
    init_error: Option<Error>,
    thread_states: FxHashMap<(u64, u32), ThreadDecoderState>,
    /// Reusable decode output buffer.  After a decode call produces
    /// multiple samples (REPEAT), the vec is reversed in-place so that
    /// `pop()` yields them in forward order — O(1) per yield, zero
    /// extra allocation, and the Vec's backing memory is preserved.
    decode_out: Vec<DecodedSample>,
}

impl StreamBuffer {
    fn new(stream: Option<Box<dyn Read>>, buf_capacity: usize, read_size: usize) -> Self {
        Self {
            stream,
            buf: Vec::with_capacity(buf_capacity),
            read_buf: vec![0u8; read_size],
            pos: 0,
            eof: false,
        }
    }

    /// Whether the underlying stream has been exhausted.
    #[inline]
    fn is_eof(&self) -> bool {
        self.eof
    }

    /// Whether there are undecoded bytes remaining.
    #[inline]
    fn has_data(&self) -> bool {
        self.pos < self.buf.len()
    }

    /// Compact consumed bytes and read the next chunk from the stream.
    fn fill(&mut self) -> Result<()> {
        let compact_threshold = self.read_buf.len() * 2;
        if self.pos > 0 && (self.pos > compact_threshold || self.pos == self.buf.len()) {
            let unread = self.buf.len().saturating_sub(self.pos);
            self.buf.copy_within(self.pos.., 0);
            self.buf.truncate(unread);
            self.pos = 0;
        }

        let Some(stream) = &mut self.stream else {
            self.eof = true;
            return Ok(());
        };
        let read = stream.read(&mut self.read_buf)?;
        if read == 0 {
            self.eof = true;
            return Ok(());
        }
        self.buf.extend_from_slice(&self.read_buf[..read]);
        Ok(())
    }
}

impl IteratorCore {
    fn new(stream_result: Result<Box<dyn Read>>, start_timestamp: u64, needs_swap: bool) -> Self {
        let (stream, init_error) = match stream_result {
            Ok(s) => (Some(s), None),
            Err(e) => (None, Some(e)),
        };
        Self {
            start_timestamp,
            needs_swap,
            stream_buf: StreamBuffer::new(stream, READ_BUFFER_SIZE * 2, READ_BUFFER_SIZE),
            init_error,
            thread_states: FxHashMap::default(),
            decode_out: Vec::with_capacity(1),
        }
    }

    /// Low-level: decode the next encoded record into `decode_out`.
    fn decode_next_record(&mut self) -> Option<Result<DecodedRecordKind>> {
        if let Some(err) = self.init_error.take() {
            return Some(Err(err));
        }

        let sb = &mut self.stream_buf;
        loop {
            if sb.has_data() {
                // decode_sample_record_into saves/restores cursor on error, so the
                // buffer position is never corrupted by a partial decode.
                let result = {
                    let mut cursor = ReadCursor::from_offset(&sb.buf, sb.pos);
                    let r = encoding::decode_sample_record_into(
                        &mut cursor,
                        self.start_timestamp,
                        &mut self.thread_states,
                        self.needs_swap,
                        &mut self.decode_out,
                    );
                    sb.pos = cursor.pos();
                    r
                };
                match result {
                    Ok(kind) => {
                        if self.decode_out.is_empty() {
                            continue;
                        }
                        return Some(Ok(kind));
                    }
                    Err(err) if !sb.is_eof() => {
                        // pos was restored by decode_sample_record_into.
                        // Try to bring in more data; if we get some, retry.
                        if let Err(fill_err) = sb.fill() {
                            return Some(Err(fill_err));
                        }
                        if !sb.is_eof() {
                            continue;
                        }
                        // No more data — the record is genuinely truncated/corrupt.
                        return Some(Err(err));
                    }
                    Err(err) => return Some(Err(err)),
                }
            }

            if sb.is_eof() {
                return None;
            }
            if let Err(err) = sb.fill() {
                return Some(Err(err));
            }
        }
    }

    /// Low-level: advance to the next decoded sample metadata.
    ///
    /// Frame indices are *not* included — they live in
    /// `thread_states[(thread_id, process_id)].current_stack` and
    /// can be borrowed from there without allocation.
    fn next_decoded(&mut self) -> Option<Result<DecodedSample>> {
        // Yield pending samples from a previous REPEAT decode.
        // decode_out is stored reversed so pop() yields in forward order.
        if let Some(decoded) = self.decode_out.pop() {
            return Some(Ok(decoded));
        }

        let kind = match self.decode_next_record()? {
            Ok(kind) => kind,
            Err(e) => return Some(Err(e)),
        };
        if matches!(kind, DecodedRecordKind::Repeat) {
            // Reverse so pop() yields in original (forward) order.
            self.decode_out.reverse();
        }
        let first = self.decode_out.pop()?;
        Some(Ok(first))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collectors::binary_format::writer::{ProfileWriter, WriteOptions};
    use crate::collectors::binary_format::StatusFlags;
    use std::io::Cursor;

    /// Helper to create a profile file for testing and return the reader
    fn create_test_profile(test_name: &str) -> (ProfileReader, std::path::PathBuf) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);

        let mut buf = Cursor::new(Vec::new());
        {
            let mut writer = ProfileWriter::new(&mut buf, WriteOptions::no_compression()).unwrap();
            writer.set_python_version(3, 12, 5);
            writer.set_start_timestamp(1_000_000);
            writer.set_sample_interval(1000);

            writer.write_sample(
                123,
                0,
                1_001_000,
                StatusFlags::HAS_GIL,
                &[("test.py", "main", 10), ("helper.py", "helper", 20)],
            );
            writer.write_sample(
                456,
                1,
                1_002_000,
                StatusFlags::ON_CPU,
                &[("other.py", "other", 30)],
            );
            writer.finish().unwrap();
        }

        let data = buf.into_inner();
        let temp_dir = std::env::temp_dir();
        let unique_id = COUNTER.fetch_add(1, Ordering::SeqCst);
        let temp_path = temp_dir.join(format!(
            "test_reader_{}_{}_{}.bin",
            test_name,
            std::process::id(),
            unique_id
        ));
        std::fs::write(&temp_path, &data).unwrap();

        let reader = ProfileReader::open(&temp_path).unwrap();
        (reader, temp_path)
    }

    #[test]
    fn test_reader_strings() {
        let (reader, path) = create_test_profile("strings");

        let strings = reader.strings();
        // Should have: test.py, main, helper.py, helper, other.py, other
        assert_eq!(strings.len(), 6);
        assert!(strings.contains(&"test.py".to_string()));
        assert!(strings.contains(&"main".to_string()));
        assert!(strings.contains(&"helper.py".to_string()));
        assert!(strings.contains(&"helper".to_string()));
        assert!(strings.contains(&"other.py".to_string()));
        assert!(strings.contains(&"other".to_string()));

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn test_reader_frames() {
        let (reader, path) = create_test_profile("frames");

        let frames = reader.frames();
        // Should have 3 unique frames
        assert_eq!(frames.len(), 3);

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn test_reader_get_string_invalid() {
        let (reader, path) = create_test_profile("get_string_invalid");

        // Very large index should be invalid
        let s = reader.get_string(99999);
        assert!(s.is_none());

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn test_reader_get_frame_invalid() {
        let (reader, path) = create_test_profile("get_frame_invalid");

        let frame = reader.get_frame(99999);
        assert!(frame.is_none());

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn test_reader_stats() {
        let (reader, path) = create_test_profile("stats");

        let stats = reader.stats();
        assert!(stats.file_size > 0);
        assert_eq!(stats.sample_count, 2);
        assert_eq!(stats.thread_count, 2);
        assert_eq!(stats.string_count, 6);
        assert_eq!(stats.frame_count, 3);
        assert!(stats.sample_data_size > 0);
        assert_eq!(stats.compression, "none");

        std::fs::remove_file(&path).ok();
    }

    #[test]
    #[cfg(feature = "compression")]
    fn test_reader_compression_type_zstd() {
        use crate::collectors::binary_format::writer::WriteOptions;

        let mut buf = Cursor::new(Vec::new());
        {
            let mut writer = ProfileWriter::new(&mut buf, WriteOptions::zstd()).unwrap();
            writer.set_python_version(3, 12, 0);
            writer.set_start_timestamp(1_000_000);
            writer.set_sample_interval(1000);
            writer.write_sample(1, 0, 1_001_000, StatusFlags::empty(), &[("a.py", "f", 1)]);
            writer.finish().unwrap();
        }

        let data = buf.into_inner();
        let temp_dir = std::env::temp_dir();
        let temp_path = temp_dir.join("test_compression_type_zstd.bin");
        std::fs::write(&temp_path, &data).unwrap();

        let reader = ProfileReader::open(&temp_path).unwrap();
        assert_eq!(reader.compression_type(), "zstd");

        std::fs::remove_file(&temp_path).ok();
    }

    #[test]
    fn test_iter_samples() {
        let (reader, path) = create_test_profile("iter_samples");

        let mut cursor = reader.samples();
        let first_sample = cursor.next().unwrap().unwrap();
        assert_eq!(first_sample.thread_id, 123);
        assert_eq!(first_sample.process_id, 0);
        assert_eq!(first_sample.frames.len(), 2);

        let second_sample = cursor.next().unwrap().unwrap();
        assert_eq!(second_sample.thread_id, 456);
        assert_eq!(second_sample.process_id, 1);
        assert_eq!(second_sample.frames.len(), 1);

        assert!(cursor.next().is_none());

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn test_replay_records_preserve_repeat_boundaries() {
        let mut buf = Cursor::new(Vec::new());
        {
            let mut writer = ProfileWriter::new(&mut buf, WriteOptions::no_compression()).unwrap();
            writer.set_python_version(3, 12, 0);
            writer.set_start_timestamp(1_000_000);
            writer.set_sample_interval(1000);
            writer.write_sample(
                7,
                0,
                1_001_000,
                StatusFlags::HAS_GIL,
                &[("test.py", "func", 1)],
            );
            writer.write_sample(
                7,
                0,
                1_002_000,
                StatusFlags::HAS_GIL,
                &[("test.py", "func", 1)],
            );
            writer.write_sample(
                7,
                0,
                1_003_000,
                StatusFlags::ON_CPU,
                &[("test.py", "func", 1)],
            );
            writer.finish().unwrap();
        }

        let temp_dir = std::env::temp_dir();
        let temp_path = temp_dir.join("test_replay_records_preserve_repeat_boundaries.bin");
        std::fs::write(&temp_path, buf.into_inner()).unwrap();

        let reader = ProfileReader::open(&temp_path).unwrap();
        let mut cursor = reader.replay_records();

        match cursor.next().unwrap().unwrap() {
            ReplayRecordRef::Sample(_) => {}
            ReplayRecordRef::Repeat(_) => panic!("expected single sample"),
        }
        match cursor.next().unwrap().unwrap() {
            ReplayRecordRef::Repeat(run) => {
                assert_eq!(run.thread_id, 7);
                assert_eq!(run.process_id, 0);
                assert_eq!(run.frames.len(), 1);
                assert_eq!(run.entries.len(), 2);
                assert_eq!(run.entries[0].timestamp_us, 1_002_000);
                assert_eq!(run.entries[1].timestamp_us, 1_003_000);
                assert_eq!(run.entries[0].status, StatusFlags::HAS_GIL);
                assert_eq!(run.entries[1].status, StatusFlags::ON_CPU);
            }
            ReplayRecordRef::Sample(_) => panic!("expected repeat run"),
        }
        assert!(cursor.next().is_none());

        std::fs::remove_file(&temp_path).ok();
    }

    #[test]
    fn test_open_nonexistent_file() {
        let result = ProfileReader::open("/nonexistent/path/to/file.bin");
        assert!(result.is_err());
    }

    #[test]
    fn test_open_empty_file() {
        let temp_dir = std::env::temp_dir();
        let temp_path = temp_dir.join("test_empty_file.bin");
        std::fs::write(&temp_path, []).unwrap();

        let result = ProfileReader::open(&temp_path);
        assert!(result.is_err());

        std::fs::remove_file(&temp_path).ok();
    }

    #[test]
    fn test_open_invalid_magic() {
        let temp_dir = std::env::temp_dir();
        let temp_path = temp_dir.join("test_invalid_magic.bin");
        // Write garbage data that won't have valid magic
        std::fs::write(&temp_path, b"not a profile file at all").unwrap();

        let result = ProfileReader::open(&temp_path);
        assert!(result.is_err());

        std::fs::remove_file(&temp_path).ok();
    }

    #[test]
    fn test_open_invalid_layout_offsets() {
        // GIVEN
        let (_, path) = create_test_profile("invalid_layout_offsets");
        let mut data = std::fs::read(&path).unwrap();
        data[36..44].copy_from_slice(&0u64.to_le_bytes());
        std::fs::write(&path, &data).unwrap();

        // WHEN
        let result = ProfileReader::open(&path);

        // THEN
        assert!(matches!(
            result,
            Err(Error::InvalidLayout(
                "string table offset before sample section"
            ))
        ));

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn test_iter_samples_unsupported_compression() {
        // GIVEN
        let (_, path) = create_test_profile("unsupported_compression");
        let mut data = std::fs::read(&path).unwrap();
        data[52..56].copy_from_slice(&99u32.to_le_bytes());
        std::fs::write(&path, &data).unwrap();

        // WHEN
        let reader = ProfileReader::open(&path).unwrap();
        let mut cursor = reader.samples();
        let first = cursor.next();

        // THEN
        assert!(matches!(
            first,
            Some(Err(Error::UnsupportedCompression { code: 99 }))
        ));

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn test_empty_profile() {
        let mut buf = Cursor::new(Vec::new());
        {
            let mut writer = ProfileWriter::new(&mut buf, WriteOptions::no_compression()).unwrap();
            writer.set_python_version(3, 13, 0);
            writer.set_start_timestamp(5_000_000);
            writer.set_sample_interval(500);
            // No samples
            writer.finish().unwrap();
        }

        let data = buf.into_inner();
        let temp_dir = std::env::temp_dir();
        let temp_path = temp_dir.join("test_empty_profile_reader.bin");
        std::fs::write(&temp_path, &data).unwrap();

        let reader = ProfileReader::open(&temp_path).unwrap();
        assert_eq!(reader.sample_count(), 0);
        assert_eq!(reader.thread_count(), 0);
        assert!(reader.strings().is_empty());
        assert!(reader.frames().is_empty());

        let mut cursor = reader.samples();
        assert!(cursor.next().is_none());

        std::fs::remove_file(&temp_path).ok();
    }

    /// A `Read` that yields data in tiny chunks to force sample records to
    /// straddle decode-buffer boundaries.
    struct TrickleReader {
        data: Vec<u8>,
        cursor: usize,
        chunk_size: usize,
    }

    impl TrickleReader {
        fn new(data: Vec<u8>, chunk_size: usize) -> Self {
            Self {
                data,
                cursor: 0,
                chunk_size,
            }
        }
    }

    impl std::io::Read for TrickleReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let remaining = self.data.len() - self.cursor;
            if remaining == 0 {
                return Ok(0);
            }
            let n = buf.len().min(self.chunk_size).min(remaining);
            buf[..n].copy_from_slice(&self.data[self.cursor..self.cursor + n]);
            self.cursor += n;
            Ok(n)
        }
    }

    #[test]
    fn test_buffer_boundary_retry() {
        use crate::collectors::binary_format::writer::{ProfileWriter, WriteOptions};

        // GIVEN
        let mut file_buf = Cursor::new(Vec::new());
        {
            let mut w = ProfileWriter::new(&mut file_buf, WriteOptions::no_compression()).unwrap();
            w.set_python_version(3, 12, 0);
            w.set_start_timestamp(0);
            w.set_sample_interval(1000);

            for i in 0..20u64 {
                let frames: Vec<(&str, &str, i32)> = (0..5)
                    .map(|j| ("file.py", "func", (i * 5 + j) as i32))
                    .collect();
                w.write_sample(1, 0, i * 1000, StatusFlags::HAS_GIL, &frames);
            }
            for i in 20..30u64 {
                w.write_sample(
                    1,
                    0,
                    i * 1000,
                    StatusFlags::ON_CPU,
                    &[("file.py", "func", 999)],
                );
            }
            w.finish().unwrap();
        }

        let file_data = file_buf.into_inner();

        let temp_dir = std::env::temp_dir();
        let ref_path = temp_dir.join(format!("test_boundary_ref_{}.bin", std::process::id()));
        std::fs::write(&ref_path, &file_data).unwrap();
        let ref_reader = ProfileReader::open(&ref_path).unwrap();
        let mut ref_cursor = ref_reader.samples();
        let mut ref_samples = Vec::new();
        while let Some(Ok(sample)) = ref_cursor.next() {
            ref_samples.push(sample.to_owned());
        }

        let header = ref_reader.header();
        let sample_data_size = ref_reader.stats().sample_data_size;
        let header_size = super::HEADER_SIZE;
        let raw_samples = &file_data[header_size..header_size + sample_data_size];

        // WHEN
        let trickle = TrickleReader::new(raw_samples.to_vec(), 7);
        let mut trickle_cursor = SampleCursor {
            core: IteratorCore {
                start_timestamp: header.start_timestamp_us,
                needs_swap: false,
                stream_buf: StreamBuffer::new(Some(Box::new(trickle)), 64, 7),
                init_error: None,
                thread_states: FxHashMap::default(),
                decode_out: Vec::new(),
            },
        };

        let mut trickle_samples = Vec::new();
        while let Some(Ok(sample)) = trickle_cursor.next() {
            trickle_samples.push(sample.to_owned());
        }

        // THEN
        assert_eq!(
            trickle_samples.len(),
            ref_samples.len(),
            "sample count mismatch: trickle={} ref={}",
            trickle_samples.len(),
            ref_samples.len()
        );
        for (i, (t, r)) in trickle_samples.iter().zip(ref_samples.iter()).enumerate() {
            assert_eq!(t, r, "sample {i} differs");
        }

        std::fs::remove_file(&ref_path).ok();
    }
}
