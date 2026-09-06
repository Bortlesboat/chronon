//! Integration tests for binary format round-trip functionality.
//!
//! These tests mirror the Python tests at:
//! `Lib/test/test_profiling/test_sampling_profiler/test_binary_format.py`

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::io::{Seek, Write};
use tempfile::NamedTempFile;

use chronon_formats::collectors::binary_format::{
    FrameKind, ProfileFramePosition, ProfileProcessId, ProfileReader, ProfileWriter, WriteOptions,
};
use chronon_process::{NativeThreadId, ThreadStatus};

const TEST_PROCESS_ID: u32 = 1;

fn native_thread_id(value: u64) -> NativeThreadId {
    NativeThreadId::try_from(value).expect("test thread ID must be nonzero")
}

fn profile_process_id(value: u32) -> ProfileProcessId {
    ProfileProcessId::try_from(value).expect("test process ID must be nonzero and fit in i32")
}

trait TestWriterExt {
    fn write_test_sample(
        &mut self,
        thread_id: NativeThreadId,
        process_id: ProfileProcessId,
        timestamp_us: u64,
        status: ThreadStatus,
        frames: &[(&str, &str, i32)],
    ) -> chronon_formats::collectors::binary_format::Result<()>;
}

impl<W: Write + Seek> TestWriterExt for ProfileWriter<W> {
    fn write_test_sample(
        &mut self,
        thread_id: NativeThreadId,
        process_id: ProfileProcessId,
        timestamp_us: u64,
        status: ThreadStatus,
        frames: &[(&str, &str, i32)],
    ) -> chronon_formats::collectors::binary_format::Result<()> {
        let frame_indices = frames
            .iter()
            .map(|(file, func, line)| {
                self.intern_frame_with_position(file, func, ProfileFramePosition::line_only(*line))
            })
            .collect::<chronon_formats::collectors::binary_format::Result<Vec<_>>>()?;
        self.write_sample_raw(thread_id, process_id, timestamp_us, status, &frame_indices)
    }
}

/// Standard test filenames for parameterized tests.
const TEST_FILENAMES: &[&str] = &[
    "f0.py", "f1.py", "f2.py", "f3.py", "f4.py", "f5.py", "f6.py", "f7.py", "f8.py", "f9.py",
];

/// Standard test function names for parameterized tests.
const TEST_FUNCNAMES: &[&str] = &[
    "func0", "func1", "func2", "func3", "func4", "func5", "func6", "func7", "func8", "func9",
];

/// Simple deterministic pseudo-random generator for reproducible tests.
fn pseudo_random(seed: u64, i: usize) -> u64 {
    let mut hasher = DefaultHasher::new();
    seed.hash(&mut hasher);
    i.hash(&mut hasher);
    hasher.finish()
}

/// Get a test frame tuple using the standard test data arrays.
fn get_test_frame(idx: usize, lineno: i32) -> (&'static str, &'static str, i32) {
    (
        TEST_FILENAMES[idx % TEST_FILENAMES.len()],
        TEST_FUNCNAMES[idx % TEST_FUNCNAMES.len()],
        lineno,
    )
}

/// Create a test frame tuple (filename, funcname, lineno)
fn make_frame<'a>(filename: &'a str, funcname: &'a str, lineno: i32) -> (&'a str, &'a str, i32) {
    (filename, funcname, lineno)
}

/// Sample representation for testing
#[derive(Debug, Clone, PartialEq)]
struct TestSample {
    thread_id: u64,
    process_id: u32,
    status: ThreadStatus,
    frames: Vec<(String, String, i32)>, // (filename, funcname, lineno)
}

impl TestSample {
    fn new(
        thread_id: u64,
        process_id: u32,
        status: ThreadStatus,
        frames: Vec<(&str, &str, i32)>,
    ) -> Self {
        Self {
            thread_id,
            process_id,
            status,
            frames: frames
                .into_iter()
                .map(|(f, func, l)| (f.to_string(), func.to_string(), l))
                .collect(),
        }
    }
}

/// Round-trip helper: write samples to a temp file and read them back
/// Returns the read samples and the temp file handle (for automatic cleanup)
fn roundtrip(
    samples: &[TestSample],
    interval: u64,
    compression: bool,
) -> (Vec<TestSample>, NamedTempFile) {
    let temp_file = NamedTempFile::new().expect("Failed to create temp file");
    let path = temp_file.path().to_string_lossy().to_string();

    let options = if compression {
        WriteOptions::default()
    } else {
        WriteOptions::no_compression()
    };
    let mut writer = ProfileWriter::create(&path, options).expect("Failed to create writer");
    writer.set_python_version(3, 12, 0);
    writer.set_start_timestamp(1_000_000);
    writer.set_sample_interval(std::num::NonZeroU64::new(interval));

    let mut timestamp = 1_000_000u64;
    for sample in samples {
        let frames: Vec<(&str, &str, i32)> = sample
            .frames
            .iter()
            .map(|(f, func, l)| (f.as_str(), func.as_str(), *l))
            .collect();
        writer
            .write_test_sample(
                native_thread_id(sample.thread_id),
                profile_process_id(sample.process_id),
                timestamp,
                sample.status,
                &frames,
            )
            .expect("write profile sample");
        timestamp += interval;
    }
    writer.finish().expect("Failed to finish writing");

    let reader = ProfileReader::open(&path).expect("Failed to open reader");
    let mut read_samples = Vec::new();

    let mut cursor = reader.samples().expect("open sample stream");
    while let Some(Ok(sample)) = cursor.next_sample() {
        let frames: Vec<(String, String, i32)> = sample
            .frames
            .iter()
            .map(|&fidx| {
                let resolved = reader.resolve(fidx).expect("Invalid frame index");
                (
                    resolved.file_name.to_string(),
                    resolved.func_name.to_string(),
                    resolved.line,
                )
            })
            .collect();

        read_samples.push(TestSample {
            thread_id: sample.thread_id.as_u64(),
            process_id: sample.process_id.as_u32(),
            status: sample.status,
            frames,
        });
    }

    (read_samples, temp_file)
}

/// Assert that two sample lists are equal, with detailed error messages
fn assert_samples_equal(expected: &[TestSample], actual: &[TestSample]) {
    assert_eq!(
        expected.len(),
        actual.len(),
        "Sample count mismatch: expected {}, got {}",
        expected.len(),
        actual.len()
    );

    for (i, (exp, act)) in expected.iter().zip(actual.iter()).enumerate() {
        assert_eq!(
            exp.thread_id, act.thread_id,
            "Sample {}: thread_id mismatch (expected {}, got {})",
            i, exp.thread_id, act.thread_id
        );
        assert_eq!(
            exp.process_id, act.process_id,
            "Sample {}: process_id mismatch (expected {}, got {})",
            i, exp.process_id, act.process_id
        );
        assert_eq!(
            exp.status, act.status,
            "Sample {}: status mismatch (expected {:?}, got {:?})",
            i, exp.status, act.status
        );
        assert_eq!(
            exp.frames.len(),
            act.frames.len(),
            "Sample {}: frame count mismatch (expected {}, got {})",
            i,
            exp.frames.len(),
            act.frames.len()
        );

        for (j, (exp_frame, act_frame)) in exp.frames.iter().zip(act.frames.iter()).enumerate() {
            assert_eq!(
                exp_frame.0, act_frame.0,
                "Sample {}, frame {}: filename mismatch (expected '{}', got '{}')",
                i, j, exp_frame.0, act_frame.0
            );
            assert_eq!(
                exp_frame.1, act_frame.1,
                "Sample {}, frame {}: funcname mismatch (expected '{}', got '{}')",
                i, j, exp_frame.1, act_frame.1
            );
            assert_eq!(
                exp_frame.2, act_frame.2,
                "Sample {}, frame {}: lineno mismatch (expected {}, got {})",
                i, j, exp_frame.2, act_frame.2
            );
        }
    }
}

