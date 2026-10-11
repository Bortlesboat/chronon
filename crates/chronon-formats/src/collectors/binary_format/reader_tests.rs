use super::*;
use crate::collectors::binary_format::write_test_sample;
use crate::collectors::binary_format::writer::{ProfileWriter, WriteOptions};
use chronon_model::ThreadStatus;
use std::io::Cursor;

fn tid(value: u64) -> chronon_model::NativeThreadId {
    chronon_model::NativeThreadId::try_from(value).expect("nonzero test thread ID")
}

fn pid(value: u32) -> super::super::types::ProfileProcessId {
    super::super::types::ProfileProcessId::from_wire(value).expect("valid test process ID")
}

/// Helper to create a profile file for testing and return the reader
fn create_test_profile() -> (ProfileReader, tempfile::TempPath) {
    let mut buf = Cursor::new(Vec::new());
    {
        let mut writer = ProfileWriter::new(&mut buf, WriteOptions::no_compression()).unwrap();
        writer.set_python_version(3, 12, 5);
        writer.set_start_timestamp(1_000_000);
        writer.set_sample_interval(std::num::NonZeroU64::new(1000));

        write_test_sample(
            &mut writer,
            tid(123),
            pid(1),
            1_001_000,
            ThreadStatus::HAS_GIL,
            &[("test.py", "main", 10), ("helper.py", "helper", 20)],
        )
        .expect("write profile sample");
        write_test_sample(
            &mut writer,
            tid(456),
            pid(1),
            1_002_000,
            ThreadStatus::ON_CPU,
            &[("other.py", "other", 30)],
        )
        .expect("write profile sample");
        writer.finish().unwrap();
    }

    let data = buf.into_inner();
    let temp_path = tempfile::NamedTempFile::new().unwrap().into_temp_path();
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
        write_test_sample(
            &mut writer,
            tid(0x0102_0304_0506_0708),
            pid(0x1112_1314),
            1_000_250,
            ThreadStatus::HAS_GIL | ThreadStatus::ON_CPU,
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
    let sample = samples.next_sample().unwrap().unwrap();
    assert_eq!(sample.thread_id, tid(0x0102_0304_0506_0708));
    assert_eq!(sample.process_id, pid(0x1112_1314));
    assert_eq!(sample.timestamp_us, 1_000_250);
    assert_eq!(sample.status, ThreadStatus::HAS_GIL | ThreadStatus::ON_CPU);
    assert_eq!(sample.frames, [0]);
    assert!(samples.next_sample().is_none());
}

#[test]
fn nonzero_metadata_offset_with_empty_section_is_rejected() {
    let (reader, path) = create_test_profile();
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
}

#[test]
fn metadata_offset_past_footer_is_rejected() {
    let (reader, path) = create_test_profile();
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
}

#[test]
fn test_reader_strings() {
    let (reader, _path) = create_test_profile();

    let strings = reader.strings();
    // Should have: test.py, main, helper.py, helper, other.py, other
    assert_eq!(strings.len(), 6);
    assert!(strings.contains(&"test.py".to_string()));
    assert!(strings.contains(&"main".to_string()));
    assert!(strings.contains(&"helper.py".to_string()));
    assert!(strings.contains(&"helper".to_string()));
    assert!(strings.contains(&"other.py".to_string()));
    assert!(strings.contains(&"other".to_string()));
}

#[test]
fn test_reader_frames() {
    let (reader, _path) = create_test_profile();

    assert!(reader.capture_metadata().is_none());
    let frames = reader.frames();
    // Should have 3 unique frames
    assert_eq!(frames.len(), 3);
}

#[test]
fn test_reader_resolves_frame() {
    let (reader, _path) = create_test_profile();

    let frame = reader.resolve(0).unwrap();

    assert_eq!(frame.file_name, "test.py");
    assert_eq!(frame.func_name, "main");
    assert_eq!(frame.line, 10);
    assert!(!frame.is_native());
    assert!(matches!(
        reader.resolve(u32::MAX),
        Err(Error::InvalidFrameIndex { .. })
    ));
}

#[test]
fn rejects_frame_string_index_outside_table() {
    let mut profile = Cursor::new(Vec::new());
    {
        let mut writer = ProfileWriter::new(&mut profile, WriteOptions::no_compression()).unwrap();
        write_test_sample(
            &mut writer,
            tid(1),
            pid(1),
            1,
            ThreadStatus::empty(),
            &[("test.py", "main", 1)],
        )
        .unwrap();
        writer.finish().unwrap();
    }

    let mut bytes = profile.into_inner();
    let (header, _) = Header::read(&mut Cursor::new(&bytes)).unwrap();
    bytes[header.frame_table_offset as usize] = 0x7f;

    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), bytes).unwrap();
    assert!(matches!(
        ProfileReader::open(file.path()),
        Err(Error::InvalidStringIndex {
            index: 127,
            count: 2
        })
    ));
}

