//! Binary profile reader.
//!
//! Loads tables from a finalized file and lends samples from one block at a time.

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use super::columnar::{BlockDecoder, DecodedRecordKind};
use super::error::{Error, Result};
use super::header::{Footer, Header, COMPRESSION_NONE, COMPRESSION_ZSTD, FOOTER_SIZE, HEADER_SIZE};
use super::metadata;
use super::tables;
use super::types::{ProfileFrame, ReplayRecordRef, ResolvedFrame, SampleRef};
use crate::collectors::capture::CaptureMetadata;

/// Buffer size for reading (512 KiB).
const READ_BUFFER_SIZE: usize = 512 * 1024;
/// Binary profile reader.
pub struct ProfileReader {
    /// Profile file path, used to lazily stream sample data.
    path: PathBuf,
    /// File header.
    header: Header,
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
        // footer. A zero offset means no section, so the frame table runs all
        // the way to the footer.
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
        let compressed_tables = header.compression == COMPRESSION_ZSTD;
        reader.seek(SeekFrom::Start(header.string_table_offset))?;
        let mut string_reader = reader.by_ref().take(string_table_size);
        let strings = tables::read_table_section(
            &mut string_reader,
            compressed_tables,
            needs_swap,
            |reader| tables::read_string_table_from_bounded_reader(reader, footer.string_count),
        )?;

        reader.seek(SeekFrom::Start(header.frame_table_offset))?;
        let mut frame_reader = reader.by_ref().take(frame_table_size);
        let frames = tables::read_table_section(
            &mut frame_reader,
            compressed_tables,
            needs_swap,
            |reader| tables::read_frame_table_from_bounded_reader(reader, footer.frame_count),
        )?;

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

    /// Iterate over all samples from the finalized file.
    ///
    /// Returns a [`SampleCursor`] that yields [`SampleRef`] values whose
    /// frame slices borrow from reusable decoder buffers. Blocks, growing
    /// stacks, and cache entries can allocate; yielding a view does not.
    /// Call [`SampleRef::to_owned`] when the data must
    /// outlive the next [`SampleCursor::next_sample`] call.
    ///
    /// # Usage
    ///
    /// ```ignore
    /// let mut cursor = reader.samples()?;
    /// while let Some(sample) = cursor.next_sample() {
    ///     let sample = sample?;
    ///     // sample.frames borrows the decoder's stack.
    /// }
    /// ```
    pub fn samples(&self) -> Result<SampleCursor> {
        Ok(SampleCursor {
            core: self.new_core()?,
        })
    }

    /// Iterate over replay records with bounded batches for repeated stacks.
    pub fn replay_records(&self) -> Result<ReplayCursor> {
        Ok(ReplayCursor {
            core: self.new_core()?,
            primed: None,
        })
    }

    fn new_core(&self) -> Result<BlockDecoder> {
        let frame_count = u32::try_from(self.frames.len())
            .map_err(|_| Error::IntegerOverflow("frame table length"))?;
        BlockDecoder::new(
            self.open_sample_stream()?,
            self.header.sample_count,
            frame_count,
            self.header.compression == COMPRESSION_ZSTD,
        )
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
            COMPRESSION_NONE | COMPRESSION_ZSTD => Ok(Box::new(sample_stream)),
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
/// Yields frame indices borrowed from reusable decoder state via [`SampleRef`].
pub struct SampleCursor {
    core: BlockDecoder,
}

impl SampleCursor {
    /// Decode the next logical sample.
    ///
    /// The returned frame slice expires at the next call. Discard the cursor
    /// after an error because decoding can consume input before detecting
    /// corruption.
    #[inline]
    pub fn next_sample(&mut self) -> Option<Result<SampleRef<'_>>> {
        self.core.next_sample()
    }
}

/// Lending cursor over replay records.
pub struct ReplayCursor {
    core: BlockDecoder,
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
        Some(Ok(self.core.record(kind)))
    }
}

#[cfg(test)]
#[path = "reader_tests.rs"]
mod tests;