#[test]
fn test_single_sample_single_frame() {
    // GIVEN
    let samples = vec![TestSample::new(
        12345,
        TEST_PROCESS_ID,
        ThreadStatus::empty(),
        vec![make_frame("test.py", "myfunc", 42)],
    )];

    // WHEN
    let (read_samples, _temp) = roundtrip(&samples, 1000, false);

    // THEN
    assert_samples_equal(&samples, &read_samples);
}

#[test]
fn test_single_sample_multi_frame() {
    // GIVEN
    let samples = vec![TestSample::new(
        100,
        TEST_PROCESS_ID,
        ThreadStatus::empty(),
        vec![
            make_frame("inner.py", "inner", 10),
            make_frame("middle.py", "middle", 20),
            make_frame("outer.py", "outer", 30),
        ],
    )];

    // WHEN
    let (read_samples, _temp) = roundtrip(&samples, 1000, false);

    // THEN
    assert_samples_equal(&samples, &read_samples);
}

#[test]
fn test_multiple_samples_same_stack() {
    // GIVEN
    // Tests RLE encoding
    let samples: Vec<TestSample> = (0..100)
        .map(|_| {
            TestSample::new(
                1,
                TEST_PROCESS_ID,
                ThreadStatus::HAS_GIL,
                vec![make_frame("hot.py", "hot_func", 99)],
            )
        })
        .collect();

    // WHEN
    let (read_samples, _temp) = roundtrip(&samples, 1000, false);

    // THEN
    assert_samples_equal(&samples, &read_samples);
}

#[test]
fn test_multiple_samples_varying_stacks() {
    // GIVEN
    let samples: Vec<TestSample> = (0..20)
        .map(|i| {
            let depth = (i % 5) + 1;
            let frames: Vec<(&str, &str, i32)> = (0..depth)
                .map(|j| {
                    // Use static strings for frames
                    let filename = match j {
                        0 => "f0.py",
                        1 => "f1.py",
                        2 => "f2.py",
                        3 => "f3.py",
                        _ => "f4.py",
                    };
                    let funcname = match j {
                        0 => "func0",
                        1 => "func1",
                        2 => "func2",
                        3 => "func3",
                        _ => "func4",
                    };
                    (filename, funcname, j * 10 + i)
                })
                .collect();
            TestSample::new(1, TEST_PROCESS_ID, ThreadStatus::empty(), frames)
        })
        .collect();

    // WHEN
    let (read_samples, _temp) = roundtrip(&samples, 1000, false);

    // THEN
    assert_samples_equal(&samples, &read_samples);
}

#[test]
fn test_thread_ids_preserved() {
    // GIVEN
    let thread_ids: Vec<u64> = vec![1, 12345, 0x7FFF_1234_5678, 999_999];
    let samples: Vec<TestSample> = thread_ids
        .iter()
        .map(|&tid| {
            TestSample::new(
                tid,
                TEST_PROCESS_ID,
                ThreadStatus::empty(),
                vec![make_frame("t.py", "f", 10)],
            )
        })
        .collect();

    // WHEN
    let (read_samples, _temp) = roundtrip(&samples, 1000, false);

    // THEN
    assert_samples_equal(&samples, &read_samples);
}

#[test]
fn test_process_ids_preserved() {
    // GIVEN
    let process_ids: Vec<u32> = vec![1, 2, 5, 100];
    let samples: Vec<TestSample> = process_ids
        .iter()
        .map(|&process_id| {
            TestSample::new(
                1,
                process_id,
                ThreadStatus::empty(),
                vec![make_frame("i.py", "f", 10)],
            )
        })
        .collect();

    // WHEN
    let (read_samples, _temp) = roundtrip(&samples, 1000, false);

    // THEN
    assert_samples_equal(&samples, &read_samples);
}

#[test]
fn test_status_flags_preserved() {
    // GIVEN
    let statuses = vec![
        ThreadStatus::empty(),
        ThreadStatus::HAS_GIL,
        ThreadStatus::ON_CPU,
        ThreadStatus::UNKNOWN,
        ThreadStatus::GIL_REQUESTED,
        ThreadStatus::HAS_EXCEPTION,
        ThreadStatus::HAS_GIL | ThreadStatus::ON_CPU,
        ThreadStatus::HAS_GIL | ThreadStatus::HAS_EXCEPTION,
        ThreadStatus::HAS_GIL | ThreadStatus::ON_CPU | ThreadStatus::GIL_REQUESTED,
    ];
    let samples: Vec<TestSample> = statuses
        .iter()
        .enumerate()
        .map(|(i, &status)| {
            // Small test index won't exceed i32::MAX
            TestSample::new(
                1,
                TEST_PROCESS_ID,
                status,
                vec![make_frame("s.py", "f", 10 + i as i32)],
            )
        })
        .collect();

    // WHEN
    let (read_samples, _temp) = roundtrip(&samples, 1000, false);

    // THEN
    assert_samples_equal(&samples, &read_samples);
}

#[test]
fn test_multiple_threads_per_sample() {
    // GIVEN
    // Each sample has multiple threads - we write them as separate samples
    // since our API is per-thread
    let mut samples = Vec::new();
    for _ in 0..10 {
        samples.push(TestSample::new(
            1,
            TEST_PROCESS_ID,
            ThreadStatus::HAS_GIL,
            vec![make_frame("t1.py", "t1", 10)],
        ));
        samples.push(TestSample::new(
            2,
            TEST_PROCESS_ID,
            ThreadStatus::ON_CPU,
            vec![make_frame("t2.py", "t2", 20)],
        ));
        samples.push(TestSample::new(
            3,
            TEST_PROCESS_ID,
            ThreadStatus::empty(),
            vec![make_frame("t3.py", "t3", 30)],
        ));
    }

    // WHEN
    let (read_samples, _temp) = roundtrip(&samples, 1000, false);

    // THEN
    assert_samples_equal(&samples, &read_samples);
}

#[test]
fn test_multiple_processes_per_sample() {
    // GIVEN
    let mut samples = Vec::new();
    for _ in 0..5 {
        samples.push(TestSample::new(
            1,
            TEST_PROCESS_ID,
            ThreadStatus::empty(),
            vec![make_frame("p1.py", "p1", 10)],
        ));
        samples.push(TestSample::new(
            2,
            2,
            ThreadStatus::empty(),
            vec![make_frame("p2.py", "p2", 20)],
        ));
    }

    // WHEN
    let (read_samples, _temp) = roundtrip(&samples, 1000, false);

    // THEN
    assert_samples_equal(&samples, &read_samples);
}

#[test]
fn test_same_thread_id_different_processes() {
    // GIVEN
    // Same thread_id in different processes must be tracked separately
    let mut samples = Vec::new();
    for i in 0..20 {
        let process_id = (i % 2 + 1) as u32;
        let filename = if process_id == 1 {
            "process1.py"
        } else {
            "process2.py"
        };
        let funcname = if process_id == 1 { "func1" } else { "func2" };
        samples.push(TestSample::new(
            1, // Same thread_id
            process_id,
            ThreadStatus::empty(),
            vec![make_frame(filename, funcname, 10 + i)],
        ));
    }

    // WHEN
    let (read_samples, _temp) = roundtrip(&samples, 1000, false);

    // THEN
    assert_samples_equal(&samples, &read_samples);

    // Group by (process_id, thread_id) and verify
    let mut by_process: HashMap<u32, Vec<&TestSample>> = HashMap::new();
    for sample in &read_samples {
        by_process
            .entry(sample.process_id)
            .or_default()
            .push(sample);
    }
    assert_eq!(by_process.get(&1).map(std::vec::Vec::len), Some(10));
    assert_eq!(by_process.get(&2).map(std::vec::Vec::len), Some(10));
}

