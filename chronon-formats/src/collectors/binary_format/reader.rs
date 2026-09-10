//! Binary profile reader.
//!
//! High-performance reader for the binary profile format with support for
//! zstd decompression and streaming sample iteration.

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use chronon_process::ThreadStatus;
use rustc_hash::FxHashMap;

use super::super::thread_key::ThreadKey;
use super::encoding::{
    self, DecodedRecordKind, DecodedSample, RecordPrefix, ThreadDecoderState, MAX_REPEAT_RUN_LEN,
};
use super::error::{Error, Result};
use super::header::{Footer, Header, COMPRESSION_NONE, COMPRESSION_ZSTD, FOOTER_SIZE, HEADER_SIZE};
use super::metadata;
use super::tables;
use super::types::{
    ProfileFrame, RepeatRunRef, ReplayRecordRef, ResolvedFrame, SampleRef, StackEncoding,
};
use super::varint::{self, ReadCursor};
use crate::collectors::capture::CaptureMetadata;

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

    /// Get capture metadata when present.
    #[inline]
    #[must_use]
    pub fn capture_metadata(&self) -> Option<&CaptureMetadata> {
        self.metadata.as_ref()
    }

    /// Resolve a string index to its value.
    #[inline]
    #[must_use]
    fn get_string(&self, idx: u32) -> Option<&str> {
        self.strings.get(idx as usize).map(String::as_str)
    }

    /// Resolve a frame index against the frame and string tables without allocating.
    ///
    /// Returns an error when the frame or its string-table references are invalid.
    #[inline]
    pub fn resolve(&self, frame_idx: u32) -> Result<ResolvedFrame<'_>> {
        let frame = self
            .frames
            .get(frame_idx as usize)
            .ok_or(Error::InvalidFrameIndex {
                index: frame_idx,
                count: u32::try_from(self.frames.len())
                    .map_err(|_| Error::IntegerOverflow("frame table length"))?,
            })?;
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
    /// frame slices borrow from internal decoder state, with zero per-sample
    /// heap allocation. Call [`SampleRef::to_owned`] when the data must
    /// outlive the next [`SampleCursor::next_sample`] call.
    ///
    /// # Usage
    ///
    /// ```ignore
    /// let mut cursor = reader.samples()?;
    /// while let Some(Ok(sample)) = cursor.next_sample() {
    ///     // sample.frames is &[u32], with zero allocation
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
    fn compression_type(&self) -> &'static str {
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
        let file = File::open(&self.path)?;
        let mut reader = BufReader::with_capacity(READ_BUFFER_SIZE, file);
        reader.seek(SeekFrom::Start(HEADER_SIZE as u64))?;
        let sample_stream = reader.take(self.sample_data_size);

        match self.header.compression {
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
pub struct ReaderStats {
    /// Complete file size in bytes.
    pub file_size: u64,
    /// Logical sample count declared by the header.
    pub sample_count: u32,
    /// Distinct process and thread pairs declared by the header.
    pub thread_count: u32,
    /// Decoded string-table entry count.
    pub string_count: u32,
    /// Decoded frame-table entry count.
    pub frame_count: u32,
    /// Encoded sample-section size in file bytes.
    pub sample_data_size: usize,
    /// `"none"`, `"zstd"`, or `"unknown"` for an unrecognized header code.
    pub compression: &'static str,
}

/// Lending cursor over samples.
///
/// Avoids per-sample heap allocation: frame indices are borrowed from
/// internal decoder state via [`SampleRef`].
pub struct SampleCursor {
    core: IteratorCore,
}

impl SampleCursor {
    /// Decode the next logical sample.
    ///
    /// The returned frame slice expires at the next call. Discard the cursor
    /// after an error because decoding can consume part of a large repeat
    /// record before detecting invalid input.
    pub fn next_sample(&mut self) -> Option<Result<SampleRef<'_>>> {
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
    /// [`Self::next_record`]. Consuming `self` ensures a decode failure also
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

    /// Decode the next single sample or bounded repeated-stack chunk.
    ///
    /// Returned slices expire at the next call. Discard the cursor after an
    /// error.
    pub fn next_record(&mut self) -> Option<Result<ReplayRecordRef<'_>>> {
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
///
/// The undecoded buffer can grow beyond one read chunk until a complete
/// non-repeat record is available.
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
    /// Repeat records are returned in forward-order chunks of at most 4,096.
    /// Reusable decode output buffer. Repeat records are filled in bounded
    /// forward-order chunks so both `samples()` and `replay_records()` stay
    /// memory-bounded even when the underlying record is huge.
    decode_out: Vec<DecodedSample>,
    decode_out_pos: usize,
}

#[derive(Clone, Copy)]
struct PendingRepeatState {
    key: ThreadKey,
    thread_id: chronon_process::NativeThreadId,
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

    /// Expand the next bounded part of a repeat record into prepared samples.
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

        while self.decode_out.len() < MAX_REPEAT_RUN_LEN && pending.remaining > 0 {
            if !self.stream_buf.has_data() {
                if self.stream_buf.is_eof() {
                    return Some(Err(Error::UnexpectedEof));
                }
                if let Err(err) = self.stream_buf.fill() {
                    return Some(Err(err));
                }
                continue;
            }

            // Decode through a temporary cursor. Commit the buffer position
            // and timestamp only after the complete repeat entry is available.
            let result = {
                let mut cursor = ReadCursor::from_offset(&self.stream_buf.buf, self.stream_buf.pos);
                match varint::decode_u64(&mut cursor) {
                    Ok(delta) => match cursor.read_u8() {
                        Ok(status) => Ok::<_, Error>((
                            cursor.pos(),
                            delta,
                            ThreadStatus::from_bits_truncate(u32::from(status)),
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

    /// Advance to the next decoded sample metadata.
    ///
    /// Frame indices are not included. They live in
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
#[path = "reader_tests.rs"]
mod tests;
