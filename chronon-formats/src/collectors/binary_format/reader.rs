//! Binary profile reader.
//!
//! High-performance reader for the binary profile format with support for
//! zstd decompression and streaming sample iteration.

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use rustc_hash::FxHashMap;

use super::super::utils::ThreadKey;
use super::encoding::{
    self, DecodedRecordKind, DecodedSample, RecordPrefix, ThreadDecoderState, MAX_REPEAT_RUN_LEN,
};
use super::error::{Error, Result};
use super::header::{Footer, Header, COMPRESSION_NONE, COMPRESSION_ZSTD, FOOTER_SIZE, HEADER_SIZE};
use super::metadata;
use super::tables;
use super::types::{
    ProfileFrame, RepeatRunRef, ReplayRecordRef, ResolvedFrame, SampleRef, StackEncoding,
    StatusFlags,
};
use super::varint::{self, ReadCursor};
use crate::collectors::capture::CaptureMetadata;

/// Buffer size for reading (512KB, same as C implementation).
const READ_BUFFER_SIZE: usize = 512 * 1024;
const MAX_DECODED_REPEAT_CHUNK: usize = MAX_REPEAT_RUN_LEN;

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
    /// Optional capture metadata section.
    metadata: Option<CaptureMetadata>,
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

        // The optional metadata section sits between the frame table and the
        // footer. A zero offset (always the case for version-3 files) means no
        // section, so the frame table runs all the way to the footer.
        let frame_table_end = if header.metadata_offset == 0 {
            footer_start
        } else {
            if header.metadata_offset < header.frame_table_offset
                || header.metadata_offset > footer_start
            {
                return Err(Error::InvalidLayout(
                    "metadata offset outside frame/footer bounds",
                ));
            }
            header.metadata_offset
        };

        let sample_data_size = header.string_table_offset - header_size;
        let string_table_size = header.frame_table_offset - header.string_table_offset;
        let frame_table_size = frame_table_end - header.frame_table_offset;
        let metadata_size = footer_start - frame_table_end;
        if u64::from(footer.string_count) > string_table_size {
            return Err(Error::InvalidLayout(
                "string count exceeds string table size",
            ));
        }
        if u64::from(footer.frame_count) > frame_table_size / 8 {
            return Err(Error::InvalidLayout("frame count exceeds frame table size"));
        }

        reader.seek(SeekFrom::Start(header.string_table_offset))?;
        let mut string_reader = reader.by_ref().take(string_table_size);
        let strings =
            tables::read_string_table_from_bounded_reader(&mut string_reader, footer.string_count)?;

        reader.seek(SeekFrom::Start(header.frame_table_offset))?;
        let mut frame_reader = reader.by_ref().take(frame_table_size);
        let frames =
            tables::read_frame_table_from_bounded_reader(&mut frame_reader, footer.frame_count)?;

        let string_count = u32::try_from(strings.len())
            .map_err(|_| Error::IntegerOverflow("string table length"))?;
        for frame in &frames {
            for index in [frame.file_name_idx, frame.func_name_idx] {
                if index >= string_count {
                    return Err(Error::InvalidStringIndex {
                        index,
                        count: string_count,
                    });
                }
            }
        }

        // The writer emits offset 0 for "no metadata", so a nonzero offset with
        // an empty section means truncation, not absence: reject it.
        let metadata = if header.metadata_offset == 0 {
            None
        } else if metadata_size == 0 {
            return Err(Error::InvalidLayout("metadata section is empty"));
        } else {
            reader.seek(SeekFrom::Start(header.metadata_offset))?;
            let mut metadata_reader = reader.by_ref().take(metadata_size);
            Some(metadata::read_capture_metadata(&mut metadata_reader)?)
        };

        Ok(Self {
            path: path.to_path_buf(),
            header,
            needs_swap,
            strings,
            frames,
            metadata,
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
    pub fn sample_interval(&self) -> Option<std::num::NonZeroU64> {
        std::num::NonZeroU64::new(self.header.sample_interval_us)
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

    /// Get the capture metadata section, when present.
    ///
    /// Returns `None` for profiles written without metadata (including all
    /// version-3 files).
    #[inline]
    #[must_use]
    pub fn capture_metadata(&self) -> Option<&CaptureMetadata> {
        self.metadata.as_ref()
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

    /// Resolve a frame index against the frame and string tables without allocating.
    ///
    /// Returns an error when the frame or its string-table references are invalid.
    #[inline]
    pub fn resolve(&self, frame_idx: u32) -> Result<ResolvedFrame<'_>> {
        let frame = self.get_frame(frame_idx).ok_or(Error::InvalidFrameIndex {
            index: frame_idx,
            count: u32::try_from(self.frames.len())
                .map_err(|_| Error::IntegerOverflow("frame table length"))?,
        })?;
        self.resolve_frame(frame)
    }

    /// Resolve a stored frame against the string table without allocating.
    #[inline]
    pub fn resolve_frame<'a>(&'a self, frame: &ProfileFrame) -> Result<ResolvedFrame<'a>> {
        let string_count = u32::try_from(self.strings.len())
            .map_err(|_| Error::IntegerOverflow("string table length"))?;
        let file_name = self
            .get_string(frame.file_name_idx)
            .ok_or(Error::InvalidStringIndex {
                index: frame.file_name_idx,
                count: string_count,
            })?;
        let func_name = self
            .get_string(frame.func_name_idx)
            .ok_or(Error::InvalidStringIndex {
                index: frame.func_name_idx,
                count: string_count,
            })?;
        Ok(ResolvedFrame {
            kind: frame.kind,
            file_name,
            func_name,
            line: frame.position.lineno,
            end_line: optional_position(frame.position.end_lineno),
            column: optional_position(frame.position.column),
            end_column: optional_position(frame.position.end_column),
            opcode: frame.position.opcode,
        })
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
    /// let mut cursor = reader.samples()?;
    /// while let Some(Ok(sample)) = cursor.next() {
    ///     // sample.frames is &[u32] — zero allocation
    /// }
    /// ```
    pub fn samples(&self) -> Result<SampleCursor> {
        Ok(SampleCursor {
            core: self.new_core()?,
        })
    }

    /// Iterate over replay records while preserving REPEAT boundaries.
    pub fn replay_records(&self) -> Result<ReplayCursor> {
        Ok(ReplayCursor {
            core: self.new_core()?,
            primed: None,
        })
    }

    fn new_core(&self) -> Result<IteratorCore> {
        Ok(IteratorCore::new(
            self.open_sample_stream()?,
            self.header.start_timestamp_us,
            self.needs_swap,
            u32::try_from(self.frames.len())
                .map_err(|_| Error::IntegerOverflow("frame table length"))?,
        ))
    }

    /// Get compression type name.
    pub fn compression_type(&self) -> &'static str {
        match self.header.compression {
            super::header::COMPRESSION_NONE => "none",
            super::header::COMPRESSION_ZSTD => "zstd",
            _ => "unknown",
        }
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
                let decoder = zstd::Decoder::new(sample_stream).map_err(Error::Decompression)?;
                Ok(Box::new(decoder))
            }
            code => Err(Error::UnsupportedCompression { code }),
        }
    }
}

