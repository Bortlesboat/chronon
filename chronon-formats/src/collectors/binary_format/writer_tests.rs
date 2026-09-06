use super::*;
use crate::collectors::binary_format::write_test_sample;
use std::io::Cursor;

fn tid(value: u64) -> NativeThreadId {
    NativeThreadId::try_from(value).expect("nonzero test thread ID")
}

fn pid(value: u32) -> ProfileProcessId {
    ProfileProcessId::from_wire(value).expect("valid test process ID")
}

fn python_frame(
    file_name_idx: u32,
    func_name_idx: u32,
    position: ProfileFramePosition,
) -> ProfileFrame {
    ProfileFrame::with_position_and_kind(file_name_idx, func_name_idx, position, FrameKind::Python)
}

#[test]
fn frame_ref_encoding_preserves_python_position_policies() {
    use super::super::FrameEncoding;
    use chronon_process::{FrameInfo, FrameRef, LocationInfo};

    let mut frame = FrameInfo::synthetic("work");
    frame.file_name = "worker.py".into();
    frame.location = LocationInfo {
        lineno: 12,
        end_lineno: 13,
        column: 4,
        end_column: 8,
    };
    frame.opcode = Some(44);
    let mut writer =
        ProfileWriter::new(Cursor::new(Vec::new()), WriteOptions::no_compression()).unwrap();
    for (encoding, expected) in [
        (
            FrameEncoding::Source,
            ProfileFramePosition {
                opcode: Some(44),
                ..ProfileFramePosition::line_only(12)
            },
        ),
        (
            FrameEncoding::Module {
                include_positions: false,
            },
            ProfileFramePosition::line_only(12),
        ),
        (
            FrameEncoding::Module {
                include_positions: true,
            },
            ProfileFramePosition {
                lineno: 12,
                end_lineno: 13,
                column: 4,
                end_column: 8,
                opcode: Some(44),
            },
        ),
    ] {
        let (position, index) = writer
            .intern_frame_ref(&FrameRef::Python(&frame), encoding)
            .unwrap();
        assert_eq!(position, expected);
        assert_eq!(writer.frames[index as usize], python_frame(0, 1, expected));
    }
    frame.location.lineno = -5;
    frame.location.end_lineno = -8;
    let position = FrameEncoding::Module {
        include_positions: true,
    }
    .position(&FrameRef::Python(&frame))
    .unwrap();
    assert_eq!((position.lineno, position.end_lineno), (-1, -1));
}

#[test]
fn frame_ref_encoding_preserves_native_source_and_module_policies() {
    use super::super::FrameEncoding;
    use chronon_process::{
        FrameRef, NativeFrame, NativeFrameKind, NativeFrameResolution, NativeSymbol, SourceLocation,
    };

    let frame = NativeFrame {
        pc: 0x1234,
        resolution: NativeFrameResolution::Symbol(
            NativeSymbol::new(
                "work",
                SourceLocation {
                    file: Some("worker.c".into()),
                    line: Some(12),
                    column: Some(4),
                    ..Default::default()
                },
                "worker.so",
                0,
            )
            .into(),
        ),
        is_python_runtime: false,
        kind: NativeFrameKind::Kernel,
    };
    let mut writer =
        ProfileWriter::new(Cursor::new(Vec::new()), WriteOptions::no_compression()).unwrap();
    for (encoding, expected_file, expected_kind, expected_column) in [
        (FrameEncoding::Source, "worker.c", FrameKind::Kernel, 4),
        (
            FrameEncoding::Module {
                include_positions: false,
            },
            "worker.so",
            FrameKind::Native,
            -1,
        ),
        (
            FrameEncoding::Module {
                include_positions: true,
            },
            "worker.so",
            FrameKind::Native,
            -1,
        ),
    ] {
        let (position, index) = writer
            .intern_frame_ref(&FrameRef::Native(&frame), encoding)
            .unwrap();
        let record = &writer.frames[index as usize];
        assert_eq!(
            writer.strings[record.file_name_idx as usize].as_ref(),
            expected_file
        );
        assert_eq!(
            writer.strings[record.func_name_idx as usize].as_ref(),
            "work"
        );
        assert_eq!(record.kind, expected_kind);
        assert_eq!(
            position,
            ProfileFramePosition {
                column: expected_column,
                ..ProfileFramePosition::line_only(12)
            }
        );
    }
}

