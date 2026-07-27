//! Binary wire codec for the capture-metadata section.
//!
//! The [`CaptureMetadata`] data model itself is format-agnostic and lives in
//! [`collectors::capture`](crate::collectors::capture); this module only
//! serializes it into, and parses it out of, the binary profile's optional
//! metadata section.
//!
//! The section is optional and lives between the frame table and the footer;
//! the header's `metadata_offset` points at it (0 = absent). It is
//! self-contained: strings are length-prefixed UTF-8 encoded inline (not
//! referencing the sample string table), so metadata can be parsed without
//! decoding samples.
//!
//! # Wire layout
//!
//! ```text
//! u8     section_version (= 1)
//! optstr profiler_version
//! varint process_count ; process_count × {
//!     varint pid ; optstr host ; optstr user ; optstr command_line ; optstr name ;
//!     varint label_count ; label_count × { lpstr key ; lpstr value }
//! }
//!
//! lpstr  := varint byte_len ; byte_len × u8   (UTF-8)
//! optstr := u8 present (0|1) ; if 1 { lpstr }
//! ```

use std::io::{Read, Take};

use crate::collectors::capture::{CaptureMetadata, ProcessCaptureInfo};

use super::error::{Error, Result};
use super::tables::{decode_u32_from_reader, read_exact_or_eof, read_string_from_reader};
use super::varint;

/// Current metadata section format version, stored as the first section byte.
///
/// Distinct from the file [`VERSION`](super::header::VERSION); this lets the
/// section evolve independently within a single file version.
pub const SECTION_VERSION: u8 = 1;

/// Smallest per-entry byte cost, used to bound counts before allocating.
///
/// A label costs at least two length-prefixed strings (2 bytes minimum), and a
/// process costs at least its pid varint plus five presence/count bytes.
const MIN_LABEL_BYTES: u64 = 2;
const MIN_PROCESS_BYTES: u64 = 6;

fn write_lpstr(buf: &mut Vec<u8>, value: &str) -> Result<()> {
    let len = u32::try_from(value.len()).map_err(|_| Error::IntegerOverflow("metadata string"))?;
    varint::write_u32(buf, len);
    buf.extend_from_slice(value.as_bytes());
    Ok(())
}

fn write_optstr(buf: &mut Vec<u8>, value: Option<&str>) -> Result<()> {
    match value {
        Some(value) => {
            buf.push(1);
            write_length_prefixed_string(value, buf)
        }
        None => {
            buf.push(0);
            Ok(())
        }
    }
}

fn write_labels(buf: &mut Vec<u8>, labels: &[(String, String)]) -> Result<()> {
    let count =
        u32::try_from(labels.len()).map_err(|_| Error::IntegerOverflow("metadata label count"))?;
    varint::write_u32(buf, count);
    for (key, value) in labels {
        write_length_prefixed_string(key, buf)?;
        write_length_prefixed_string(value, buf)?;
    }
    Ok(())
}

/// Serialize capture metadata into `buf`, returning the number of bytes written.
///
/// # Errors
/// Returns an error if a string length overflows the on-disk representation.
pub fn write_capture_metadata(metadata: &CaptureMetadata, buf: &mut Vec<u8>) -> Result<usize> {
    let start = buf.len();

    buf.push(SECTION_VERSION);
    write_optstr(buf, metadata.profiler_version.as_deref())?;

    let process_count = u32::try_from(metadata.processes.len())
        .map_err(|_| Error::IntegerOverflow("metadata process count"))?;
    varint::write_u32(buf, process_count);
    for process in &metadata.processes {
        varint::write_u32(buf, process.pid);
        write_optstr(buf, process.host.as_deref())?;
        write_optstr(buf, process.user.as_deref())?;
        write_optstr(buf, process.command_line.as_deref())?;
        write_optstr(buf, process.name.as_deref())?;
        write_labels(buf, &process.labels)?;
    }

    Ok(buf.len() - start)
}

fn read_lpstr<R: Read>(reader: &mut Take<R>) -> Result<String> {
    let len = decode_u32_from_reader(reader)?;
    if u64::from(len) > reader.limit() {
        return Err(Error::UnexpectedEof);
    }
    read_string_from_reader(reader, len)
}

fn read_optstr<R: Read>(reader: &mut Take<R>) -> Result<Option<String>> {
    let mut present = [0u8; 1];
    read_exact_or_eof(reader, &mut present)?;
    match present[0] {
        0 => Ok(None),
        1 => Ok(Some(read_lpstr(reader)?)),
        byte => Err(Error::InvalidEncoding { byte }),
    }
}

fn read_labels<R: Read>(reader: &mut Take<R>) -> Result<Vec<(String, String)>> {
    let count = decode_u32_from_reader(reader)?;
    if u64::from(count) > reader.limit() / MIN_LABEL_BYTES {
        return Err(Error::InvalidLayout(
            "metadata label count exceeds section size",
        ));
    }
    let mut labels = Vec::new();
    labels
        .try_reserve_exact(count as usize)
        .map_err(|_| Error::ResourceLimit("metadata labels"))?;
    for _ in 0..count {
        let key = read_lpstr(reader)?;
        let value = read_lpstr(reader)?;
        labels.push((key, value));
    }
    Ok(labels)
}