#[inline]
fn optional_position(value: i32) -> Option<i32> {
    (value >= 0).then_some(value)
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
        let key = ThreadKey::from_profile_ids(decoded.thread_id, decoded.process_id);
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
    primed: Option<DecodedRecordKind>,
}

impl ReplayCursor {
    /// Decode enough input to determine whether another replay record is available.
    ///
    /// The returned cursor preserves the decoded record for
    /// [`LendingIterator::next`]. Consuming `self` ensures a decode failure also
    /// consumes the unusable cursor instead of allowing a later call to mistake
    /// the failure for EOF.
    pub fn prime(mut self) -> Result<(Self, bool)> {
        if self.primed.is_some() {
            return Ok((self, true));
        }
        match self.core.decode_next_record() {
            Some(Ok(kind)) => {
                self.primed = Some(kind);
                Ok((self, true))
            }
            Some(Err(error)) => Err(error),
            None => Ok((self, false)),
        }
    }
}

impl LendingIterator for ReplayCursor {
    type Item<'a> = Result<ReplayRecordRef<'a>>;

    fn next(&mut self) -> Option<Self::Item<'_>> {
        let kind = match self.primed.take() {
            Some(kind) => kind,
            None => match self.core.decode_next_record()? {
                Ok(kind) => kind,
                Err(e) => return Some(Err(e)),
            },
        };
        let first = self.core.decode_out.first().copied()?;
        let key = ThreadKey::from_profile_ids(first.thread_id, first.process_id);
        if let Some(&index) = self.core.thread_states[&key]
            .current_stack
            .iter()
            .find(|&&index| index >= self.core.frame_count)
        {
            return Some(Err(Error::InvalidFrameIndex {
                index,
                count: self.core.frame_count,
            }));
        }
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
    frame_count: u32,
    thread_states: FxHashMap<ThreadKey, ThreadDecoderState>,
    pending_repeat: Option<PendingRepeatState>,
    /// Reusable decode output buffer. Repeat records are filled in bounded
    /// forward-order chunks so both `samples()` and `replay_records()` stay
    /// memory-bounded even when the underlying record is huge.
    decode_out: Vec<DecodedSample>,
    decode_out_pos: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingRepeatState {
    key: ThreadKey,
    thread_id: chronon_unwind::NativeThreadId,
    process_id: super::types::ProfileProcessId,
    remaining: usize,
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
        self.buf
            .try_reserve(read)
            .map_err(|_| Error::ResourceLimit("sample decode buffer"))?;
        self.buf.extend_from_slice(&self.read_buf[..read]);
        Ok(())
    }