#[test]
fn test_intern_string() {
    let cursor = Cursor::new(Vec::new());
    let mut writer = ProfileWriter::new(cursor, WriteOptions::no_compression()).unwrap();

    let idx1 = writer
        .intern_string("test.py")
        .expect("intern profile entry");
    let idx2 = writer.intern_string("main").expect("intern profile entry");
    let idx3 = writer
        .intern_string("test.py")
        .expect("intern profile entry"); // Duplicate

    assert_eq!(idx1, 0);
    assert_eq!(idx2, 1);
    assert_eq!(idx3, 0); // Same as idx1
    assert_eq!(writer.strings.len(), 2);
}

#[test]
fn intern_frame_with_position_deduplicates_frames() {
    let cursor = Cursor::new(Vec::new());
    let mut writer = ProfileWriter::new(cursor, WriteOptions::no_compression()).unwrap();

    let idx1 = writer
        .intern_frame_with_position("test.py", "main", ProfileFramePosition::line_only(10))
        .expect("intern profile entry");
    let idx2 = writer
        .intern_frame_with_position("test.py", "helper", ProfileFramePosition::line_only(20))
        .expect("intern profile entry");
    let idx3 = writer
        .intern_frame_with_position("test.py", "main", ProfileFramePosition::line_only(10))
        .expect("intern profile entry"); // Duplicate

    assert_eq!(idx1, 0);
    assert_eq!(idx2, 1);
    assert_eq!(idx3, 0); // Same as idx1
    assert_eq!(writer.frames.len(), 2);
    assert_eq!(writer.strings.len(), 3); // test.py, main, helper
}

#[test]
fn test_intern_string_empty() {
    let cursor = Cursor::new(Vec::new());
    let mut writer = ProfileWriter::new(cursor, WriteOptions::no_compression()).unwrap();

    let idx = writer.intern_string("").expect("intern profile entry");
    assert_eq!(idx, 0);

    // Interning empty string again should return same index
    let idx2 = writer.intern_string("").expect("intern profile entry");
    assert_eq!(idx2, 0);
    assert_eq!(writer.strings.len(), 1);
}

#[test]
fn test_intern_string_unicode() {
    let cursor = Cursor::new(Vec::new());
    let mut writer = ProfileWriter::new(cursor, WriteOptions::no_compression()).unwrap();

    let idx1 = writer
        .intern_string("日本語.py")
        .expect("intern profile entry");
    let idx2 = writer
        .intern_string("функция")
        .expect("intern profile entry");
    let idx3 = writer.intern_string("🦀").expect("intern profile entry");
    let idx4 = writer
        .intern_string("日本語.py")
        .expect("intern profile entry"); // Duplicate

    assert_eq!(idx1, 0);
    assert_eq!(idx2, 1);
    assert_eq!(idx3, 2);
    assert_eq!(idx4, 0); // Same as idx1
    assert_eq!(writer.strings.len(), 3);
}

#[test]
fn test_intern_string_large() {
    let cursor = Cursor::new(Vec::new());
    let mut writer = ProfileWriter::new(cursor, WriteOptions::no_compression()).unwrap();

    // Very long string (over 16KB)
    let large = "x".repeat(20000);
    let idx1 = writer.intern_string(&large).expect("intern profile entry");
    let idx2 = writer.intern_string(&large).expect("intern profile entry"); // Duplicate

    assert_eq!(idx1, 0);
    assert_eq!(idx2, 0);
    assert_eq!(writer.strings.len(), 1);
}

