use super::*;
use crate::collectors::binary_format::encoding::{encode_sample, flush_rle, ThreadEncoderState};
use crate::collectors::binary_format::write_test_sample;
use crate::collectors::binary_format::writer::{ProfileWriter, WriteOptions};
use chronon_process::ThreadStatus;
use std::io::Cursor;

fn tid(value: u64) -> chronon_process::NativeThreadId {
    chronon_process::NativeThreadId::try_from(value).expect("nonzero test thread ID")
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

    let frame = reader.frames().get(99999);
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
    let first_sample = cursor.next_sample().unwrap().unwrap();
    assert_eq!(first_sample.thread_id.as_u64(), 123);
    assert_eq!(first_sample.process_id.as_u32(), 1);
    assert_eq!(first_sample.frames.len(), 2);

    let second_sample = cursor.next_sample().unwrap().unwrap();
    assert_eq!(second_sample.thread_id.as_u64(), 456);
    assert_eq!(second_sample.process_id.as_u32(), 1);
    assert_eq!(second_sample.frames.len(), 1);

    assert!(cursor.next_sample().is_none());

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
        ThreadStatus::HAS_GIL,
        &[7],
        &mut ThreadEncoderState::default(),
    )
    .unwrap();
    let mut cursor = SampleCursor {
        core: IteratorCore::new(Box::new(Cursor::new(record)), 0, false, 0),
    };

    assert!(matches!(
        cursor.next_sample(),
        Some(Err(Error::InvalidFrameIndex { index: 7, count: 0 }))
    ));
    assert!(cursor.next_sample().is_none());
}

#[test]
fn replay_cursor_truncates_unknown_status_bits_in_single_and_repeat_records() {
    for byte in 0..=u8::MAX {
        let records = vec![
            1, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 7, byte, 1, 0, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0,
            0, 0, 1, 3, byte,
        ];
        let mut cursor = ReplayCursor {
            core: IteratorCore::new(Box::new(Cursor::new(records)), 0, false, 1),
            primed: None,
        };
        let ReplayRecordRef::Sample(sample) = cursor.next_record().unwrap().unwrap() else {
            panic!("expected single sample");
        };
        assert_eq!(sample.status.bits(), u32::from(byte & 0x3f));
        assert_eq!(sample.timestamp_us, 7);
        let ReplayRecordRef::Repeat(run) = cursor.next_record().unwrap().unwrap() else {
            panic!("expected repeat run");
        };
        assert_eq!(run.entries.len(), 1);
        assert_eq!(run.entries[0].status.bits(), u32::from(byte & 0x3f));
        assert_eq!(run.entries[0].timestamp_us, 10);
        assert!(cursor.next_record().is_none());
    }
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
        ThreadStatus::HAS_GIL,
        &[42],
        &mut state,
    )
    .unwrap();
    state.pending_rle = vec![(1_000, ThreadStatus::HAS_GIL); MAX_REPEAT_RUN_LEN + 3];
    flush_rle(&mut buf, tid(7), pid(1), &mut state).unwrap();

    let mut cursor = ReplayCursor {
        core: IteratorCore::new(Box::new(Cursor::new(buf)), 0, false, u32::MAX),
        primed: None,
    };

    match cursor.next_record().unwrap().unwrap() {
        ReplayRecordRef::Sample(sample) => {
            assert_eq!(sample.thread_id.as_u64(), 7);
            assert_eq!(sample.frames, &[42]);
        }
        ReplayRecordRef::Repeat(_) => panic!("expected single sample"),
    }

    match cursor.next_record().unwrap().unwrap() {
        ReplayRecordRef::Repeat(run) => {
            assert_eq!(run.thread_id.as_u64(), 7);
            assert_eq!(run.entries.len(), MAX_REPEAT_RUN_LEN);
        }
        ReplayRecordRef::Sample(_) => panic!("expected repeat chunk"),
    }

    match cursor.next_record().unwrap().unwrap() {
        ReplayRecordRef::Repeat(run) => {
            assert_eq!(run.thread_id.as_u64(), 7);
            assert_eq!(run.entries.len(), 3);
            assert_eq!(run.entries[0].timestamp_us, 4_098_000);
            assert_eq!(run.entries[2].timestamp_us, 4_100_000);
        }
        ReplayRecordRef::Sample(_) => panic!("expected repeat chunk"),
    }

    assert!(cursor.next_record().is_none());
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
    assert_eq!(reader.stats().thread_count, 0);
    assert!(reader.strings().is_empty());
    assert!(reader.frames().is_empty());

    let mut cursor = reader.samples().expect("open sample stream");
    assert!(cursor.next_sample().is_none());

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

    let temp_dir = std::env::temp_dir();
    let ref_path = temp_dir.join(format!("test_boundary_ref_{}.bin", std::process::id()));
    std::fs::write(&ref_path, &file_data).unwrap();
    let ref_reader = ProfileReader::open(&ref_path).unwrap();
    let mut ref_cursor = ref_reader.samples().expect("open sample stream");
    let mut ref_samples = Vec::new();
    while let Some(Ok(sample)) = ref_cursor.next_sample() {
        ref_samples.push(sample.to_owned());
    }

    let start_timestamp = ref_reader.start_timestamp();
    let sample_data_size = ref_reader.stats().sample_data_size;
    let header_size = super::HEADER_SIZE;
    let raw_samples = &file_data[header_size..header_size + sample_data_size];

    // WHEN
    let trickle = TrickleReader::new(raw_samples.to_vec(), 7);
    let mut trickle_cursor = SampleCursor {
        core: IteratorCore {
            start_timestamp,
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
    while let Some(Ok(sample)) = trickle_cursor.next_sample() {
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