#[test]
fn test_deep_call_stack() {
    // GIVEN
    let depth = 100;
    let frames: Vec<(&str, &str, i32)> = (0..depth)
        .map(|i| {
            // Use a fixed set of filenames/funcnames
            let idx = i % 10;
            let filename = match idx {
                0 => "f0.py",
                1 => "f1.py",
                2 => "f2.py",
                3 => "f3.py",
                4 => "f4.py",
                5 => "f5.py",
                6 => "f6.py",
                7 => "f7.py",
                8 => "f8.py",
                _ => "f9.py",
            };
            let funcname = match idx {
                0 => "func0",
                1 => "func1",
                2 => "func2",
                3 => "func3",
                4 => "func4",
                5 => "func5",
                6 => "func6",
                7 => "func7",
                8 => "func8",
                _ => "func9",
            };
            (filename, funcname, i + 1)
        })
        .collect();
    let samples = vec![TestSample::new(
        1,
        TEST_PROCESS_ID,
        ThreadStatus::empty(),
        frames,
    )];

    // WHEN
    let (read_samples, _temp) = roundtrip(&samples, 1000, false);

    // THEN
    assert_samples_equal(&samples, &read_samples);
}

#[test]
fn test_line_numbers_preserved() {
    // GIVEN
    let linenos = [1, 100, 1000, 65535, 100_000, -1, -100];

    for &lineno in &linenos {
        // GIVEN
        let samples = vec![TestSample::new(
            1,
            TEST_PROCESS_ID,
            ThreadStatus::empty(),
            vec![make_frame("l.py", "f", lineno)],
        )];

        // WHEN
        let (read_samples, _temp) = roundtrip(&samples, 1000, false);

        // THEN
        assert_samples_equal(&samples, &read_samples);
    }
}

#[test]
fn test_zstd_compression_roundtrip() {
    // GIVEN
    let samples: Vec<TestSample> = (0..200)
        .map(|i| {
            let frames: Vec<(&str, &str, i32)> = (0..3)
                .map(|j| {
                    let filename = match j {
                        0 => "z0.py",
                        1 => "z1.py",
                        _ => "z2.py",
                    };
                    let funcname = match j {
                        0 => "zfunc0",
                        1 => "zfunc1",
                        _ => "zfunc2",
                    };
                    (filename, funcname, j * 10 + i + 1)
                })
                .collect();
            TestSample::new(1, TEST_PROCESS_ID, ThreadStatus::empty(), frames)
        })
        .collect();

    // WHEN
    let (read_samples, _temp) = roundtrip(&samples, 1000, true);

    // THEN
    assert_samples_equal(&samples, &read_samples);
}

#[test]
fn test_sample_interval_preserved() {
    // GIVEN
    let intervals = vec![100, 500, 1000, 5000, 10000];

    for interval in intervals {
        // GIVEN
        let samples = [TestSample::new(
            1,
            TEST_PROCESS_ID,
            ThreadStatus::empty(),
            vec![make_frame("i.py", "f", 1)],
        )];

        let temp_file = NamedTempFile::new().expect("Failed to create temp file");
        let path = temp_file.path().to_string_lossy().to_string();

        // WHEN
        let mut writer =
            ProfileWriter::create(&path, WriteOptions::no_compression()).expect("Failed to create");
        writer.set_python_version(3, 12, 0);
        writer.set_start_timestamp(1_000_000);
        writer.set_sample_interval(std::num::NonZeroU64::new(interval));
        writer
            .write_test_sample(
                native_thread_id(samples[0].thread_id),
                profile_process_id(samples[0].process_id),
                1_000_000,
                samples[0].status,
                &[("i.py", "f", 1)],
            )
            .expect("write profile sample");
        writer.finish().expect("Failed to finish");

        let reader = ProfileReader::open(&path).expect("Failed to open");

        // THEN
        assert_eq!(
            reader.sample_interval(),
            std::num::NonZeroU64::new(interval),
            "Sample interval {interval} should be preserved"
        );
    }
}

#[test]
fn test_unicode_filenames() {
    // GIVEN
    let filenames = vec![
        "/\u{043f}\u{0443}\u{0442}\u{044c}/\u{0444}\u{0430}\u{0439}\u{043b}.py",
        "/\u{8def}\u{5f84}/\u{6587}\u{4ef6}.py",
        "/\u{30d1}\u{30b9}/\u{30d5}\u{30a1}\u{30a4}\u{30eb}.py",
        "/chemin/caf\u{00e9}.py",
    ];

    for filename in filenames {
        // GIVEN
        let samples = vec![TestSample::new(
            1,
            TEST_PROCESS_ID,
            ThreadStatus::empty(),
            vec![(filename, "func", 1)],
        )];

        // WHEN
        let (read_samples, _temp) = roundtrip(&samples, 1000, false);

        // THEN
        assert_samples_equal(&samples, &read_samples);
    }
}

#[test]
fn test_unicode_funcnames() {
    // GIVEN
    let funcnames = vec![
        "\u{0444}\u{0443}\u{043d}\u{043a}\u{0446}\u{0438}\u{044f}",
        "\u{51fd}\u{6570}",
        "\u{95a2}\u{6570}",
        "funci\u{00f3}n",
    ];

    for funcname in funcnames {
        // GIVEN
        let samples = vec![TestSample::new(
            1,
            TEST_PROCESS_ID,
            ThreadStatus::empty(),
            vec![("test.py", funcname, 1)],
        )];

        // WHEN
        let (read_samples, _temp) = roundtrip(&samples, 1000, false);

        // THEN
        assert_samples_equal(&samples, &read_samples);
    }
}

#[test]
fn test_special_char_filenames() {
    // GIVEN
    let filenames = vec![
        "/path/with spaces/file.py",
        "/path/with\ttab/file.py",
        "/path/with'quote/file.py",
        "/path/with\"double/file.py",
        "/path/with\\backslash/file.py",
    ];

    for filename in filenames {
        // GIVEN
        let samples = vec![TestSample::new(
            1,
            TEST_PROCESS_ID,
            ThreadStatus::empty(),
            vec![(filename, "func", 1)],
        )];

        // WHEN
        let (read_samples, _temp) = roundtrip(&samples, 1000, false);

        // THEN
        assert_samples_equal(&samples, &read_samples);
    }
}

#[test]
fn test_special_funcnames() {
    // GIVEN
    let funcnames = vec![
        "<lambda>",
        "<listcomp>",
        "<genexpr>",
        "<module>",
        "__init__",
        "func.inner",
    ];

    for funcname in funcnames {
        // GIVEN
        let samples = vec![TestSample::new(
            1,
            TEST_PROCESS_ID,
            ThreadStatus::empty(),
            vec![("test.py", funcname, 1)],
        )];

        // WHEN
        let (read_samples, _temp) = roundtrip(&samples, 1000, false);

        // THEN
        assert_samples_equal(&samples, &read_samples);
    }
}

#[test]
fn test_long_filename() {
    // GIVEN
    let long_file = format!("/very/long/path/{}/file.py", "sub/".repeat(50));
    let samples = vec![TestSample::new(
        1,
        TEST_PROCESS_ID,
        ThreadStatus::empty(),
        vec![(&long_file, "func", 1)],
    )];

    // WHEN
    let (read_samples, _temp) = roundtrip(&samples, 1000, false);

    // THEN
    assert_samples_equal(&samples, &read_samples);
}