#[test]
fn test_reader_compression_type_zstd() {
    use crate::collectors::binary_format::writer::WriteOptions;

    let metadata = crate::collectors::capture::sample_capture_metadata();
    let mut buf = Cursor::new(Vec::new());
    {
        let mut writer = ProfileWriter::new(&mut buf, WriteOptions::default()).unwrap();
        writer.set_python_version(3, 12, 0);
        writer.set_start_timestamp(1_000_000);
        writer.set_sample_interval(std::num::NonZeroU64::new(1000));
        writer.set_capture_metadata(metadata.clone());
        write_test_sample(
            &mut writer,
            tid(1),
            pid(1),
            1_001_000,
            ThreadStatus::empty(),
            &[("a.py", "f", 1)],
        )
        .expect("write profile sample");
        writer.finish().unwrap();
    }

    let data = buf.into_inner();
    let temp_path = tempfile::NamedTempFile::new().unwrap().into_temp_path();
    std::fs::write(&temp_path, &data).unwrap();

    let reader = ProfileReader::open(&temp_path).unwrap();
    assert_eq!(reader.compression_type(), "zstd");
    assert_eq!(reader.capture_metadata(), Some(&metadata));
}

#[test]
fn test_iter_samples() {
    let (reader, _path) = create_test_profile();

    let mut cursor = reader.samples().expect("open sample stream");
    let first_sample = cursor.next_sample().unwrap().unwrap();
    assert_eq!(first_sample.thread_id.as_u64(), 123);
    assert_eq!(first_sample.process_id.as_u32(), 1);
    assert_eq!(first_sample.frames.len(), 2);

    let second_sample = cursor.next_sample().unwrap().unwrap();
    assert_eq!(second_sample.thread_id.as_u64(), 456);
    assert_eq!(second_sample.process_id.as_u32(), 1);
    assert_eq!(second_sample.frames.len(), 1);

    assert!(cursor.next_sample().is_none());
}

#[test]
fn test_replay_records_preserve_repeat_boundaries() {
    let mut buf = Cursor::new(Vec::new());
    {
        let mut writer = ProfileWriter::new(&mut buf, WriteOptions::no_compression()).unwrap();
        writer.set_python_version(3, 12, 0);
        writer.set_start_timestamp(1_000_000);
        writer.set_sample_interval(std::num::NonZeroU64::new(1000));
        write_test_sample(
            &mut writer,
            tid(7),
            pid(1),
            1_001_000,
            ThreadStatus::HAS_GIL,
            &[("test.py", "func", 1)],
        )
        .expect("write profile sample");
        write_test_sample(
            &mut writer,
            tid(7),
            pid(1),
            1_002_000,
            ThreadStatus::HAS_GIL,
            &[("test.py", "func", 1)],
        )
        .expect("write profile sample");
        write_test_sample(
            &mut writer,
            tid(7),
            pid(1),
            1_003_000,
            ThreadStatus::ON_CPU,
            &[("test.py", "func", 1)],
        )
        .expect("write profile sample");
        writer.finish().unwrap();
    }

    let temp_path = tempfile::NamedTempFile::new().unwrap().into_temp_path();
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
    match cursor.next_record().unwrap().unwrap() {
        ReplayRecordRef::Sample(_) => {}
        ReplayRecordRef::Repeat(_) => panic!("expected single sample"),
    }
    let (cursor, has_record) = cursor.prime().unwrap();
    assert!(has_record);
    let (mut cursor, has_record) = cursor.prime().unwrap();
    assert!(has_record);
    match cursor.next_record().unwrap().unwrap() {
        ReplayRecordRef::Repeat(run) => {
            assert_eq!(run.thread_id.as_u64(), 7);
            assert_eq!(run.process_id.as_u32(), 1);
            assert_eq!(run.frames.len(), 1);
            assert_eq!(run.entries.len(), 2);
            assert_eq!(run.entries[0].timestamp_us, 1_002_000);
            assert_eq!(run.entries[1].timestamp_us, 1_003_000);
            assert_eq!(run.entries[0].status, ThreadStatus::HAS_GIL);
            assert_eq!(run.entries[1].status, ThreadStatus::ON_CPU);
        }
        ReplayRecordRef::Sample(_) => panic!("expected repeat run"),
    }
    assert!(cursor.next_record().is_none());
    let (cursor, has_record) = cursor.prime().unwrap();
    assert!(!has_record);
    let (_, has_record) = cursor.prime().unwrap();
    assert!(!has_record);
}