#[test]
fn test_intern_string_many() {
    let cursor = Cursor::new(Vec::new());
    let mut writer = ProfileWriter::new(cursor, WriteOptions::no_compression()).unwrap();

    // Intern 1000 unique strings
    for i in 0..1000_u32 {
        let s = format!("string_{i}");
        let idx = writer.intern_string(&s).expect("intern profile entry");
        assert_eq!(idx, i);
    }
    assert_eq!(writer.strings.len(), 1000);
}

#[test]
fn interned_frames_distinguish_opcodes() {
    let mut writer =
        ProfileWriter::new(Cursor::new(Vec::new()), WriteOptions::no_compression()).unwrap();
    for (opcode, expected_index) in [
        (Some(0), 0),
        (Some(1), 1),
        (Some(100), 2),
        (Some(254), 3),
        (None, 4),
        (Some(100), 2),
        (None, 4),
    ] {
        let position = ProfileFramePosition {
            opcode,
            ..ProfileFramePosition::line_only(10)
        };
        let index = writer
            .intern_frame_with_position("test.py", "main", position)
            .unwrap();
        assert_eq!(index, expected_index);
        assert_eq!(writer.frames[index as usize].position, position);
    }
    assert_eq!(writer.frames.len(), 5);
    assert_eq!(writer.strings.len(), 2);
}

#[test]
fn test_intern_frame_with_position() {
    let cursor = Cursor::new(Vec::new());
    let mut writer = ProfileWriter::new(cursor, WriteOptions::no_compression()).unwrap();

    let idx1 = writer
        .intern_frame_with_position(
            "test.py",
            "func",
            ProfileFramePosition {
                lineno: 10,
                end_lineno: 15,
                column: 5,
                end_column: 20,
                opcode: Some(42),
            },
        )
        .expect("intern profile entry");
    let idx2 = writer
        .intern_frame_with_position(
            "test.py",
            "func",
            ProfileFramePosition {
                lineno: 10,
                end_lineno: 15,
                column: 5,
                end_column: 20,
                opcode: Some(42),
            },
        )
        .expect("intern profile entry"); // Duplicate
    let idx3 = writer
        .intern_frame_with_position(
            "test.py",
            "func",
            ProfileFramePosition {
                lineno: 10,
                end_lineno: 15,
                column: 5,
                end_column: 25,
                opcode: Some(42),
            },
        )
        .expect("intern profile entry"); // Different end_column

    assert_eq!(idx1, 0);
    assert_eq!(idx2, 0); // Same
    assert_eq!(idx3, 1); // Different
    assert_eq!(writer.frames.len(), 2);
}

#[test]
fn test_intern_frame_synthetic() {
    let cursor = Cursor::new(Vec::new());
    let mut writer = ProfileWriter::new(cursor, WriteOptions::no_compression()).unwrap();

    // Synthetic frame (lineno = -1)
    let idx1 = writer
        .intern_frame_with_position("test.py", "<module>", ProfileFramePosition::line_only(-1))
        .expect("intern profile entry");
    let idx2 = writer
        .intern_frame_with_position("test.py", "<module>", ProfileFramePosition::line_only(-1))
        .expect("intern profile entry"); // Duplicate

    assert_eq!(idx1, 0);
    assert_eq!(idx2, 0);
    assert_eq!(writer.frames.len(), 1);
}

#[test]
fn test_write_sample_raw() {
    let cursor = Cursor::new(Vec::new());
    let mut writer = ProfileWriter::new(cursor, WriteOptions::no_compression()).unwrap();
    writer.set_start_timestamp(1_000_000);

    // Pre-intern strings and frames
    let file_idx = writer
        .intern_string("test.py")
        .expect("intern profile entry");
    let func_idx = writer.intern_string("main").expect("intern profile entry");
    let frame_idx = writer
        .intern_frame_with_position("test.py", "main", ProfileFramePosition::line_only(10))
        .expect("intern profile entry");

    assert_eq!(file_idx, 0);
    assert_eq!(func_idx, 1);
    assert_eq!(frame_idx, 0);

    // Write sample with raw frame indices
    writer
        .write_sample_raw(
            tid(123),
            pid(1),
            1_001_000,
            ThreadStatus::HAS_GIL,
            &[frame_idx],
        )
        .expect("write profile sample");
    assert_eq!(writer.sample_count(), 1);
}