    fn refill_for_retry(&mut self, decode_error: Error) -> Result<()> {
        if self.is_eof() {
            return Err(decode_error);
        }
        self.fill()?;
        if self.is_eof() {
            Err(decode_error)
        } else {
            Ok(())
        }
    }
}

impl IteratorCore {
    fn new(
        stream: Box<dyn Read>,
        start_timestamp: u64,
        needs_swap: bool,
        frame_count: u32,
    ) -> Self {
        Self {
            start_timestamp,
            needs_swap,
            stream_buf: StreamBuffer::new(Some(stream), READ_BUFFER_SIZE * 2, READ_BUFFER_SIZE),
            frame_count,
            thread_states: FxHashMap::default(),
            pending_repeat: None,
            decode_out: Vec::with_capacity(1),
            decode_out_pos: 0,
        }
    }

    fn fill_pending_repeat_chunk(&mut self) -> Option<Result<DecodedRecordKind>> {
        let mut pending = self.pending_repeat?;
        let start_timestamp = self.start_timestamp;
        if !self.thread_states.contains_key(&pending.key)
            && self.thread_states.try_reserve(1).is_err()
        {
            return Some(Err(Error::ResourceLimit("thread state table")));
        }
        let state = self.thread_states.entry(pending.key).or_insert_with(|| {
            let mut state = ThreadDecoderState::default();
            state.prev_timestamp = start_timestamp;
            state.current_stack.reserve(64);
            state
        });

        while self.decode_out.len() < MAX_DECODED_REPEAT_CHUNK && pending.remaining > 0 {
            if !self.stream_buf.has_data() {
                if self.stream_buf.is_eof() {
                    return Some(Err(Error::UnexpectedEof));
                }
                if let Err(err) = self.stream_buf.fill() {
                    return Some(Err(err));
                }
                continue;
            }

            let result = {
                let mut cursor = ReadCursor::from_offset(&self.stream_buf.buf, self.stream_buf.pos);
                match varint::decode_u64(&mut cursor) {
                    Ok(delta) => match cursor.read_u8() {
                        Ok(status) => Ok::<_, Error>((
                            cursor.pos(),
                            delta,
                            StatusFlags::from_bits_truncate(status),
                        )),
                        Err(err) => Err(err),
                    },
                    Err(err) => Err(err),
                }
            };

            match result {
                Ok((next_pos, delta, status)) => {
                    let Some(timestamp_us) = state.prev_timestamp.checked_add(delta) else {
                        return Some(Err(Error::IntegerOverflow("sample timestamp")));
                    };
                    if self.decode_out.try_reserve(1).is_err() {
                        return Some(Err(Error::ResourceLimit("decoded sample")));
                    }
                    self.stream_buf.pos = next_pos;
                    state.prev_timestamp = timestamp_us;
                    self.decode_out.push(DecodedSample {
                        thread_id: pending.thread_id,
                        process_id: pending.process_id,
                        timestamp_us,
                        status,
                    });
                    pending.remaining -= 1;
                }
                Err(err) => match self.stream_buf.refill_for_retry(err) {
                    Ok(()) => continue,
                    Err(err) => return Some(Err(err)),
                },
            }
        }

        self.pending_repeat = (pending.remaining > 0).then_some(pending);
        if self.decode_out.is_empty() {
            return None;
        }
        Some(Ok(DecodedRecordKind::Repeat))
    }

