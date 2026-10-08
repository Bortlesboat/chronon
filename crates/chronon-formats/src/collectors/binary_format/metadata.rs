//! Binary codec for the optional capture-metadata section.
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
//! optional "THRN" ; varint process_count ; process_count × {
//!     varint thread_count ; thread_count × { u64 tid ; lpstr name }
//! }
//!
//! lpstr  := varint byte_len ; byte_len × u8   (UTF-8)
//! optstr := u8 present (0|1) ; if 1 { lpstr }
//! ```
//!
//! Optional strings preserve the difference between `None` and an empty
//! string. Process order is preserved. Labels are written in `BTreeMap` order;
//! duplicate decoded keys keep the last value. The decoder is bounded by its
//! `Take` limit and ignores unused bytes at the end of that section.

use std::collections::BTreeMap;
use std::io::{Read, Take};

use crate::collectors::capture::{CaptureMetadata, ProcessCaptureInfo};

use super::error::{Error, Result};
use super::tables::{read_string, read_u8, write_length_prefixed_string};
use super::varint;

/// Current metadata section format version.
const SECTION_VERSION: u8 = 1;

// Older readers ignore the section's unused tail, so names can be appended
// without changing the sample stream or invalidating version-4 profiles.
const THREAD_NAMES_TAG: &[u8; 4] = b"THRN";

// Bounds counts before allocation using the smallest valid encoded entries.
const MIN_LABEL_BYTES: u64 = 2;
const MIN_PROCESS_BYTES: u64 = 6;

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

fn write_labels(buf: &mut Vec<u8>, labels: &BTreeMap<String, String>) -> Result<()> {
    let count =
        u32::try_from(labels.len()).map_err(|_| Error::IntegerOverflow("metadata label count"))?;
    varint::write_u32(buf, count);
    for (key, value) in labels {
        write_length_prefixed_string(key, buf)?;
        write_length_prefixed_string(value, buf)?;
    }
    Ok(())
}

fn write_thread_names(
    buf: &mut Vec<u8>,
    processes: &[ProcessCaptureInfo],
    process_count: u32,
) -> Result<()> {
    if processes
        .iter()
        .all(|process| process.thread_names.is_empty())
    {
        return Ok(());
    }
    buf.extend_from_slice(THREAD_NAMES_TAG);
    varint::write_u32(buf, process_count);
    for process in processes {
        let count = u32::try_from(process.thread_names.len())
            .map_err(|_| Error::IntegerOverflow("metadata thread count"))?;
        varint::write_u32(buf, count);
        for (tid, name) in &process.thread_names {
            buf.extend_from_slice(&tid.to_le_bytes());
            write_length_prefixed_string(name, buf)?;
        }
    }
    Ok(())
}

/// Serialize capture metadata into `buf`, returning the number of bytes written.
///
/// # Errors
/// Returns an error if a string length overflows the on-disk representation.
pub(super) fn write_capture_metadata(
    metadata: &CaptureMetadata,
    buf: &mut Vec<u8>,
) -> Result<usize> {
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

    write_thread_names(buf, &metadata.processes, process_count)?;
    Ok(buf.len() - start)
}

fn read_optstr<R: Read>(reader: &mut Take<R>) -> Result<Option<String>> {
    match read_u8(reader)? {
        0 => Ok(None),
        1 => Ok(Some(read_string(reader)?)),
        byte => Err(Error::InvalidEncoding { byte }),
    }
}

fn read_labels<R: Read>(reader: &mut Take<R>) -> Result<BTreeMap<String, String>> {
    let count = varint::decode_u32_reader(reader)?;
    if u64::from(count) > reader.limit() / MIN_LABEL_BYTES {
        return Err(Error::InvalidLayout(
            "metadata label count exceeds section size",
        ));
    }
    let mut labels = BTreeMap::new();
    for _ in 0..count {
        let key = read_string(reader)?;
        let value = read_string(reader)?;
        labels.insert(key, value);
    }
    Ok(labels)
}