#[test]
fn encoded_samples_stay_buffered_until_the_write_buffer_is_full() {
    let cursor = Cursor::new(Vec::new());
    let mut writer = ProfileWriter::new(cursor, WriteOptions::no_compression()).unwrap();
    let first = writer
        .intern_frame_with_position("test.py", "first", ProfileFramePosition::line_only(1))
        .expect("intern first frame");
    let second = writer
        .intern_frame_with_position("test.py", "second", ProfileFramePosition::line_only(2))
        .expect("intern second frame");

    writer
        .write_sample_raw(tid(1), pid(1), 1, ThreadStatus::empty(), &[first])
        .expect("write first sample");
    writer
        .write_sample_raw(tid(1), pid(1), 2, ThreadStatus::empty(), &[second])
        .expect("write second sample");

    assert!(!writer.sample_encode_buffer.is_empty());
    assert!(writer.sample_encode_buffer.len() < WRITE_BUFFER_SIZE);
}

#[test]
fn sample_count_overflow_is_reported_by_write() {
    let cursor = Cursor::new(Vec::new());
    let mut writer = ProfileWriter::new(cursor, WriteOptions::no_compression()).unwrap();
    writer.sample_count = u32::MAX;

    assert!(matches!(
        writer.write_sample_raw(tid(1), pid(1), 1, ThreadStatus::empty(), &[]),
        Err(Error::IntegerOverflow("sample count"))
    ));
}