    /// Low-level: decode the next encoded record into `decode_out`.
    fn decode_next_record(&mut self) -> Option<Result<DecodedRecordKind>> {
        self.decode_out.clear();
        self.decode_out_pos = 0;

        loop {
            if self.pending_repeat.is_some() {
                return self.fill_pending_repeat_chunk();
            }

            if self.stream_buf.has_data() {
                let prefix = {
                    let mut cursor =
                        ReadCursor::from_offset(&self.stream_buf.buf, self.stream_buf.pos);
                    RecordPrefix::decode(&mut cursor, self.needs_swap)
                };

                let RecordPrefix {
                    thread_id,
                    process_id,
                    encoding,
                } = match prefix {
                    Ok(prefix) => prefix,
                    Err(err) => match self.stream_buf.refill_for_retry(err) {
                        Ok(()) => continue,
                        Err(err) => return Some(Err(err)),
                    },
                };

                if matches!(encoding, StackEncoding::Repeat) {
                    let header_result = {
                        let mut cursor =
                            ReadCursor::from_offset(&self.stream_buf.buf, self.stream_buf.pos);
                        match RecordPrefix::decode(&mut cursor, self.needs_swap) {
                            Ok(_) => match varint::decode_u32(&mut cursor) {
                                Ok(count) => Ok::<_, Error>((cursor.pos(), count as usize)),
                                Err(err) => Err(err),
                            },
                            Err(err) => Err(err),
                        }
                    };

                    match header_result {
                        Ok((next_pos, count)) => {
                            self.stream_buf.pos = next_pos;
                            if count == 0 {
                                continue;
                            }
                            self.pending_repeat = Some(PendingRepeatState {
                                key: ThreadKey::from_profile_ids(thread_id, process_id),
                                thread_id,
                                process_id,
                                remaining: count,
                            });
                            continue;
                        }
                        Err(err) => match self.stream_buf.refill_for_retry(err) {
                            Ok(()) => continue,
                            Err(err) => return Some(Err(err)),
                        },
                    }
                }

                // The decoder saves/restores the cursor on error, so the
                // buffer position is never corrupted by a partial decode.
                let result = {
                    let mut cursor =
                        ReadCursor::from_offset(&self.stream_buf.buf, self.stream_buf.pos);
                    let r = encoding::decode_sample_record_into_keyed(
                        &mut cursor,
                        self.start_timestamp,
                        &mut self.thread_states,
                        self.needs_swap,
                        &mut self.decode_out,
                    );
                    self.stream_buf.pos = cursor.pos();
                    r
                };
                match result {
                    Ok(kind) => {
                        if self.decode_out.is_empty() {
                            continue;
                        }
                        return Some(Ok(kind));
                    }
                    Err(err) => match self.stream_buf.refill_for_retry(err) {
                        Ok(()) => continue,
                        Err(err) => return Some(Err(err)),
                    },
                }
            }

            if self.stream_buf.is_eof() {
                return None;
            }
            if let Err(err) = self.stream_buf.fill() {
                return Some(Err(err));
            }
        }
    }