fn read_thread_names<R: Read>(
    reader: &mut Take<R>,
    processes: &mut [ProcessCaptureInfo],
) -> Result<()> {
    if reader.limit() < THREAD_NAMES_TAG.len() as u64 {
        return Ok(());
    }
    let mut tag = [0; 4];
    match reader.read_exact(&mut tag) {
        Ok(()) if &tag == THREAD_NAMES_TAG => {}
        Ok(()) => return Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
        Err(error) => return Err(error.into()),
    }
    let count = varint::decode_u32_reader(reader)?;
    if count as usize != processes.len() {
        return Err(Error::InvalidLayout("thread names process count mismatch"));
    }
    for process in processes {
        let count = varint::decode_u32_reader(reader)?;
        // Each entry needs an eight-byte TID and at least a string length.
        if u64::from(count) > reader.limit() / 9 {
            return Err(Error::InvalidLayout(
                "metadata thread count exceeds section size",
            ));
        }
        for _ in 0..count {
            let mut tid = [0; 8];
            reader.read_exact(&mut tid)?;
            let tid = u64::from_le_bytes(tid);
            if tid == 0 {
                return Err(Error::InvalidThreadId { value: tid });
            }
            let name = read_string(reader)?;
            process.thread_names.insert(tid, name);
        }
    }
    Ok(())
}

/// Parse capture metadata from the section, bounded by the reader's `Take` limit.
///
/// # Errors
/// Returns an error if the section version is unsupported, a count exceeds the
/// section bounds, a string is not valid UTF-8, or the data is truncated.
pub(super) fn read_capture_metadata<R: Read>(reader: &mut Take<R>) -> Result<CaptureMetadata> {
    if read_u8(reader)? != SECTION_VERSION {
        return Err(Error::InvalidLayout("unsupported metadata section version"));
    }

    let profiler_version = read_optstr(reader)?;

    let process_count = varint::decode_u32_reader(reader)?;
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
        let pid = varint::decode_u32_reader(reader)?;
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
            thread_names: BTreeMap::new(),
        });
    }

    read_thread_names(reader, &mut processes)?;
    Ok(CaptureMetadata {
        profiler_version,
        processes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(buf: &[u8]) -> Result<CaptureMetadata> {
        read_capture_metadata(&mut buf.take(buf.len() as u64))
    }

    #[test]
    fn thread_names_roundtrip_and_legacy_metadata_remains_readable() {
        let legacy = sample_metadata();
        let mut buf = Vec::new();
        write_capture_metadata(&legacy, &mut buf).unwrap();
        let legacy_len = buf.len();
        assert_eq!(decode(&buf).unwrap(), legacy);

        let mut named = legacy.clone();
        named.set_thread_name(42, 123, "pt_data_pin");
        named.set_thread_name(43, 123, "pin\"worker\n");
        buf.clear();
        write_capture_metadata(&named, &mut buf).unwrap();
        assert_eq!(&buf[legacy_len..legacy_len + 4], THREAD_NAMES_TAG);
        assert_eq!(decode(&buf).unwrap(), named);
        assert_eq!(decode(&buf[..legacy_len]).unwrap(), legacy);
        assert!(decode(&buf[..buf.len() - 1]).is_err());
    }

    #[test]
    fn rejects_invalid_thread_name_tables() {
        let mut buf = Vec::new();
        write_capture_metadata(&sample_metadata(), &mut buf).unwrap();
        let tail = buf.len();
        buf.extend_from_slice(THREAD_NAMES_TAG);
        varint::write_u32(&mut buf, 99);
        assert!(matches!(
            decode(&buf),
            Err(Error::InvalidLayout("thread names process count mismatch"))
        ));
        buf.truncate(tail + 4);
        varint::write_u32(&mut buf, 2);
        varint::write_u32(&mut buf, u32::MAX);
        assert!(matches!(
            decode(&buf),
            Err(Error::InvalidLayout(
                "metadata thread count exceeds section size"
            ))
        ));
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
    fn metadata_does_not_buffer_declared_section_size() {
        let encoded = [SECTION_VERSION, 0, 0];
        let mut reader = encoded.as_slice().take(u64::MAX);
        let decoded = read_capture_metadata(&mut reader).expect("minimal metadata");
        assert_eq!(decoded, CaptureMetadata::default());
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

        let error = decode(&buf).unwrap_err();
        assert!(matches!(error, Error::InvalidVarint), "{error:?}");
    }

    #[test]
    fn rejects_oversized_process_count_before_allocation() {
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
        let mut buf = vec![SECTION_VERSION, 0];
        varint::write_u32(&mut buf, 1);
        varint::write_u32(&mut buf, 7);
        buf.extend_from_slice(&[0, 0, 0, 0]);
        varint::write_u32(&mut buf, u32::MAX);

        assert!(matches!(
            decode(&buf),
            Err(Error::InvalidLayout(
                "metadata label count exceeds section size"
            ))
        ));
    }
}