#[test]
fn test_long_funcname() {
    // GIVEN
    let long_func = format!("very_long_function_name_{}", "x".repeat(200));
    let samples = vec![TestSample::new(
        1,
        TEST_PROCESS_ID,
        ThreadStatus::empty(),
        vec![("test.py", &long_func, 1)],
    )];

    // WHEN
    let (read_samples, _temp) = roundtrip(&samples, 1000, false);

    // THEN
    assert_samples_equal(&samples, &read_samples);
}

#[test]
fn test_empty_funcname() {
    // GIVEN
    let samples = vec![TestSample::new(
        1,
        TEST_PROCESS_ID,
        ThreadStatus::empty(),
        vec![("test.py", "", 1)],
    )];

    // WHEN
    let (read_samples, _temp) = roundtrip(&samples, 1000, false);

    // THEN
    assert_samples_equal(&samples, &read_samples);
}

#[test]
fn test_large_sample_count() {
    // GIVEN
    let num = 5000;
    let samples: Vec<TestSample> = (0..num)
        .map(|i| {
            TestSample::new(
                1,
                TEST_PROCESS_ID,
                ThreadStatus::empty(),
                vec![("test.py", "func", (i % 100) + 1)],
            )
        })
        .collect();

    // WHEN
    let (read_samples, _temp) = roundtrip(&samples, 1000, true);

    // THEN
    assert_samples_equal(&samples, &read_samples);
}

#[test]
fn test_stack_full_encoding() {
    // GIVEN
    // First sample always uses FULL encoding
    let frames: Vec<(&str, &str, i32)> = (0..5)
        .map(|i| {
            let filename = match i {
                0 => "f0.py",
                1 => "f1.py",
                2 => "f2.py",
                3 => "f3.py",
                _ => "f4.py",
            };
            let funcname = match i {
                0 => "func0",
                1 => "func1",
                2 => "func2",
                3 => "func3",
                _ => "func4",
            };
            (filename, funcname, i + 1)
        })
        .collect();
    let samples = vec![TestSample::new(
        1,
        TEST_PROCESS_ID,
        ThreadStatus::empty(),
        frames,
    )];

    // WHEN
    let (read_samples, _temp) = roundtrip(&samples, 1000, false);

    // THEN
    assert_samples_equal(&samples, &read_samples);
}

#[test]
fn test_stack_repeat_encoding() {
    // GIVEN
    // Identical consecutive samples use RLE
    let samples: Vec<TestSample> = (0..1000)
        .map(|_| {
            TestSample::new(
                1,
                TEST_PROCESS_ID,
                ThreadStatus::empty(),
                vec![make_frame("repeat.py", "repeat_func", 42)],
            )
        })
        .collect();

    // WHEN
    let (read_samples, _temp) = roundtrip(&samples, 1000, false);

    // THEN
    assert_samples_equal(&samples, &read_samples);
}

#[test]
fn test_stack_suffix_encoding() {
    // GIVEN
    // Samples sharing suffix use SUFFIX encoding
    let samples: Vec<TestSample> = (0..10)
        .map(|i| {
            let mut frames: Vec<(&str, &str, i32)> = vec![];
            // New frame at top
            let new_filename = match i % 10 {
                0 => "new0.py",
                1 => "new1.py",
                2 => "new2.py",
                3 => "new3.py",
                4 => "new4.py",
                5 => "new5.py",
                6 => "new6.py",
                7 => "new7.py",
                8 => "new8.py",
                _ => "new9.py",
            };
            let new_funcname = match i % 10 {
                0 => "new0",
                1 => "new1",
                2 => "new2",
                3 => "new3",
                4 => "new4",
                5 => "new5",
                6 => "new6",
                7 => "new7",
                8 => "new8",
                _ => "new9",
            };
            frames.push((new_filename, new_funcname, i + 1));
            // Shared suffix
            for j in 0..5 {
                let filename = match j {
                    0 => "shared0.py",
                    1 => "shared1.py",
                    2 => "shared2.py",
                    3 => "shared3.py",
                    _ => "shared4.py",
                };
                let funcname = match j {
                    0 => "shared0",
                    1 => "shared1",
                    2 => "shared2",
                    3 => "shared3",
                    _ => "shared4",
                };
                frames.push((filename, funcname, j + 1));
            }
            TestSample::new(1, TEST_PROCESS_ID, ThreadStatus::empty(), frames)
        })
        .collect();

    // WHEN
    let (read_samples, _temp) = roundtrip(&samples, 1000, false);

    // THEN
    assert_samples_equal(&samples, &read_samples);
}

#[test]
fn test_stack_pop_push_encoding() {
    // GIVEN
    // Samples with pop+push pattern
    let base_frame = make_frame("base.py", "base", 10);

    let samples = vec![
        // Initial stack
        TestSample::new(1, TEST_PROCESS_ID, ThreadStatus::empty(), vec![base_frame]),
        // Call deeper
        TestSample::new(
            1,
            TEST_PROCESS_ID,
            ThreadStatus::empty(),
            vec![make_frame("call1.py", "call1", 20), base_frame],
        ),
        // Call even deeper
        TestSample::new(
            1,
            TEST_PROCESS_ID,
            ThreadStatus::empty(),
            vec![
                make_frame("call2.py", "call2", 30),
                make_frame("call1.py", "call1", 20),
                base_frame,
            ],
        ),
        // Return (pop + push different)
        TestSample::new(
            1,
            TEST_PROCESS_ID,
            ThreadStatus::empty(),
            vec![make_frame("call1.py", "call1", 25), base_frame],
        ),
        // Return to base
        TestSample::new(1, TEST_PROCESS_ID, ThreadStatus::empty(), vec![base_frame]),
    ];

    // WHEN
    let (read_samples, _temp) = roundtrip(&samples, 1000, false);

    // THEN
    assert_samples_equal(&samples, &read_samples);
}

#[test]
fn test_mixed_encodings() {
    // GIVEN
    let mut samples = Vec::new();

    // Some repeated samples (RLE)
    for _ in 0..20 {
        samples.push(TestSample::new(
            1,
            TEST_PROCESS_ID,
            ThreadStatus::empty(),
            vec![make_frame("hot.py", "hot", 1)],
        ));
    }

    // Some varying samples (FULL/SUFFIX/POP_PUSH)
    for i in 0..20 {
        let filename = match i % 5 {
            0 => "vary0.py",
            1 => "vary1.py",
            2 => "vary2.py",
            3 => "vary3.py",
            _ => "vary4.py",
        };
        let funcname = match i % 5 {
            0 => "vary0",
            1 => "vary1",
            2 => "vary2",
            3 => "vary3",
            _ => "vary4",
        };
        samples.push(TestSample::new(
            1,
            TEST_PROCESS_ID,
            ThreadStatus::empty(),
            vec![(filename, funcname, i + 1)],
        ));
    }

    // More repeated
    for _ in 0..20 {
        samples.push(TestSample::new(
            1,
            TEST_PROCESS_ID,
            ThreadStatus::empty(),
            vec![make_frame("hot.py", "hot", 1)],
        ));
    }

    // WHEN
    let (read_samples, _temp) = roundtrip(&samples, 1000, false);

    // THEN
    assert_samples_equal(&samples, &read_samples);
}