/// Parse capture metadata from the section, bounded by the reader's `Take` limit.
///
/// # Errors
/// Returns an error if the section version is unsupported, a count exceeds the
/// section bounds, a string is not valid UTF-8, or the data is truncated.
pub fn read_capture_metadata<R: Read>(reader: &mut Take<R>) -> Result<CaptureMetadata> {
    let mut section_version = [0u8; 1];
    read_exact_or_eof(reader, &mut section_version)?;
    if section_version[0] != SECTION_VERSION {
        return Err(Error::InvalidLayout("unsupported metadata section version"));
    }

    let profiler_version = read_optstr(reader)?;

    let process_count = decode_u32_from_reader(reader)?;
    if u64::from(process_count) > reader.limit() / MIN_PROCESS_BYTES {
        return Err(Error::InvalidLayout(
            "metadata process count exceeds section size",
        ));
    }
    let mut processes = Vec::new();
    processes
        .try_reserve_exact(process_count as usize)
        .map_err(|_| Error::ResourceLimit("metadata processes"))?;
    for _ in 0..process_count {
        let pid = decode_u32_from_reader(reader)?;
        let host = read_optstr(reader)?;
        let user = read_optstr(reader)?;
        let command_line = read_optstr(reader)?;
        let name = read_optstr(reader)?;
        let labels = read_labels(reader)?;
        processes.push(ProcessCaptureInfo {
            pid,
            host,
            user,
            command_line,
            name,
            labels,
        });
    }

    Ok(CaptureMetadata {
        profiler_version,
        processes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Decode a full in-memory section, bounding the reader by its length the
    /// same way `ProfileReader::open` bounds it by the on-disk section size.
    fn decode(buf: &[u8]) -> Result<CaptureMetadata> {
        read_capture_metadata(&mut buf.take(buf.len() as u64))
    }

    fn sample_metadata() -> CaptureMetadata {
        let mut metadata = crate::collectors::capture::sample_capture_metadata();
        let process = &mut metadata.processes[0];
        process.host = Some("хост".to_string());
        process.user = Some("用户".to_string());
        process.command_line = Some("python3 café.py".to_string());
        process.name = Some("café".to_string());
        process.labels.insert("実験".to_string(), "🦀".to_string());
        metadata.processes.push(ProcessCaptureInfo {
            pid: 43,
            ..ProcessCaptureInfo::default()
        });
        metadata
    }

    #[test]
    fn roundtrip_full() {
        let metadata = sample_metadata();
        let mut buf = Vec::new();
        let written = write_capture_metadata(&metadata, &mut buf).unwrap();
        assert_eq!(written, buf.len());

        let decoded = decode(&buf).unwrap();
        assert_eq!(decoded, metadata);
    }

    #[test]
    fn optstr_distinguishes_none_from_empty() {
        let none = CaptureMetadata {
            processes: vec![ProcessCaptureInfo {
                pid: 1,
                ..ProcessCaptureInfo::default()
            }],
            ..CaptureMetadata::default()
        };
        let empty = CaptureMetadata {
            processes: vec![ProcessCaptureInfo {
                pid: 1,
                host: Some(String::new()),
                ..ProcessCaptureInfo::default()
            }],
            ..CaptureMetadata::default()
        };

        let mut none_buf = Vec::new();
        write_capture_metadata(&none, &mut none_buf).unwrap();
        let mut empty_buf = Vec::new();
        write_capture_metadata(&empty, &mut empty_buf).unwrap();

        assert_eq!(decode(&none_buf).unwrap(), none);
        assert_eq!(decode(&empty_buf).unwrap(), empty);
    }

    #[test]
    fn rejects_unsupported_section_version() {
        let mut buf = Vec::new();
        write_capture_metadata(&sample_metadata(), &mut buf).unwrap();
        buf[0] = SECTION_VERSION + 1;

        assert!(matches!(
            decode(&buf),
            Err(Error::InvalidLayout("unsupported metadata section version"))
        ));
    }

    #[test]
    fn rejects_truncated_section() {
        let mut buf = Vec::new();
        write_capture_metadata(&sample_metadata(), &mut buf).unwrap();
        buf.truncate(buf.len() - 1);

        assert!(decode(&buf).is_err());
    }

    #[test]
    fn rejects_oversized_process_count_before_allocation() {
        // section_version + profiler_version(None) + huge process_count.
        let mut buf = vec![SECTION_VERSION, 0];
        varint::write_u32(&mut buf, u32::MAX);

        assert!(matches!(
            decode(&buf),
            Err(Error::InvalidLayout(
                "metadata process count exceeds section size"
            ))
        ));
    }

    #[test]
    fn rejects_oversized_label_count_before_allocation() {
        // section_version + profiler_version(None) + process_count(1) + one
        // process (pid + four absent optstrs) + a huge per-process label count.
        let mut buf = vec![SECTION_VERSION, 0];
        varint::write_u32(&mut buf, 1); // process_count
        varint::write_u32(&mut buf, 7); // pid
        buf.extend_from_slice(&[0, 0, 0, 0]); // host/user/command_line/name absent
        varint::write_u32(&mut buf, u32::MAX); // label_count

        assert!(matches!(
            decode(&buf),
            Err(Error::InvalidLayout(
                "metadata label count exceeds section size"
            ))
        ));
    }
}