#[test]
fn test_empty_profile_roundtrip() {
    use crate::collectors::binary_format::reader::ProfileReader;

    // Create profile with no samples
    let mut buf = Cursor::new(Vec::new());
    {
        let mut writer = ProfileWriter::new(&mut buf, WriteOptions::no_compression()).unwrap();
        writer.set_python_version(3, 13, 0);
        writer.set_start_timestamp(5_000_000);
        writer.set_sample_interval(std::num::NonZeroU64::new(500));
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
    assert_eq!(reader.sample_interval(), std::num::NonZeroU64::new(500));
    assert_eq!(reader.sample_count(), 0);
    assert_eq!(reader.stats().thread_count, 0);

    let mut cursor = reader.samples().expect("open sample stream");
    assert!(cursor.next_sample().is_none());
    assert!(reader.strings().is_empty());
    assert!(reader.frames().is_empty());

    std::fs::remove_file(&temp_path).ok();
}

#[test]
fn test_snapshot_matches_finish_without_new_samples() {
    let mut output = Cursor::new(Vec::new());
    let snapshot_path = std::env::temp_dir().join(format!(
        "test_snapshot_matches_finish_{}.bin",
        std::process::id()
    ));
    {
        let mut writer = ProfileWriter::new(&mut output, WriteOptions::no_compression()).unwrap();
        writer.set_python_version(3, 13, 0);
        writer.set_start_timestamp(1_000_000);
        writer.set_sample_interval(std::num::NonZeroU64::new(1000));
        writer.set_capture_metadata(crate::collectors::capture::CaptureMetadata {
            profiler_version: Some("9.9.9".to_string()),
            ..crate::collectors::capture::CaptureMetadata::default()
        });
        write_test_sample(
            &mut writer,
            tid(1),
            pid(1),
            1_001_000,
            ThreadStatus::HAS_GIL,
            &[("test.py", "main", 10)],
        )
        .expect("write profile sample");
        write_test_sample(
            &mut writer,
            tid(1),
            pid(1),
            1_002_000,
            ThreadStatus::HAS_GIL,
            &[("test.py", "main", 10)],
        )
        .expect("write profile sample");
        writer.snapshot(&snapshot_path).unwrap();
        writer.finish().unwrap();
    }

    assert_eq!(std::fs::read(&snapshot_path).unwrap(), output.into_inner());
    std::fs::remove_file(snapshot_path).ok();
}

#[test]
fn empty_metadata_is_byte_identical_to_none() {
    use crate::collectors::capture::CaptureMetadata;

    let write = |set_empty: bool| {
        let mut buf = Cursor::new(Vec::new());
        let mut writer = ProfileWriter::new(&mut buf, WriteOptions::no_compression()).unwrap();
        writer.set_start_timestamp(1_000_000);
        if set_empty {
            writer.set_capture_metadata(CaptureMetadata::default());
        }
        write_test_sample(
            &mut writer,
            tid(1),
            pid(1),
            1_001_000,
            ThreadStatus::HAS_GIL,
            &[("test.py", "main", 10)],
        )
        .expect("write profile sample");
        writer.finish().unwrap();
        buf.into_inner()
    };

    assert_eq!(write(false), write(true));
}

#[test]
fn raw_sample_roundtrips_opcodes() {
    use crate::collectors::binary_format::reader::ProfileReader;

    let mut buf = Cursor::new(Vec::new());
    {
        let mut writer = ProfileWriter::new(&mut buf, WriteOptions::no_compression()).unwrap();
        writer.set_python_version(3, 12, 0);
        writer.set_start_timestamp(1_000_000);
        writer.set_sample_interval(std::num::NonZeroU64::new(1000));

        let frame0 = writer
            .intern_frame_with_position(
                "test.py",
                "func1",
                ProfileFramePosition {
                    opcode: Some(100),
                    ..ProfileFramePosition::line_only(10)
                },
            )
            .unwrap();
        let frame1 = writer
            .intern_frame_with_position("test.py", "func2", ProfileFramePosition::line_only(20))
            .unwrap();
        writer
            .write_sample_raw(
                tid(1),
                pid(1),
                1_001_000,
                ThreadStatus::empty(),
                &[frame0, frame1],
            )
            .expect("write profile sample");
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
    let frame0 = reader.frames().first().unwrap();
    let frame1 = reader.frames().get(1).unwrap();
    // frame0: test.py, func1, line 10, opcode=100
    // frame1: test.py, func2, line 20, opcode=None
    let expected0 = python_frame(
        0,
        1,
        ProfileFramePosition {
            opcode: Some(100),
            ..ProfileFramePosition::line_only(10)
        },
    );
    let expected1 = python_frame(0, 2, ProfileFramePosition::line_only(20));
    assert_eq!(frame0, &expected0);
    assert_eq!(frame1, &expected1);

    std::fs::remove_file(&temp_path).ok();
}

#[test]
fn raw_sample_roundtrips_positions() {
    use crate::collectors::binary_format::reader::ProfileReader;

    let mut buf = Cursor::new(Vec::new());
    {
        let mut writer = ProfileWriter::new(&mut buf, WriteOptions::no_compression()).unwrap();
        writer.set_python_version(3, 12, 0);
        writer.set_start_timestamp(1_000_000);
        writer.set_sample_interval(std::num::NonZeroU64::new(1000));

        let frame = writer
            .intern_frame_with_position(
                "test.py",
                "func",
                ProfileFramePosition {
                    lineno: 10,
                    end_lineno: 15,
                    column: 5,
                    end_column: 20,
                    opcode: Some(42),
                },
            )
            .unwrap();
        writer
            .write_sample_raw(tid(1), pid(1), 1_001_000, ThreadStatus::empty(), &[frame])
            .expect("write profile sample");
        writer.finish().unwrap();
    }

    let data = buf.into_inner();
    let temp_dir = std::env::temp_dir();
    let temp_path = temp_dir.join("test_write_with_positions.bin");
    std::fs::write(&temp_path, &data).unwrap();

    let reader = ProfileReader::open(&temp_path).unwrap();
    let frame = reader.frames().first().unwrap();
    // file_name_idx=0 ("test.py"), func_name_idx=1 ("func")
    let expected = python_frame(
        0,
        1,
        ProfileFramePosition {
            lineno: 10,
            end_lineno: 15,
            column: 5,
            end_column: 20,
            opcode: Some(42),
        },
    );
    assert_eq!(frame, &expected);

    std::fs::remove_file(&temp_path).ok();
}