    /// Low-level: advance to the next decoded sample metadata.
    ///
    /// Frame indices are *not* included — they live in
    /// `thread_states[ThreadKey].current_stack` and
    /// can be borrowed from there without allocation.
    fn next_decoded(&mut self) -> Option<Result<DecodedSample>> {
        if self.decode_out_pos < self.decode_out.len() {
            let decoded = self.decode_out[self.decode_out_pos];
            self.decode_out_pos += 1;
            if self.decode_out_pos == self.decode_out.len() {
                self.decode_out.clear();
                self.decode_out_pos = 0;
            }
            return Some(Ok(decoded));
        }

        let _kind = match self.decode_next_record()? {
            Ok(kind) => kind,
            Err(e) => return Some(Err(e)),
        };
        let first = self.decode_out[self.decode_out_pos];
        let key = ThreadKey::from_profile_ids(first.thread_id, first.process_id);
        if let Some(&index) = self.thread_states[&key]
            .current_stack
            .iter()
            .find(|&&index| index >= self.frame_count)
        {
            self.decode_out.clear();
            self.decode_out_pos = 0;
            return Some(Err(Error::InvalidFrameIndex {
                index,
                count: self.frame_count,
            }));
        }
        self.decode_out_pos += 1;
        if self.decode_out_pos == self.decode_out.len() {
            self.decode_out.clear();
            self.decode_out_pos = 0;
        }
        Some(Ok(first))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collectors::binary_format::encoding::{
        encode_sample, flush_rle, ThreadEncoderState,
    };
    use crate::collectors::binary_format::writer::{ProfileWriter, WriteOptions};
    use crate::collectors::binary_format::StatusFlags;
    use std::io::Cursor;

    fn tid(value: u64) -> chronon_unwind::NativeThreadId {
        chronon_unwind::NativeThreadId::try_from(value).expect("nonzero test thread ID")
    }

    fn pid(value: u32) -> super::super::types::ProfileProcessId {
        super::super::types::ProfileProcessId::from_wire(value).expect("valid test process ID")
    }

    /// Helper to create a profile file for testing and return the reader
    fn create_test_profile(test_name: &str) -> (ProfileReader, std::path::PathBuf) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);