#[test]
fn test_replay_cursor_priming_propagates_decode_errors() {
    let cursor = ReplayCursor {
        core: BlockDecoder::new(Box::new(Cursor::new(vec![0])), 1, 0, false).unwrap(),
        primed: None,
    };

    assert!(matches!(
        cursor.prime(),
        Err(Error::InvalidLayout("invalid block header length"))
    ));
}

#[test]
fn test_open_nonexistent_file() {
    let result = ProfileReader::open("/nonexistent/path/to/file.bin");
    assert!(result.is_err());
}

#[test]
fn test_open_empty_file() {
    let temp_path = tempfile::NamedTempFile::new().unwrap().into_temp_path();

    let result = ProfileReader::open(&temp_path);
    assert!(result.is_err());
}

#[test]
fn test_open_invalid_magic() {
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), [0; HEADER_SIZE]).unwrap();

    assert!(matches!(
        ProfileReader::open(file.path()),
        Err(Error::InvalidMagic {
            expected: super::super::header::MAGIC,
            found: 0,
        })
    ));
}

#[test]
fn test_open_invalid_layout_offsets() {
    // GIVEN
    let (_, path) = create_test_profile();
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
}

#[test]
fn test_iter_samples_unsupported_compression() {
    // GIVEN
    let (_, path) = create_test_profile();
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
}

/// A `Read` that returns short reads across block headers and column payloads.
struct TrickleReader {
    data: Cursor<Vec<u8>>,
    chunk_size: usize,
}

impl std::io::Read for TrickleReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let len = buf.len().min(self.chunk_size);
        self.data.read(&mut buf[..len])
    }
}

#[test]
fn fragmented_input_preserves_samples() {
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
            write_test_sample(
                &mut w,
                tid(1),
                pid(1),
                i * 1000,
                ThreadStatus::HAS_GIL,
                &frames,
            )
            .expect("write profile sample");
        }
        for i in 20..30u64 {
            write_test_sample(
                &mut w,
                tid(1),
                pid(1),
                i * 1000,
                ThreadStatus::ON_CPU,
                &[("file.py", "func", 999)],
            )
            .expect("write profile sample");
        }
        w.finish().unwrap();
    }

    let file_data = file_buf.into_inner();

    let ref_path = tempfile::NamedTempFile::new().unwrap().into_temp_path();
    std::fs::write(&ref_path, &file_data).unwrap();
    let ref_reader = ProfileReader::open(&ref_path).unwrap();
    let mut ref_cursor = ref_reader.samples().expect("open sample stream");
    let mut ref_samples = Vec::new();
    while let Some(sample) = ref_cursor.next_sample() {
        ref_samples.push(sample.unwrap().to_owned());
    }

    let sample_data_size = ref_reader.stats().sample_data_size;
    let header_size = super::HEADER_SIZE;
    let raw_samples = &file_data[header_size..header_size + sample_data_size];

    let mut cursor = SampleCursor {
        core: BlockDecoder::new(
            Box::new(TrickleReader {
                data: Cursor::new(raw_samples.to_vec()),
                chunk_size: 7,
            }),
            ref_reader.sample_count(),
            ref_reader.frames().len() as u32,
            false,
        )
        .unwrap(),
    };
    let mut samples = Vec::new();
    while let Some(sample) = cursor.next_sample() {
        samples.push(sample.unwrap().to_owned());
    }
    assert_eq!(samples, ref_samples);
}