#[test]
fn test_alternating_threads_status_changes() {
    // GIVEN
    let mut samples = Vec::new();
    for i in 0..50 {
        let status1 = if i % 2 == 0 {
            ThreadStatus::HAS_GIL
        } else {
            ThreadStatus::empty()
        };
        let status2 = if i % 3 == 0 {
            ThreadStatus::ON_CPU
        } else {
            ThreadStatus::HAS_GIL
        };
        samples.push(TestSample::new(
            1,
            TEST_PROCESS_ID,
            status1,
            vec![make_frame("t1.py", "t1", 10)],
        ));
        samples.push(TestSample::new(
            2,
            TEST_PROCESS_ID,
            status2,
            vec![make_frame("t2.py", "t2", 20)],
        ));
    }

    // WHEN
    let (read_samples, _temp) = roundtrip(&samples, 1000, false);

    // THEN
    assert_samples_equal(&samples, &read_samples);
}

#[test]
fn test_random_samples_stress() {
    // GIVEN Random samples using pseudo-random generator
    let seed = 42u64;
    let filenames = [
        "file0.py", "file1.py", "file2.py", "file3.py", "file4.py", "file5.py", "file6.py",
        "file7.py", "file8.py", "file9.py",
    ];
    let funcnames = [
        "func0", "func1", "func2", "func3", "func4", "func5", "func6", "func7", "func8", "func9",
    ];
    let statuses = [
        ThreadStatus::empty(),
        ThreadStatus::HAS_GIL,
        ThreadStatus::ON_CPU,
        ThreadStatus::HAS_GIL | ThreadStatus::ON_CPU,
        ThreadStatus::HAS_EXCEPTION,
    ];

    let mut samples = Vec::new();
    for i in 0..1000 {
        let r = pseudo_random(seed, i);
        let tid = (r % 50) + 1;
        let process_id = ((r >> 8) % 10) as u32 + 1;
        // 64-bit platform: u64 fits in usize
        let status = statuses[(r as usize >> 16) % statuses.len()];
        let depth = ((r >> 24) % 10) + 1;

        let frames: Vec<(&str, &str, i32)> = (0..depth)
            .map(|j| {
                // 64-bit platform: u64 fits in usize
                let r2 = pseudo_random(seed + r, j as usize);
                // 64-bit platform: u64 fits in usize
                let filename = filenames[(r2 as usize) % filenames.len()];
                // 64-bit platform: u64 fits in usize
                let funcname = funcnames[(r2 as usize >> 8) % funcnames.len()];
                let lineno = ((r2 >> 16) % 5000) as i32 + 1;
                (filename, funcname, lineno)
            })
            .collect();

        samples.push(TestSample::new(tid, process_id, status, frames));
    }

    // WHEN
    let (read_samples, _temp) = roundtrip(&samples, 1000, true);

    // THEN
    assert_samples_equal(&samples, &read_samples);
}

#[test]
fn test_rle_stress() {
    // GIVEN Samples with repeated stacks using pseudo-random selection
    let seed = 123u64;

    // Create a few distinct stacks
    let stacks: Vec<Vec<(&str, &str, i32)>> = vec![
        vec![("rle0.py", "rle0", 0)],
        vec![("rle0.py", "rle0", 0), ("rle1.py", "rle1", 10)],
        vec![
            ("rle0.py", "rle0", 0),
            ("rle1.py", "rle1", 10),
            ("rle2.py", "rle2", 20),
        ],
        vec![
            ("rle0.py", "rle0", 0),
            ("rle1.py", "rle1", 10),
            ("rle2.py", "rle2", 20),
            ("rle3.py", "rle3", 30),
        ],
        vec![
            ("rle0.py", "rle0", 0),
            ("rle1.py", "rle1", 10),
            ("rle2.py", "rle2", 20),
            ("rle3.py", "rle3", 30),
            ("rle4.py", "rle4", 40),
        ],
    ];

    // Generate samples with repeated stacks
    let mut samples = Vec::new();
    for i in 0..100 {
        let r = pseudo_random(seed, i);
        // 64-bit platform: u64 fits in usize
        let stack = &stacks[(r as usize) % stacks.len()];
        let repeat = ((r >> 8) % 50) + 1;
        for _ in 0..repeat {
            samples.push(TestSample::new(
                1,
                TEST_PROCESS_ID,
                ThreadStatus::empty(),
                stack.clone(),
            ));
        }
    }

    // WHEN
    let (read_samples, _temp) = roundtrip(&samples, 1000, false);

    // THEN
    assert_samples_equal(&samples, &read_samples);
}

#[test]
fn test_multi_thread_stress() {
    // GIVEN Multi-threaded samples using pseudo-random selection
    let seed = 456u64;
    let thread_ids: Vec<u64> = (1..20).collect();

    let mut samples = Vec::new();
    for i in 0..300 {
        let r = pseudo_random(seed, i);
        // 64-bit platform: u64 fits in usize
        let num_threads = ((r % 5) + 1) as usize;

        for j in 0..num_threads {
            let r2 = pseudo_random(seed + r, j);
            // 64-bit platform: u64 fits in usize
            let tid = thread_ids[(r2 as usize) % thread_ids.len()];
            #[allow(clippy::manual_is_multiple_of)]
            let status = if r2 % 3 == 0 {
                ThreadStatus::HAS_GIL
            } else if r2 % 3 == 1 {
                ThreadStatus::ON_CPU
            } else {
                ThreadStatus::empty()
            };
            let depth = ((r2 >> 8) % 5) + 1;

            // Small test indices won't exceed i32::MAX
            let frames: Vec<(&str, &str, i32)> = (0..depth)
                .map(|k| get_test_frame(k as usize, i as i32 + k as i32))
                .collect();

            samples.push(TestSample::new(tid, TEST_PROCESS_ID, status, frames));
        }
    }

    // WHEN
    let (read_samples, _temp) = roundtrip(&samples, 1000, true);

    // THEN
    assert_samples_equal(&samples, &read_samples);
}

#[test]
fn test_read_v3_profile_from_release_base() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/profile-v3-base.bin"
    );
    let bytes = std::fs::read(path).expect("read checked-in profile fixture");
    assert_release_base_header(&bytes);

    let reader = ProfileReader::open(path).expect("read release-base profile");
    assert_release_base_metadata(&reader);
    assert_release_base_samples(&reader);
    assert_release_base_frames(&reader);
}

fn assert_release_base_header(bytes: &[u8]) {
    assert_eq!(bytes.len(), 200);
    assert_eq!(
        u32::from_le_bytes(bytes[0..4].try_into().unwrap()),
        0x5441_4348
    );
    assert_eq!(u32::from_le_bytes(bytes[4..8].try_into().unwrap()), 3);
}

fn assert_release_base_metadata(reader: &ProfileReader) {
    assert_eq!(reader.python_version(), (3, 14, 7));
    assert_eq!(reader.start_timestamp(), 1_700_000_000_000_000);
    assert_eq!(
        reader.sample_interval().map(std::num::NonZeroU64::get),
        Some(1_000)
    );
    assert_eq!(reader.sample_count(), 2);
    assert_eq!(reader.stats().compression, "none");
}

fn assert_release_base_samples(reader: &ProfileReader) {
    let mut samples = Vec::new();
    let mut cursor = reader.samples().expect("open release-base samples");
    while let Some(sample) = cursor.next_sample() {
        samples.push(sample.expect("decode release-base sample").to_owned());
    }
    assert_eq!(samples.len(), 2);
    assert_eq!(samples[0].thread_id, native_thread_id(101));
    assert_eq!(samples[0].process_id, profile_process_id(77));
    assert_eq!(samples[0].timestamp_us, 1_700_000_000_001_000);
    assert_eq!(
        samples[0].status,
        ThreadStatus::HAS_GIL | ThreadStatus::ON_CPU
    );
    assert_eq!(&*samples[0].frames, &[0, 1]);
    assert_eq!(samples[1].timestamp_us, 1_700_000_000_002_000);
    assert_eq!(
        samples[1].status,
        ThreadStatus::HAS_EXCEPTION | ThreadStatus::IN_GC
    );
    assert_eq!(&*samples[1].frames, &[0, 1]);
}

