//! Binary profile reader.
//!
//! High-performance reader for the binary profile format with support for
//! zstd decompression and streaming sample iteration.

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use rustc_hash::FxHashMap;

use super::encoding::{self, DecodedSample, ThreadDecoderState};
use super::error::{Error, Result};
use super::header::{Footer, Header, COMPRESSION_ZSTD, FOOTER_SIZE, HEADER_SIZE};
use super::tables;
use super::types::{Profile, ProfileFrame, ProfileSample};

/// Buffer size for reading (512KB, same as C implementation).
const READ_BUFFER_SIZE: usize = 512 * 1024;

/// Binary profile reader.
pub struct ProfileReader {
    /// File header.
    header: Header,
    /// File footer.
    footer: Footer,
    /// Whether byte swapping is needed (cross-endian file).
    needs_swap: bool,
    /// String table (loaded on demand).
    strings: Vec<String>,
    /// Frame table (loaded on demand).
    frames: Vec<ProfileFrame>,
    /// Decompressed or raw sample data.
    sample_data: Vec<u8>,
    /// Start timestamp from header.
    start_timestamp: u64,
}

impl ProfileReader {
    /// Open a profile file for reading.
    ///
    /// # Errors
    /// Returns an error if the file cannot be opened, the header/footer is invalid,
    /// or the file size doesn't match.
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self> {
        let file = File::open(path.as_ref())?;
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

        // 64-bit platform: u64 fits in usize
        let header_size_u64 = HEADER_SIZE as u64;
        reader.seek(SeekFrom::Start(header_size_u64))?;
        // 64-bit platform: u64 fits in usize
        let sample_data_size = header.string_table_offset as usize - HEADER_SIZE;
        let mut sample_data_raw = vec![0u8; sample_data_size];
        reader.read_exact(&mut sample_data_raw)?;

        let sample_data = if header.compression == COMPRESSION_ZSTD {
            #[cfg(feature = "compression")]
            {
                decompress_zstd(&sample_data_raw)?
            }
            #[cfg(not(feature = "compression"))]
            {
                return Err(Error::CompressionNotAvailable);
            }
        } else {
            sample_data_raw
        };

        reader.seek(SeekFrom::Start(header.string_table_offset))?;
        // 64-bit platform: u64 fits in usize
        let string_table_size =
            header.frame_table_offset as usize - header.string_table_offset as usize;
        let mut string_data = vec![0u8; string_table_size];
        reader.read_exact(&mut string_data)?;
        let strings = tables::read_string_table(&string_data, footer.string_count)?;

        reader.seek(SeekFrom::Start(header.frame_table_offset))?;
        // 64-bit platform: u64 fits in usize
        let frame_table_size =
            (file_size as usize) - FOOTER_SIZE - header.frame_table_offset as usize;
        let mut frame_data = vec![0u8; frame_table_size];
        reader.read_exact(&mut frame_data)?;
        let frames = tables::read_frame_table(&frame_data, footer.frame_count)?;

        Ok(Self {
            header,
            footer,
            needs_swap,
            strings,
            frames,
            sample_data,
            start_timestamp: header.start_timestamp_us,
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
    pub fn get_string(&self, idx: u32) -> Option<&str> {
        self.strings
            .get(idx as usize)
            .map(std::string::String::as_str)
    }

    /// Resolve a frame index to its components.
    #[inline]
    #[must_use]
    pub fn get_frame(&self, idx: u32) -> Option<&ProfileFrame> {
        self.frames.get(idx as usize)
    }

    /// Iterate over all samples (streaming).
    #[must_use]
    pub fn iter_samples(&self) -> SampleIterator<'_> {
        SampleIterator {
            reader: self,
            pos: 0,
            thread_states: FxHashMap::default(),
            pending_samples: Vec::new(),
        }
    }

    /// Read all samples into a Profile struct.
    ///
    /// # Errors
    ///
    /// Returns an error if reading or decoding samples fails.
    pub fn read_profile(&self) -> Result<Profile> {
        let samples: Result<Vec<_>> = self.iter_samples().collect();

        Ok(Profile {
            python_version: self.python_version(),
            start_timestamp_us: self.start_timestamp(),
            sample_interval_us: self.sample_interval(),
            strings: self.strings.clone(),
            frames: self.frames.clone(),
            samples: samples?,
        })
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
            file_size: self.footer.total_file_size,
            sample_count: self.header.sample_count,
            thread_count: self.header.thread_count,
            string_count: self.footer.string_count,
            frame_count: self.footer.frame_count,
            sample_data_size: self.sample_data.len(),
            compression: self.compression_type(),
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

/// Iterator over samples in a profile.
pub struct SampleIterator<'a> {
    reader: &'a ProfileReader,
    pos: usize,
    thread_states: FxHashMap<(u64, u32), ThreadDecoderState>,
    /// Buffer for decoded samples (REPEAT encoding produces multiple).
    pending_samples: Vec<DecodedSample>,
}

impl Iterator for SampleIterator<'_> {
    type Item = Result<ProfileSample>;

    fn next(&mut self) -> Option<Self::Item> {
        // Return pending samples first (from RLE decoding)
        if let Some(decoded) = self.pending_samples.pop() {
            return Some(Ok(convert_decoded_sample(decoded)));
        }

        if self.pos >= self.reader.sample_data.len() {
            return None;
        }

        match encoding::decode_sample(
            &self.reader.sample_data,
            &mut self.pos,
            self.reader.start_timestamp,
            &mut self.thread_states,
            self.reader.needs_swap,
        ) {
            Ok(mut samples) => {
                if samples.is_empty() {
                    self.next()
                } else {
                    // Return first, buffer the rest (in reverse for pop())
                    let first = samples.remove(0);
                    samples.reverse();
                    self.pending_samples = samples;
                    Some(Ok(convert_decoded_sample(first)))
                }
            }
            Err(e) => Some(Err(e)),
        }
    }
}

/// Convert internal `DecodedSample` to public `ProfileSample`.
#[inline]
fn convert_decoded_sample(decoded: DecodedSample) -> ProfileSample {
    ProfileSample {
        thread_id: decoded.thread_id,
        interpreter_id: decoded.interpreter_id,
        timestamp_us: decoded.timestamp_us,
        status: decoded.status,
        frames: decoded.frames,
    }
}

/// Decompress zstd-compressed data.
#[cfg(feature = "compression")]
fn decompress_zstd(compressed: &[u8]) -> Result<Vec<u8>> {
    use std::io::Read;

    let mut decoder =
        zstd::Decoder::new(compressed).map_err(|e| Error::Decompression(e.to_string()))?;

    let mut decompressed = Vec::new();
    decoder
        .read_to_end(&mut decompressed)
        .map_err(|e| Error::Decompression(e.to_string()))?;

    Ok(decompressed)
}

/// Convenience function to read a profile file.
///
/// # Errors
///
/// Returns an error if the file cannot be opened or the profile is invalid.
pub fn read_profile<P: AsRef<Path>>(path: P) -> Result<Profile> {
    ProfileReader::open(path)?.read_profile()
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

        let samples: Vec<_> = reader.iter_samples().collect();
        assert_eq!(samples.len(), 2);

        let first_sample = samples[0].as_ref().unwrap();
        assert_eq!(first_sample.thread_id, 123);
        assert_eq!(first_sample.interpreter_id, 0);
        assert_eq!(first_sample.frames.len(), 2);

        let second_sample = samples[1].as_ref().unwrap();
        assert_eq!(second_sample.thread_id, 456);
        assert_eq!(second_sample.interpreter_id, 1);
        assert_eq!(second_sample.frames.len(), 1);

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn test_read_profile() {
        let (reader, path) = create_test_profile("read_profile");

        let profile = reader.read_profile().unwrap();
        assert_eq!(profile.python_version, (3, 12, 5));
        assert_eq!(profile.start_timestamp_us, 1_000_000);
        assert_eq!(profile.sample_interval_us, 1000);
        assert_eq!(profile.samples.len(), 2);
        assert_eq!(profile.strings.len(), 6);
        assert_eq!(profile.frames.len(), 3);

        std::fs::remove_file(&path).ok();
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

        let samples: Vec<_> = reader.iter_samples().collect();
        assert!(samples.is_empty());

        std::fs::remove_file(&temp_path).ok();
    }

    #[test]
    fn test_read_profile_convenience_function() {
        let (_, path) = create_test_profile("convenience_function");

        let profile = read_profile(&path).unwrap();
        assert_eq!(profile.samples.len(), 2);
        assert_eq!(profile.python_version, (3, 12, 5));

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn test_read_profile_convenience_function_error() {
        let result = read_profile("/nonexistent/file.bin");
        assert!(result.is_err());
    }
}