        let mut buf = Cursor::new(Vec::new());
        {
            let mut writer = ProfileWriter::new(&mut buf, WriteOptions::no_compression()).unwrap();
            writer.set_python_version(3, 12, 5);
            writer.set_start_timestamp(1_000_000);
            writer.set_sample_interval(std::num::NonZeroU64::new(1000));

            writer
                .write_sample(
                    tid(123),
                    pid(1),
                    1_001_000,
                    StatusFlags::HAS_GIL,
                    &[("test.py", "main", 10), ("helper.py", "helper", 20)],
                )
                .expect("write profile sample");
            writer
                .write_sample(
                    tid(456),
                    pid(1),
                    1_002_000,
                    StatusFlags::ON_CPU,
                    &[("other.py", "other", 30)],
                )
                .expect("write profile sample");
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
    fn test_complete_cross_endian_profile() {
        let mut buf = Cursor::new(Vec::new());
        {
            let mut writer = ProfileWriter::new(&mut buf, WriteOptions::no_compression()).unwrap();
            writer.set_python_version(3, 15, 2);
            writer.set_start_timestamp(1_000_000);
            writer.set_sample_interval(std::num::NonZeroU64::new(250));
            writer
                .write_sample(
                    tid(0x0102_0304_0506_0708),
                    pid(0x1112_1314),
                    1_000_250,
                    StatusFlags::HAS_GIL | StatusFlags::ON_CPU,
                    &[("worker.py", "run", 42)],
                )
                .unwrap();
            writer.finish().unwrap();
        }

        let mut bytes = buf.into_inner();
        for range in [
            0..4,
            4..8,
            12..20,
            20..28,
            28..32,
            32..36,
            36..44,
            44..52,
            52..56,
            64..72,
            72..76,
        ] {
            bytes[range].reverse();
        }
        let footer = bytes.len() - super::FOOTER_SIZE;
        for range in [
            footer..footer + 4,
            footer + 4..footer + 8,
            footer + 8..footer + 16,
        ] {
            bytes[range].reverse();
        }

        let mut file = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut file, &bytes).unwrap();

        let reader = ProfileReader::open(file.path()).unwrap();
        assert_eq!(reader.python_version(), (3, 15, 2));
        assert_eq!(reader.sample_interval().unwrap().get(), 250);
        assert_eq!(reader.strings(), ["worker.py", "run"]);
        assert_eq!(reader.frames().len(), 1);

        let mut samples = reader.samples().unwrap();
        let sample = samples.next().unwrap().unwrap();
        assert_eq!(sample.thread_id, tid(0x0102_0304_0506_0708));
        assert_eq!(sample.process_id, pid(0x1112_1314));
        assert_eq!(sample.timestamp_us, 1_000_250);
        assert_eq!(sample.status, StatusFlags::HAS_GIL | StatusFlags::ON_CPU);
        assert_eq!(sample.frames, [0]);
        assert!(samples.next().is_none());
    }