fn assert_release_base_frames(reader: &ProfileReader) {
    let python = reader.resolve(0).expect("resolve Python frame");
    assert_eq!(python.kind, FrameKind::Python);
    assert_eq!(python.file_name, "/srv/app.py");
    assert_eq!(python.func_name, "work");
    assert_eq!(python.line, 42);
    assert_eq!(python.end_line, Some(44));
    assert_eq!(python.column, Some(4));
    assert_eq!(python.end_column, Some(19));
    assert_eq!(python.opcode, Some(7));

    let native = reader.resolve(1).expect("resolve native frame");
    assert_eq!(native.kind, FrameKind::Native);
    assert_eq!(native.file_name, "/usr/lib/libexample.so");
    assert_eq!(native.func_name, "native_leaf");
    assert_eq!(native.line, 9);
}

#[test]
fn test_read_uncompressed_profile() {
    // GIVEN
    let samples: Vec<TestSample> = (0..50)
        .map(|i| {
            TestSample::new(
                1,
                TEST_PROCESS_ID,
                ThreadStatus::HAS_GIL,
                vec![make_frame("uncomp.py", "func", i)],
            )
        })
        .collect();

    // WHEN
    let (read_samples, temp) = roundtrip(&samples, 1000, false);

    // THEN
    assert_samples_equal(&samples, &read_samples);

    // Verify compression type
    let reader = ProfileReader::open(temp.path()).expect("Failed to open");
    assert_eq!(reader.stats().compression, "none");
}

#[test]
fn test_read_compressed_profile() {
    // GIVEN
    let samples: Vec<TestSample> = (0..50)
        .map(|i| {
            TestSample::new(
                1,
                TEST_PROCESS_ID,
                ThreadStatus::HAS_GIL,
                vec![make_frame("comp.py", "func", i)],
            )
        })
        .collect();

    // WHEN
    let (read_samples, temp) = roundtrip(&samples, 1000, true);

    // THEN
    assert_samples_equal(&samples, &read_samples);

    // Verify compression type
    let reader = ProfileReader::open(temp.path()).expect("Failed to open");
    assert_eq!(reader.stats().compression, "zstd");
}

#[test]
fn test_timestamp_preservation() {
    // GIVEN
    let temp_file = NamedTempFile::new().expect("Failed to create temp file");
    let path = temp_file.path().to_string_lossy().to_string();

    let timestamps = vec![1_000_000u64, 2_000_000, 3_000_000];

    // WHEN
    let mut writer =
        ProfileWriter::create(&path, WriteOptions::no_compression()).expect("Failed to create");
    writer.set_python_version(3, 12, 0);
    writer.set_start_timestamp(1_000_000);
    writer.set_sample_interval(std::num::NonZeroU64::new(1000));

    for ts in &timestamps {
        writer
            .write_test_sample(
                native_thread_id(1),
                profile_process_id(TEST_PROCESS_ID),
                *ts,
                ThreadStatus::empty(),
                &[("test.py", "func", 10)],
            )
            .expect("write profile sample");
    }
    writer.finish().expect("Failed to finish");

    let reader = ProfileReader::open(&path).expect("Failed to open");
    let mut read_timestamps = Vec::new();
    let mut cursor = reader.samples().expect("open sample stream");
    while let Some(Ok(sample)) = cursor.next_sample() {
        read_timestamps.push(sample.timestamp_us);
    }

    // THEN
    assert_eq!(timestamps, read_timestamps);
}

#[test]
fn test_timestamp_preservation_with_rle() {
    // GIVEN
    let temp_file = NamedTempFile::new().expect("Failed to create temp file");
    let path = temp_file.path().to_string_lossy().to_string();

    // Identical samples (triggers RLE) with different timestamps
    let mut writer =
        ProfileWriter::create(&path, WriteOptions::no_compression()).expect("Failed to create");
    writer.set_python_version(3, 12, 0);
    writer.set_start_timestamp(1_000_000);
    writer.set_sample_interval(std::num::NonZeroU64::new(100));

    let mut expected_timestamps = Vec::new();

    // WHEN
    for i in 0..50 {
        let ts = 1_000_000u64 + i * 100;
        expected_timestamps.push(ts);
        writer
            .write_test_sample(
                native_thread_id(1),
                profile_process_id(TEST_PROCESS_ID),
                ts,
                ThreadStatus::empty(),
                &[("rle.py", "rle_func", 42)],
            )
            .expect("write profile sample");
    }
    writer.finish().expect("Failed to finish");

    let reader = ProfileReader::open(&path).expect("Failed to open");
    let mut read_timestamps = Vec::new();
    let mut cursor = reader.samples().expect("open sample stream");
    while let Some(Ok(sample)) = cursor.next_sample() {
        read_timestamps.push(sample.timestamp_us);
    }

    // THEN
    assert_eq!(expected_timestamps, read_timestamps);
}

#[test]
fn test_reader_start_timestamp_accessor() {
    // GIVEN A profile file with specific start timestamp
    let temp_file = NamedTempFile::new().expect("Failed to create temp file");
    let path = temp_file.path().to_string_lossy().to_string();

    let mut writer =
        ProfileWriter::create(&path, WriteOptions::no_compression()).expect("Failed to create");
    writer.set_python_version(3, 13, 0);
    writer.set_start_timestamp(5_000_000);
    writer.set_sample_interval(std::num::NonZeroU64::new(500));
    writer
        .write_test_sample(
            native_thread_id(1),
            profile_process_id(TEST_PROCESS_ID),
            5_000_000,
            ThreadStatus::empty(),
            &[("t.py", "f", 1)],
        )
        .expect("write profile sample");
    writer.finish().expect("Failed to finish");

    // WHEN: We access start_timestamp
    let reader = ProfileReader::open(&path).expect("Failed to open");

    // THEN: The value matches what we set
    assert_eq!(reader.start_timestamp(), 5_000_000);
}

#[test]
fn test_reader_sample_interval_accessor() {
    // GIVEN A profile file with specific sample interval
    let temp_file = NamedTempFile::new().expect("Failed to create temp file");
    let path = temp_file.path().to_string_lossy().to_string();

    let mut writer =
        ProfileWriter::create(&path, WriteOptions::no_compression()).expect("Failed to create");
    writer.set_python_version(3, 13, 0);
    writer.set_start_timestamp(1_000_000);
    writer.set_sample_interval(std::num::NonZeroU64::new(2500));
    writer
        .write_test_sample(
            native_thread_id(1),
            profile_process_id(TEST_PROCESS_ID),
            1_000_000,
            ThreadStatus::empty(),
            &[("t.py", "f", 1)],
        )
        .expect("write profile sample");
    writer.finish().expect("Failed to finish");

    // WHEN: We access sample_interval
    let reader = ProfileReader::open(&path).expect("Failed to open");

    // THEN: The value matches what we set
    assert_eq!(reader.sample_interval(), std::num::NonZeroU64::new(2500));
}

#[test]
fn reader_reports_missing_sample_interval() {
    let temp_file = NamedTempFile::new().expect("Failed to create temp file");
    let path = temp_file.path().to_string_lossy().to_string();
    let writer =
        ProfileWriter::create(&path, WriteOptions::no_compression()).expect("Failed to create");
    writer.finish().expect("Failed to finish");

    let reader = ProfileReader::open(&path).expect("Failed to open");
    assert_eq!(reader.sample_interval(), None);
}