    #[test]
    fn nonzero_metadata_offset_with_empty_section_is_rejected() {
        let (reader, path) = create_test_profile("empty_metadata_section");
        let file_size = reader.file_size;
        drop(reader);

        let mut data = std::fs::read(&path).unwrap();
        let footer_start = file_size - FOOTER_SIZE as u64;
        data[56..64].copy_from_slice(&footer_start.to_le_bytes());
        std::fs::write(&path, &data).unwrap();

        assert!(matches!(
            ProfileReader::open(&path),
            Err(Error::InvalidLayout("metadata section is empty"))
        ));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn metadata_offset_past_footer_is_rejected() {
        let (reader, path) = create_test_profile("metadata_past_footer");
        drop(reader);

        let mut data = std::fs::read(&path).unwrap();
        data[56..64].copy_from_slice(&u64::MAX.to_le_bytes());
        std::fs::write(&path, data).unwrap();

        assert!(matches!(
            ProfileReader::open(&path),
            Err(Error::InvalidLayout(
                "metadata offset outside frame/footer bounds"
            ))
        ));
        std::fs::remove_file(&path).ok();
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

        assert!(reader.capture_metadata().is_none());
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
    fn test_reader_resolves_frame() {
        let (reader, path) = create_test_profile("resolve_frame");

        let frame = reader.resolve(0).unwrap();

        assert_eq!(frame.file_name, "test.py");
        assert_eq!(frame.func_name, "main");
        assert_eq!(frame.line, 10);
        assert!(!frame.is_native());
        assert!(matches!(
            reader.resolve(u32::MAX),
            Err(Error::InvalidFrameIndex { .. })
        ));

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
    fn test_reader_compression_type_zstd() {
        use crate::collectors::binary_format::writer::WriteOptions;

        let metadata = crate::collectors::capture::sample_capture_metadata();
        let mut buf = Cursor::new(Vec::new());
        {
            let mut writer = ProfileWriter::new(&mut buf, WriteOptions::zstd()).unwrap();
            writer.set_python_version(3, 12, 0);
            writer.set_start_timestamp(1_000_000);
            writer.set_sample_interval(std::num::NonZeroU64::new(1000));
            writer.set_capture_metadata(metadata.clone());
            writer
                .write_sample(
                    tid(1),
                    pid(1),
                    1_001_000,
                    StatusFlags::empty(),
                    &[("a.py", "f", 1)],
                )
                .expect("write profile sample");
            writer.finish().unwrap();
        }

        let data = buf.into_inner();
        let temp_dir = std::env::temp_dir();
        let temp_path = temp_dir.join("test_compression_type_zstd.bin");
        std::fs::write(&temp_path, &data).unwrap();

        let reader = ProfileReader::open(&temp_path).unwrap();
        assert_eq!(reader.compression_type(), "zstd");
        assert_eq!(reader.capture_metadata(), Some(&metadata));

        std::fs::remove_file(&temp_path).ok();
    }

    #[test]
    fn test_iter_samples() {
        let (reader, path) = create_test_profile("iter_samples");

        let mut cursor = reader.samples().expect("open sample stream");
        let first_sample = cursor.next().unwrap().unwrap();
        assert_eq!(first_sample.thread_id.as_u64(), 123);
        assert_eq!(first_sample.process_id.as_u32(), 1);
        assert_eq!(first_sample.frames.len(), 2);

        let second_sample = cursor.next().unwrap().unwrap();
        assert_eq!(second_sample.thread_id.as_u64(), 456);
        assert_eq!(second_sample.process_id.as_u32(), 1);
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
            writer.set_sample_interval(std::num::NonZeroU64::new(1000));
            writer
                .write_sample(
                    tid(7),
                    pid(1),
                    1_001_000,
                    StatusFlags::HAS_GIL,
                    &[("test.py", "func", 1)],
                )
                .expect("write profile sample");
            writer
                .write_sample(
                    tid(7),
                    pid(1),
                    1_002_000,
                    StatusFlags::HAS_GIL,
                    &[("test.py", "func", 1)],
                )
                .expect("write profile sample");
            writer
                .write_sample(
                    tid(7),
                    pid(1),
                    1_003_000,
                    StatusFlags::ON_CPU,
                    &[("test.py", "func", 1)],
                )
                .expect("write profile sample");
            writer.finish().unwrap();
        }

        let temp_dir = std::env::temp_dir();
        let temp_path = temp_dir.join("test_replay_records_preserve_repeat_boundaries.bin");
        std::fs::write(&temp_path, buf.into_inner()).unwrap();

        let reader = ProfileReader::open(&temp_path).unwrap();
        let (cursor, has_record) = reader
            .replay_records()
            .expect("open replay stream")
            .prime()
            .unwrap();
        assert!(has_record);
        let (mut cursor, has_record) = cursor.prime().unwrap();
        assert!(has_record);
        match cursor.next().unwrap().unwrap() {
            ReplayRecordRef::Sample(_) => {}
            ReplayRecordRef::Repeat(_) => panic!("expected single sample"),
        }
        let (cursor, has_record) = cursor.prime().unwrap();
        assert!(has_record);
        let (mut cursor, has_record) = cursor.prime().unwrap();
        assert!(has_record);
        match cursor.next().unwrap().unwrap() {
            ReplayRecordRef::Repeat(run) => {
                assert_eq!(run.thread_id.as_u64(), 7);
                assert_eq!(run.process_id.as_u32(), 1);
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
        let (cursor, has_record) = cursor.prime().unwrap();
        assert!(!has_record);
        let (_, has_record) = cursor.prime().unwrap();
        assert!(!has_record);

        std::fs::remove_file(&temp_path).ok();
    }

    #[test]
    fn test_replay_cursor_priming_propagates_decode_errors() {
        let mut record = vec![0; 13];
        record[..8].copy_from_slice(&1_u64.to_le_bytes());
        record[8..12].copy_from_slice(&1_u32.to_le_bytes());
        record[12] = u8::MAX;
        let cursor = ReplayCursor {
            core: IteratorCore::new(Box::new(Cursor::new(record)), 0, false, 0),
            primed: None,
        };

        assert!(matches!(
            cursor.prime(),
            Err(Error::InvalidEncoding { byte: u8::MAX })
        ));
    }

    #[test]
    fn sample_cursor_does_not_yield_sample_after_invalid_frame_error() {
        let mut record = Vec::new();
        encode_sample(
            &mut record,
            tid(7),
            pid(1),
            1_000,
            StatusFlags::HAS_GIL,
            &[7],
            &mut ThreadEncoderState::default(),
        )
        .unwrap();
        let mut cursor = SampleCursor {
            core: IteratorCore::new(Box::new(Cursor::new(record)), 0, false, 0),
        };

        assert!(matches!(
            cursor.next(),
            Some(Err(Error::InvalidFrameIndex { index: 7, count: 0 }))
        ));
        assert!(cursor.next().is_none());
    }

    #[test]
    fn test_replay_records_chunk_large_repeat_runs() {
        let mut buf = Vec::new();
        let mut state = ThreadEncoderState::default();

        encode_sample(
            &mut buf,
            tid(7),
            pid(1),
            1_000,
            StatusFlags::HAS_GIL,
            &[42],
            &mut state,
        )
        .unwrap();
        state.pending_rle = vec![(1_000, StatusFlags::HAS_GIL); MAX_REPEAT_RUN_LEN + 3];
        flush_rle(&mut buf, tid(7), pid(1), &mut state).unwrap();

        let mut cursor = ReplayCursor {
            core: IteratorCore::new(Box::new(Cursor::new(buf)), 0, false, u32::MAX),
            primed: None,
        };

        match cursor.next().unwrap().unwrap() {
            ReplayRecordRef::Sample(sample) => {
                assert_eq!(sample.thread_id.as_u64(), 7);
                assert_eq!(sample.frames, &[42]);
            }
            ReplayRecordRef::Repeat(_) => panic!("expected single sample"),
        }

        match cursor.next().unwrap().unwrap() {
            ReplayRecordRef::Repeat(run) => {
                assert_eq!(run.thread_id.as_u64(), 7);
                assert_eq!(run.entries.len(), MAX_REPEAT_RUN_LEN);
            }
            ReplayRecordRef::Sample(_) => panic!("expected repeat chunk"),
        }

        match cursor.next().unwrap().unwrap() {
            ReplayRecordRef::Repeat(run) => {
                assert_eq!(run.thread_id.as_u64(), 7);
                assert_eq!(run.entries.len(), 3);
                assert_eq!(run.entries[0].timestamp_us, 4_098_000);
                assert_eq!(run.entries[2].timestamp_us, 4_100_000);
            }
            ReplayRecordRef::Sample(_) => panic!("expected repeat chunk"),
        }

        assert!(cursor.next().is_none());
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
        let first = reader.samples();

        // THEN
        assert!(matches!(
            first,
            Err(Error::UnsupportedCompression { code: 99 })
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
            writer.set_sample_interval(std::num::NonZeroU64::new(500));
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

        let mut cursor = reader.samples().expect("open sample stream");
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
            w.set_sample_interval(std::num::NonZeroU64::new(1000));

            for i in 0..20u64 {
                let frames: Vec<(&str, &str, i32)> = (0..5)
                    .map(|j| ("file.py", "func", (i * 5 + j) as i32))
                    .collect();
                w.write_sample(tid(1), pid(1), i * 1000, StatusFlags::HAS_GIL, &frames)
                    .expect("write profile sample");
            }
            for i in 20..30u64 {
                w.write_sample(
                    tid(1),
                    pid(1),
                    i * 1000,
                    StatusFlags::ON_CPU,
                    &[("file.py", "func", 999)],
                )
                .expect("write profile sample");
            }
            w.finish().unwrap();
        }

        let file_data = file_buf.into_inner();

        let temp_dir = std::env::temp_dir();
        let ref_path = temp_dir.join(format!("test_boundary_ref_{}.bin", std::process::id()));
        std::fs::write(&ref_path, &file_data).unwrap();
        let ref_reader = ProfileReader::open(&ref_path).unwrap();
        let mut ref_cursor = ref_reader.samples().expect("open sample stream");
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
                frame_count: u32::MAX,
                thread_states: FxHashMap::default(),
                pending_repeat: None,
                decode_out: Vec::new(),
                decode_out_pos: 0,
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