#[test]
fn test_reader_strings_accessor() {
    // GIVEN
    let samples = vec![TestSample::new(
        1,
        TEST_PROCESS_ID,
        ThreadStatus::empty(),
        vec![
            make_frame("unique_file.py", "unique_func", 1),
            make_frame("another_file.py", "another_func", 2),
        ],
    )];
    let (_read_samples, temp) = roundtrip(&samples, 1000, false);

    // WHEN
    let reader = ProfileReader::open(temp.path()).expect("Failed to open");
    let strings = reader.strings();

    // THEN
    assert!(strings.iter().any(|s| s == "unique_file.py"));
    assert!(strings.iter().any(|s| s == "unique_func"));
    assert!(strings.iter().any(|s| s == "another_file.py"));
    assert!(strings.iter().any(|s| s == "another_func"));
}

#[test]
fn test_reader_frames_accessor() {
    // GIVEN
    let samples = vec![TestSample::new(
        1,
        TEST_PROCESS_ID,
        ThreadStatus::empty(),
        vec![
            make_frame("f1.py", "func1", 10),
            make_frame("f2.py", "func2", 20),
            make_frame("f3.py", "func3", 30),
        ],
    )];
    let (_read_samples, temp) = roundtrip(&samples, 1000, false);

    // WHEN
    let reader = ProfileReader::open(temp.path()).expect("Failed to open");
    let frames = reader.frames();

    // THEN
    assert_eq!(frames.len(), 3);
}

#[test]
fn test_reader_sample_count_accessor() {
    // GIVEN
    let samples: Vec<TestSample> = (0..25)
        .map(|i| {
            TestSample::new(
                1,
                TEST_PROCESS_ID,
                ThreadStatus::empty(),
                vec![make_frame("t.py", "f", i)],
            )
        })
        .collect();
    let (_read_samples, temp) = roundtrip(&samples, 1000, false);

    // WHEN
    let reader = ProfileReader::open(temp.path()).expect("Failed to open");

    // THEN
    assert_eq!(reader.sample_count(), 25);
}

#[test]
fn test_reader_stats() {
    // GIVEN
    let samples = vec![
        TestSample::new(
            1,
            TEST_PROCESS_ID,
            ThreadStatus::empty(),
            vec![make_frame("a.py", "a", 1)],
        ),
        TestSample::new(
            2,
            TEST_PROCESS_ID,
            ThreadStatus::empty(),
            vec![make_frame("b.py", "b", 2)],
        ),
    ];
    let (_read_samples, temp) = roundtrip(&samples, 1000, false);

    // WHEN
    let reader = ProfileReader::open(temp.path()).expect("Failed to open");
    let stats = reader.stats();

    // THEN
    assert!(stats.file_size > 0);
    assert_eq!(stats.sample_count, 2);
    assert_eq!(stats.thread_count, 2);
    assert!(stats.string_count >= 4, "At least filenames and funcnames");
    assert_eq!(stats.frame_count, 2);
    assert!(stats.sample_data_size > 0);
    assert_eq!(stats.compression, "none");
}

#[test]
fn test_error_invalid_file_path() {
    // GIVEN A non-existent file path
    let path = "/nonexistent/path/to/profile.bin";

    // WHEN: We try to open it
    let result = ProfileReader::open(path);

    // THEN: An appropriate error is returned
    assert!(result.is_err(), "Should fail for non-existent path");
}

#[test]
fn test_error_empty_file() {
    // GIVEN An empty file
    let temp_file = NamedTempFile::new().expect("Failed to create temp file");
    let path = temp_file.path().to_string_lossy().to_string();
    // File is empty by default

    // WHEN: We try to open it
    let result = ProfileReader::open(&path);

    // THEN: An error is returned (can't read header)
    assert!(result.is_err(), "Should fail for empty file");
}

#[test]
fn test_error_invalid_magic_bytes() {
    // GIVEN A file with invalid magic bytes
    let temp_file = NamedTempFile::new().expect("Failed to create temp file");
    let path = temp_file.path().to_string_lossy().to_string();
    std::fs::write(&path, b"NOT_A_PROFILE_FILE_AT_ALL").expect("Failed to write");

    // WHEN: We try to open it
    let result = ProfileReader::open(&path);

    // THEN: An error is returned for invalid magic
    assert!(result.is_err(), "Should fail for invalid magic bytes");
}

#[test]
fn test_error_truncated_header() {
    // GIVEN A file with partial header (only magic bytes)
    let temp_file = NamedTempFile::new().expect("Failed to create temp file");
    let path = temp_file.path().to_string_lossy().to_string();
    // Write valid magic but incomplete header
    std::fs::write(&path, b"TACH").expect("Failed to write");

    // WHEN: We try to open it
    let result = ProfileReader::open(&path);

    // THEN: An error is returned for truncated header
    assert!(result.is_err(), "Should fail for truncated header");
}

#[test]
fn test_error_truncated_file() {
    // GIVEN A valid profile file that gets truncated
    let temp_file = NamedTempFile::new().expect("Failed to create temp file");
    let path = temp_file.path().to_string_lossy().to_string();

    // First create a valid profile
    {
        let mut writer = ProfileWriter::create(&path, WriteOptions::no_compression())
            .expect("Failed to create writer");
        writer.set_python_version(3, 13, 0);
        writer.set_start_timestamp(1_000_000);
        writer.set_sample_interval(std::num::NonZeroU64::new(1000));
        for i in 0..100 {
            // Small test index fits in i32
            let lineno = i as i32;
            writer
                .write_test_sample(
                    native_thread_id(1),
                    profile_process_id(TEST_PROCESS_ID),
                    1_000_000 + i * 1000,
                    ThreadStatus::empty(),
                    &[("test.py", "func", lineno)],
                )
                .expect("write profile sample");
        }
        writer.finish().expect("Failed to finish");
    }

    // Read the file and truncate it
    let data = std::fs::read(&path).expect("Failed to read");
    let truncated_len = data.len() / 2; // Cut file in half
    std::fs::write(&path, &data[..truncated_len]).expect("Failed to write truncated");

    // WHEN: We try to open the truncated file
    let result = ProfileReader::open(&path);

    // THEN: An error is returned (footer missing or data corrupted)
    assert!(result.is_err(), "Should fail for truncated file");
}

#[test]
fn test_boundary_empty_profile() {
    // GIVEN A profile with zero samples
    let temp_file = NamedTempFile::new().expect("Failed to create temp file");
    let path = temp_file.path().to_string_lossy().to_string();

    let mut writer = ProfileWriter::create(&path, WriteOptions::no_compression())
        .expect("Failed to create writer");
    writer.set_python_version(3, 13, 0);
    writer.set_start_timestamp(1_000_000);
    writer.set_sample_interval(std::num::NonZeroU64::new(1000));
    // Write NO samples
    writer.finish().expect("Failed to finish");

    // WHEN: We read the empty profile
    let reader = ProfileReader::open(&path).expect("Failed to open");

    // THEN: It should be valid but empty
    assert_eq!(reader.sample_count(), 0);
    assert_eq!(reader.stats().thread_count, 0);
    let mut cursor = reader.samples().expect("open sample stream");
    assert!(cursor.next_sample().is_none());
}

#[test]
fn test_boundary_max_line_number() {
    // GIVEN A sample with maximum i32 line number
    let samples = vec![TestSample::new(
        1,
        TEST_PROCESS_ID,
        ThreadStatus::empty(),
        vec![make_frame("test.py", "func", i32::MAX)],
    )];

    // WHEN: We round-trip
    let (read_samples, _temp) = roundtrip(&samples, 1000, false);

    // THEN: Max line number is preserved
    assert_eq!(read_samples[0].frames[0].2, i32::MAX);
}

#[test]
fn test_boundary_min_line_number() {
    // GIVEN A sample with minimum i32 line number
    let samples = vec![TestSample::new(
        1,
        TEST_PROCESS_ID,
        ThreadStatus::empty(),
        vec![make_frame("test.py", "func", i32::MIN)],
    )];

    // WHEN: We round-trip
    let (read_samples, _temp) = roundtrip(&samples, 1000, false);

    // THEN: Min line number is preserved
    assert_eq!(read_samples[0].frames[0].2, i32::MIN);
}

#[test]
fn test_boundary_large_thread_id() {
    // GIVEN A sample with large thread ID
    let large_tid = 0x7FFF_FFFF_FFFF_FFFFu64;
    let samples = vec![TestSample::new(
        large_tid,
        TEST_PROCESS_ID,
        ThreadStatus::empty(),
        vec![make_frame("test.py", "func", 1)],
    )];

    // WHEN: We round-trip
    let (read_samples, _temp) = roundtrip(&samples, 1000, false);

    // THEN: Large thread ID is preserved
    assert_eq!(read_samples[0].thread_id, large_tid);
}

#[test]
fn test_boundary_all_status_flags() {
    // GIVEN A sample with all status flags set
    let all_flags = ThreadStatus::HAS_GIL
        | ThreadStatus::ON_CPU
        | ThreadStatus::GIL_REQUESTED
        | ThreadStatus::HAS_EXCEPTION
        | ThreadStatus::UNKNOWN;
    let samples = vec![TestSample::new(
        1,
        TEST_PROCESS_ID,
        all_flags,
        vec![make_frame("test.py", "func", 1)],
    )];

    // WHEN: We round-trip
    let (read_samples, _temp) = roundtrip(&samples, 1000, false);

    // THEN: All flags are preserved
    assert_eq!(read_samples[0].status, all_flags);
}

#[test]
fn test_boundary_very_long_strings() {
    // GIVEN A sample with very long filename and function name
    let long_filename = format!("/very/long/path/{}/file.py", "subdir/".repeat(100));
    let long_funcname = format!("very_long_function_name_{}", "x".repeat(500));
    let samples = vec![TestSample::new(
        1,
        TEST_PROCESS_ID,
        ThreadStatus::empty(),
        vec![(long_filename.as_str(), long_funcname.as_str(), 1)],
    )];

    // WHEN: We round-trip
    let (read_samples, _temp) = roundtrip(&samples, 1000, false);

    // THEN: Long strings are preserved
    assert_eq!(read_samples[0].frames[0].0, long_filename);
    assert_eq!(read_samples[0].frames[0].1, long_funcname);
}

#[test]
fn test_boundary_empty_strings() {
    // GIVEN A sample with empty filename and function name
    let samples = vec![TestSample::new(
        1,
        TEST_PROCESS_ID,
        ThreadStatus::empty(),
        vec![("", "", 1)],
    )];

    // WHEN: We round-trip
    let (read_samples, _temp) = roundtrip(&samples, 1000, false);

    // THEN: Empty strings are preserved
    assert_eq!(read_samples[0].frames[0].0, "");
    assert_eq!(read_samples[0].frames[0].1, "");
}

#[test]
fn test_boundary_single_frame_zero_depth() {
    // GIVEN A sample with a single frame (minimum valid depth)
    let samples = vec![TestSample::new(
        1,
        TEST_PROCESS_ID,
        ThreadStatus::empty(),
        vec![make_frame("single.py", "single", 1)],
    )];

    // WHEN: We round-trip
    let (read_samples, _temp) = roundtrip(&samples, 1000, false);

    // THEN: Single frame is preserved
    assert_eq!(read_samples[0].frames.len(), 1);
    assert_eq!(read_samples[0].frames[0].1, "single");
}

#[test]
fn test_native_frame_kind_roundtrips_correctly() {
    // GIVEN: A profile with both Python and Native frames
    let temp_file = NamedTempFile::new().expect("create temp file");
    let path = temp_file.path().to_string_lossy().to_string();

    let mut writer =
        ProfileWriter::create(&path, WriteOptions::no_compression()).expect("create writer");
    writer.set_python_version(3, 12, 0);
    writer.set_start_timestamp(1_000_000);
    writer.set_sample_interval(std::num::NonZeroU64::new(1000));

    // Intern a Python frame and a Native frame
    let pos = ProfileFramePosition {
        lineno: 10,
        end_lineno: 0,
        column: 0,
        end_column: 0,
        opcode: None,
    };
    let python_idx = writer
        .intern_frame_with_position("test.py", "python_func", pos)
        .expect("intern profile entry");
    let native_idx = writer
        .intern_native_frame_with_position("libfoo.so", "native_func", pos)
        .expect("intern profile entry");

    // Write a sample containing both
    writer
        .write_sample_raw(
            native_thread_id(1),
            profile_process_id(TEST_PROCESS_ID),
            1_000_000,
            ThreadStatus::empty(),
            &[python_idx, native_idx],
        )
        .expect("write profile sample");
    writer.finish().expect("finish writing");

    // WHEN: We read back
    let reader = ProfileReader::open(&path).expect("open reader");
    let mut cursor = reader.samples().expect("open sample stream");
    let sample = cursor
        .next_sample()
        .expect("sample record")
        .expect("read sample");

    // THEN: Frame kinds are preserved
    let python_frame = reader
        .frames()
        .get(sample.frames[0] as usize)
        .expect("python frame");
    assert_eq!(
        python_frame.kind,
        FrameKind::Python,
        "First frame should be Python"
    );

    let native_frame = reader
        .frames()
        .get(sample.frames[1] as usize)
        .expect("native frame");
    assert_eq!(
        native_frame.kind,
        FrameKind::Native,
        "Second frame should be Native"
    );
}

#[test]
fn test_same_name_different_kind_interned_separately() {
    // GIVEN: Two frames with identical file/func/position but different FrameKind
    let temp_file = NamedTempFile::new().expect("create temp file");
    let path = temp_file.path().to_string_lossy().to_string();

    let mut writer =
        ProfileWriter::create(&path, WriteOptions::no_compression()).expect("create writer");
    writer.set_python_version(3, 12, 0);
    writer.set_start_timestamp(1_000_000);
    writer.set_sample_interval(std::num::NonZeroU64::new(1000));

    let pos = ProfileFramePosition {
        lineno: 42,
        end_lineno: 0,
        column: 0,
        end_column: 0,
        opcode: None,
    };

    // Intern the same file/func/position as Python and as Native
    let python_idx = writer
        .intern_frame_with_position("shared.py", "func", pos)
        .expect("intern profile entry");
    let native_idx = writer
        .intern_native_frame_with_position("shared.py", "func", pos)
        .expect("intern profile entry");

    // THEN: They must produce different intern indices
    assert_ne!(
        python_idx, native_idx,
        "Python and Native frames with same metadata must have different intern indices"
    );

    // Write both and verify the roundtrip
    writer
        .write_sample_raw(
            native_thread_id(1),
            profile_process_id(TEST_PROCESS_ID),
            1_000_000,
            ThreadStatus::empty(),
            &[python_idx, native_idx],
        )
        .expect("write profile sample");
    writer.finish().expect("finish writing");

    let reader = ProfileReader::open(&path).expect("open reader");
    let mut cursor = reader.samples().expect("open sample stream");
    let sample = cursor
        .next_sample()
        .expect("sample record")
        .expect("read sample");

    let f0 = reader
        .frames()
        .get(sample.frames[0] as usize)
        .expect("frame 0");
    let f1 = reader
        .frames()
        .get(sample.frames[1] as usize)
        .expect("frame 1");
    assert_eq!(f0.kind, FrameKind::Python);
    assert_eq!(f1.kind, FrameKind::Native);
}
