//! Integration tests for collector implementations.
//!
//! These tests verify that collectors correctly process frame data and produce
//! valid output in their respective formats (Flamegraph SVG, Binary, Gecko JSON,
//! Speedscope JSON).

use std::rc::Rc;

use tempfile::NamedTempFile;

use chronon::python::stack::ThreadStatus;
use chronon::types::{FrameInfo, FrameList, LocationInfo};
use chronon_formats::collectors::binary_format::{LendingIterator, ProfileReader};
use chronon_formats::collectors::{
    BinaryCollector, ChrometraceCollector, Collector, FlamegraphCollector, GeckoCollector,
    GeckoOptions, SpeedscopeCollector, StackCollapseCollector,
};

/// Read a file and parse it as JSON.
fn read_json_file(path: &str) -> serde_json::Value {
    let content = std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("Failed to read file '{path}': {e}"));
    serde_json::from_str(&content).unwrap_or_else(|e| {
        panic!(
            "Failed to parse JSON: {}\nContent preview: {}",
            e,
            &content[..content.len().min(500)]
        )
    })
}

/// Create a test `FrameInfo` with the given parameters.
fn make_frame(func: &str, file: &str, lineno: i32) -> FrameInfo {
    FrameInfo::new(
        file,
        LocationInfo {
            lineno,
            end_lineno: lineno,
            column: 0,
            end_column: 0,
        },
        func,
        None,
        false,
    )
}

/// Create a `FrameList` from a slice of frames.
fn make_frame_list(frames: &[FrameInfo]) -> FrameList {
    FrameList::owned(frames.to_vec())
}

/// Create a `FrameList` with fresh frames and cached tail (simulating cache hit).
fn make_chain_frame_list(
    fresh: Vec<FrameInfo>,
    cached: Vec<FrameInfo>,
    cached_start_idx: usize,
) -> FrameList {
    FrameList::chain(fresh, Rc::new(cached), cached_start_idx)
}

/// Create a temp file and return its path as a String.
fn temp_output_path() -> (NamedTempFile, String) {
    let temp_file = NamedTempFile::new().expect("Failed to create temp file");
    let path = temp_file.path().to_string_lossy().to_string();
    (temp_file, path)
}

// Hybrid frame helpers - only available on Linux/macOS with native feature
#[cfg(all(feature = "native", any(target_os = "linux", target_os = "macos")))]
use chronon::{HybridFrame, HybridStack, NativeFrame, NativeSymbol};

#[cfg(all(feature = "native", any(target_os = "linux", target_os = "macos")))]
fn make_hybrid_python_frame(func: &str, file: &str, lineno: i32) -> HybridFrame {
    HybridFrame::Python(make_frame(func, file, lineno))
}

#[cfg(all(feature = "native", any(target_os = "linux", target_os = "macos")))]
fn make_hybrid_native_frame_with_symbol(
    name: &str,
    module: &str,
    line: Option<u32>,
    pc: u64,
) -> HybridFrame {
    HybridFrame::Native(NativeFrame {
        pc,
        sp: 0,
        symbol: Some(NativeSymbol {
            name: Rc::from(name),
            module: Rc::from(module),
            file: None,
            line,
            offset: 0,
            is_eval_frame: false,
            should_ignore: false,
        }),
        is_python_runtime: false,
    })
}

#[cfg(all(feature = "native", any(target_os = "linux", target_os = "macos")))]
fn make_hybrid_native_frame_no_symbol(pc: u64) -> HybridFrame {
    HybridFrame::Native(NativeFrame {
        pc,
        sp: 0,
        symbol: None,
        is_python_runtime: false,
    })
}

/// Collect N identical samples into a collector.
fn collect_n_samples<C: Collector>(
    collector: &mut C,
    n: u64,
    thread_id: u64,
    frame_list: &FrameList,
    status: ThreadStatus,
) {
    for i in 0..n {
        collector
            .collect(thread_id, 1_000_000 + i * 1000, frame_list, status)
            .unwrap();
    }
}

mod flamegraph_collector {
    use super::*;

    #[test]
    fn test_flamegraph_single_sample() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = FlamegraphCollector::new(1234);
        let frames = vec![
            make_frame("inner", "inner.py", 10),
            make_frame("middle", "middle.py", 20),
            make_frame("outer", "outer.py", 30),
        ];

        // WHEN
        collector
            .collect(
                1,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::empty(),
            )
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let content = std::fs::read_to_string(&output_path).expect("Failed to read");
        assert!(content.contains("<svg"), "Output should be SVG format");
        assert!(content.contains("inner"), "Should contain 'inner' frame");
        assert!(content.contains("middle"), "Should contain 'middle' frame");
        assert!(content.contains("outer"), "Should contain 'outer' frame");
    }

    #[test]
    fn test_flamegraph_aggregates_identical_stacks() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = FlamegraphCollector::new(1234);
        let frames = vec![make_frame("hot_func", "hot.py", 42)];
        let frame_list = make_frame_list(&frames);

        // WHEN
        collect_n_samples(&mut collector, 100, 1, &frame_list, ThreadStatus::empty());
        assert_eq!(collector.sample_count(), 100);
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let content = std::fs::read_to_string(&output_path).expect("Failed to read");
        assert!(content.contains("<svg"), "Output should be SVG format");
        assert!(content.contains("hot_func"), "Should contain the function");
    }

    #[test]
    fn test_flamegraph_multiple_threads() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = FlamegraphCollector::new(1234);
        let frames1 = vec![make_frame("thread1_func", "t1.py", 10)];
        let frames2 = vec![make_frame("thread2_func", "t2.py", 20)];

        // WHEN
        for i in 0..10 {
            collector
                .collect(
                    1,
                    1_000_000 + i * 2000,
                    &make_frame_list(&frames1),
                    ThreadStatus::empty(),
                )
                .unwrap();
            collector
                .collect(
                    2,
                    1_000_000 + i * 2000 + 1000,
                    &make_frame_list(&frames2),
                    ThreadStatus::empty(),
                )
                .unwrap();
        }
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let content = std::fs::read_to_string(&output_path).expect("Failed to read");
        assert!(
            content.contains("thread1_func"),
            "Should contain thread1's function"
        );
        assert!(
            content.contains("thread2_func"),
            "Should contain thread2's function"
        );
    }

    #[test]
    fn test_flamegraph_chain_frame_list() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = FlamegraphCollector::new(1234);
        let fresh = vec![make_frame("fresh_top", "fresh.py", 1)];
        let cached = vec![
            make_frame("cached_bottom", "cached.py", 10),
            make_frame("cached_middle", "cached.py", 20),
        ];
        let frame_list = make_chain_frame_list(fresh, cached, 0);

        // WHEN
        collector
            .collect(1, 1_000_000, &frame_list, ThreadStatus::empty())
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let content = std::fs::read_to_string(&output_path).expect("Failed to read");
        assert!(content.contains("fresh_top"), "Should contain fresh frame");
        assert!(
            content.contains("cached_bottom"),
            "Should contain cached frames"
        );
    }

    #[test]
    fn test_flamegraph_chain_with_offset() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = FlamegraphCollector::new(1234);
        let fresh = vec![make_frame("fresh", "fresh.py", 1)];
        let cached = vec![
            make_frame("skip_this", "skip.py", 1),
            make_frame("include_this", "include.py", 2),
        ];
        let frame_list = make_chain_frame_list(fresh, cached, 1);

        // WHEN
        collector
            .collect(1, 1_000_000, &frame_list, ThreadStatus::empty())
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let content = std::fs::read_to_string(&output_path).expect("Failed to read");
        assert!(content.contains("fresh"), "Should contain fresh frame");
        assert!(
            content.contains("include_this"),
            "Should include frame at offset"
        );
        assert!(
            !content.contains("skip_this"),
            "Should NOT contain skipped frame"
        );
    }

    #[test]
    fn test_flamegraph_empty_no_output() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let collector = FlamegraphCollector::new(1234);

        // WHEN
        Box::new(collector)
            .finish(&output_path)
            .expect("Should not error on empty");

        // THEN
        let exists = std::fs::metadata(&output_path).is_ok();
        if exists {
            let content = std::fs::read_to_string(&output_path).unwrap_or_default();
            assert!(
                content.is_empty(),
                "Empty collector should produce no output"
            );
        }
    }

    #[test]
    fn test_flamegraph_deep_stack() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = FlamegraphCollector::new(1234);
        let frames: Vec<FrameInfo> = (0..100)
            .map(|i| make_frame(&format!("func_{i}"), &format!("file_{i}.py"), i))
            .collect();

        // WHEN
        collector
            .collect(
                1,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::empty(),
            )
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let content = std::fs::read_to_string(&output_path).expect("Failed to read");
        assert!(content.contains("<svg"), "Output should be SVG format");
        assert!(content.contains("func_0"), "Should contain first frame");
        assert!(content.contains("func_50"), "Should contain middle frame");
        assert!(content.contains("func_99"), "Should contain last frame");
    }

    #[test]
    fn test_flamegraph_single_frame_stack() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = FlamegraphCollector::new(1234);
        let frames = vec![make_frame("only_func", "only.py", 1)];

        // WHEN
        collector
            .collect(
                1,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::empty(),
            )
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let content = std::fs::read_to_string(&output_path).expect("Failed to read");
        assert!(content.contains("only_func"), "Should contain single frame");
    }

    #[test]
    fn test_flamegraph_synthetic_frame() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = FlamegraphCollector::new(1234);
        let frame = FrameInfo::synthetic("[Idle]");
        let frames = vec![frame];

        // WHEN
        collector
            .collect(
                1,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::empty(),
            )
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let content = std::fs::read_to_string(&output_path).expect("Failed to read");
        assert!(content.contains("[Idle]"), "Should contain synthetic frame");
    }

    #[cfg(all(feature = "native", any(target_os = "linux", target_os = "macos")))]
    mod hybrid_tests {
        use super::*;

        #[test]
        fn test_flamegraph_hybrid_python_only() {
            // GIVEN
            let (_temp, output_path) = temp_output_path();
            let mut collector = FlamegraphCollector::new(1234);
            let hybrid = HybridStack::with_frames(vec![
                make_hybrid_python_frame("py_inner", "inner.py", 10),
                make_hybrid_python_frame("py_outer", "outer.py", 20),
            ]);
            let frame_list = FrameList::from_hybrid(hybrid);

            // WHEN
            collector
                .collect(1, 1_000_000, &frame_list, ThreadStatus::empty())
                .unwrap();
            Box::new(collector)
                .finish(&output_path)
                .expect("Failed to finish");

            // THEN
            let content = std::fs::read_to_string(&output_path).expect("Failed to read");
            assert!(content.contains("<svg"), "Output should be SVG format");
            assert!(content.contains("py_inner"), "Should contain inner frame");
            assert!(content.contains("py_outer"), "Should contain outer frame");
        }

        #[test]
        fn test_flamegraph_hybrid_native_with_symbol() {
            // GIVEN
            let (_temp, output_path) = temp_output_path();
            let mut collector = FlamegraphCollector::new(1234);
            let hybrid = HybridStack::with_frames(vec![
                make_hybrid_native_frame_with_symbol("malloc", "libc.so.6", Some(100), 0x7fff_1234),
                make_hybrid_native_frame_with_symbol(
                    "PyObject_Call",
                    "libpython3.12.so",
                    Some(200),
                    0x7fff_5678,
                ),
            ]);
            let frame_list = FrameList::from_hybrid(hybrid);

            // WHEN
            collector
                .collect(1, 1_000_000, &frame_list, ThreadStatus::empty())
                .unwrap();
            Box::new(collector)
                .finish(&output_path)
                .expect("Failed to finish");

            // THEN
            let content = std::fs::read_to_string(&output_path).expect("Failed to read");
            assert!(content.contains("<svg"), "Output should be SVG format");
            assert!(content.contains("malloc"), "Should contain malloc frame");
            assert!(
                content.contains("PyObject_Call"),
                "Should contain PyObject_Call frame"
            );
        }

        #[test]
        fn test_flamegraph_hybrid_native_without_symbol() {
            // GIVEN
            let (_temp, output_path) = temp_output_path();
            let mut collector = FlamegraphCollector::new(1234);
            let hybrid =
                HybridStack::with_frames(vec![make_hybrid_native_frame_no_symbol(0xdead_beef)]);
            let frame_list = FrameList::from_hybrid(hybrid);

            // WHEN
            collector
                .collect(1, 1_000_000, &frame_list, ThreadStatus::empty())
                .unwrap();
            Box::new(collector)
                .finish(&output_path)
                .expect("Failed to finish");

            // THEN
            let content = std::fs::read_to_string(&output_path).expect("Failed to read");
            assert!(content.contains("<svg"), "Output should be SVG format");
            assert!(
                content.contains("0xdeadbeef"),
                "Should contain hex address for unsymbolized frame"
            );
        }

        #[test]
        fn test_flamegraph_hybrid_mixed_frames() {
            // GIVEN
            let (_temp, output_path) = temp_output_path();
            let mut collector = FlamegraphCollector::new(1234);
            let hybrid = HybridStack::with_frames(vec![
                make_hybrid_python_frame("py_func", "script.py", 42),
                make_hybrid_native_frame_with_symbol("c_helper", "libhelper.so", Some(10), 0x1234),
                make_hybrid_native_frame_no_symbol(0xabcd_0000),
            ]);
            let frame_list = FrameList::from_hybrid(hybrid);

            // WHEN
            collector
                .collect(1, 1_000_000, &frame_list, ThreadStatus::empty())
                .unwrap();
            Box::new(collector)
                .finish(&output_path)
                .expect("Failed to finish");

            // THEN
            let content = std::fs::read_to_string(&output_path).expect("Failed to read");
            assert!(content.contains("<svg"), "Output should be SVG format");
            assert!(content.contains("py_func"), "Should contain Python frame");
            assert!(
                content.contains("c_helper"),
                "Should contain native symbolized frame"
            );
            assert!(
                content.contains("0xabcd0000"),
                "Should contain unsymbolized frame"
            );
        }

        #[test]
        fn test_flamegraph_hybrid_aggregates_identical() {
            // GIVEN
            let (_temp, output_path) = temp_output_path();
            let mut collector = FlamegraphCollector::new(1234);
            let hybrid = HybridStack::with_frames(vec![
                make_hybrid_python_frame("hot_py", "hot.py", 1),
                make_hybrid_native_frame_with_symbol("hot_native", "libhot.so", Some(1), 0x1000),
            ]);
            let frame_list = FrameList::from_hybrid(hybrid);

            // WHEN
            for i in 0..50 {
                collector
                    .collect(1, 1_000_000 + i * 1000, &frame_list, ThreadStatus::empty())
                    .unwrap();
            }
            assert_eq!(collector.sample_count(), 50);
            Box::new(collector)
                .finish(&output_path)
                .expect("Failed to finish");

            // THEN
            let content = std::fs::read_to_string(&output_path).expect("Failed to read");
            assert!(content.contains("<svg"), "Output should be SVG format");
            assert!(content.contains("hot_py"), "Should contain Python frame");
            assert!(
                content.contains("hot_native"),
                "Should contain native frame"
            );
        }

        #[test]
        fn test_flamegraph_hybrid_empty_stack() {
            // GIVEN
            let (_temp, output_path) = temp_output_path();
            let mut collector = FlamegraphCollector::new(1234);
            let hybrid = HybridStack::with_frames(vec![]);
            let frame_list = FrameList::from_hybrid(hybrid);

            // WHEN
            collector
                .collect(1, 1_000_000, &frame_list, ThreadStatus::empty())
                .unwrap();

            // THEN
            assert_eq!(
                collector.sample_count(),
                1,
                "Sample should be counted even with empty stack"
            );
            Box::new(collector)
                .finish(&output_path)
                .expect("Empty stack should not cause error");
        }

        #[test]
        fn test_flamegraph_hybrid_native_line_none() {
            // GIVEN
            let (_temp, output_path) = temp_output_path();
            let mut collector = FlamegraphCollector::new(1234);
            let hybrid = HybridStack::with_frames(vec![make_hybrid_native_frame_with_symbol(
                "func_no_line",
                "module.so",
                None,
                0x5000,
            )]);
            let frame_list = FrameList::from_hybrid(hybrid);

            // WHEN
            collector
                .collect(1, 1_000_000, &frame_list, ThreadStatus::empty())
                .unwrap();
            Box::new(collector)
                .finish(&output_path)
                .expect("Failed to finish");

            // THEN
            let content = std::fs::read_to_string(&output_path).expect("Failed to read");
            assert!(
                content.contains("func_no_line"),
                "Should contain frame without line number"
            );
        }
    }
}

mod binary_collector {
    use super::*;

    fn new_binary_collector(output_path: &str) -> BinaryCollector {
        BinaryCollector::new(output_path, (3, 12, 0), 1_000_000, 1000, true)
            .expect("Failed to create collector")
    }

    #[test]
    fn test_binary_compression_default_readable() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_binary_collector(&output_path);
        let frames = vec![make_frame("compressed", "test.py", 42)];

        // WHEN
        collector
            .collect(
                1,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::empty(),
            )
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let reader = ProfileReader::open(&output_path).expect("Failed to open");
        assert_eq!(reader.compression_type(), "zstd");
        let mut cursor = reader.samples();
        let mut count = 0;
        while let Some(Ok(_)) = cursor.next() {
            count += 1;
        }
        assert_eq!(count, 1);
    }

    #[test]
    fn test_binary_uncompressed_readable() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = BinaryCollector::new(&output_path, (3, 12, 0), 1_000_000, 1000, false)
            .expect("Failed to create collector");
        let frames = vec![make_frame("plain", "test.py", 42)];

        // WHEN
        collector
            .collect(
                1,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::empty(),
            )
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let reader = ProfileReader::open(&output_path).expect("Failed to open");
        assert_eq!(reader.compression_type(), "none");
        let mut cursor = reader.samples();
        let mut count = 0;
        while let Some(Ok(_)) = cursor.next() {
            count += 1;
        }
        assert_eq!(count, 1);
    }

    #[test]
    fn test_binary_single_sample() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_binary_collector(&output_path);
        let frames = vec![make_frame("my_func", "test.py", 42)];

        // WHEN
        collector
            .collect(
                12345,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::empty(),
            )
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let reader = ProfileReader::open(&output_path).expect("Failed to open");
        assert_eq!(reader.sample_count(), 1);
        let mut cursor = reader.samples();
        let sample = cursor.next().unwrap().unwrap();
        assert_eq!(sample.thread_id, 12345);
        assert_eq!(sample.frames.len(), 1);
        let frame = reader.get_frame(sample.frames[0]).expect("Invalid frame");
        let funcname = reader
            .get_string(frame.func_name_idx)
            .expect("Invalid string");
        assert_eq!(funcname, "my_func");
    }

    #[test]
    fn test_binary_multiple_threads() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_binary_collector(&output_path);
        let frames1 = vec![make_frame("thread1_func", "t1.py", 10)];
        let frames2 = vec![make_frame("thread2_func", "t2.py", 20)];

        // WHEN
        for i in 0..10u64 {
            collector
                .collect(
                    100,
                    1_000_000 + i * 2000,
                    &make_frame_list(&frames1),
                    ThreadStatus::empty(),
                )
                .unwrap();
            collector
                .collect(
                    200,
                    1_000_000 + i * 2000 + 1000,
                    &make_frame_list(&frames2),
                    ThreadStatus::empty(),
                )
                .unwrap();
        }
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let reader = ProfileReader::open(&output_path).expect("Failed to open");
        assert_eq!(reader.sample_count(), 20);
        let (mut t100, mut t200) = (0, 0);
        let mut cursor = reader.samples();
        while let Some(Ok(sample)) = cursor.next() {
            match sample.thread_id {
                100 => t100 += 1,
                200 => t200 += 1,
                id => panic!("Unexpected thread_id: {id}"),
            }
        }
        assert_eq!(t100, 10);
        assert_eq!(t200, 10);
    }

    #[test]
    fn test_binary_frame_content() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_binary_collector(&output_path);
        let frames = vec![
            make_frame("inner", "/path/to/inner.py", 10),
            make_frame("outer", "/path/to/outer.py", 20),
        ];

        // WHEN
        collector
            .collect(
                1,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::empty(),
            )
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let reader = ProfileReader::open(&output_path).expect("Failed to open");
        let mut cursor = reader.samples();
        let sample = cursor.next().unwrap().unwrap();
        let funcnames: Vec<String> = sample
            .frames
            .iter()
            .map(|&fidx| {
                let frame = reader.get_frame(fidx).expect("Invalid frame");
                reader
                    .get_string(frame.func_name_idx)
                    .expect("Invalid string")
                    .to_string()
            })
            .collect();
        assert_eq!(sample.frames.len(), 2);
        assert!(funcnames.contains(&"inner".to_string()));
        assert!(funcnames.contains(&"outer".to_string()));
    }

    #[test]
    fn test_binary_chain_frame_list() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_binary_collector(&output_path);
        let fresh = vec![make_frame("fresh_func", "fresh.py", 1)];
        let cached = vec![
            make_frame("cached_func1", "cached.py", 10),
            make_frame("cached_func2", "cached.py", 20),
        ];

        // WHEN
        collector
            .collect(
                1,
                1_000_000,
                &make_chain_frame_list(fresh, cached, 0),
                ThreadStatus::empty(),
            )
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let reader = ProfileReader::open(&output_path).expect("Failed to open");
        let mut cursor = reader.samples();
        let sample = cursor.next().unwrap().unwrap();
        let funcnames: Vec<String> = sample
            .frames
            .iter()
            .map(|&fidx| {
                let frame = reader.get_frame(fidx).expect("Invalid frame");
                reader
                    .get_string(frame.func_name_idx)
                    .expect("Invalid string")
                    .to_string()
            })
            .collect();
        assert_eq!(sample.frames.len(), 3);
        assert!(funcnames.contains(&"fresh_func".to_string()));
        assert!(funcnames.contains(&"cached_func1".to_string()));
        assert!(funcnames.contains(&"cached_func2".to_string()));
    }

    #[test]
    fn test_binary_rle_encoding() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_binary_collector(&output_path);
        let frames = vec![make_frame("repeat_func", "repeat.py", 42)];
        let frame_list = make_frame_list(&frames);

        // WHEN
        collect_n_samples(&mut collector, 1000, 1, &frame_list, ThreadStatus::empty());
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let reader = ProfileReader::open(&output_path).expect("Failed to open");
        assert_eq!(reader.sample_count(), 1000);
        let mut cursor = reader.samples();
        let mut count = 0;
        while let Some(Ok(_)) = cursor.next() {
            count += 1;
        }
        assert_eq!(count, 1000);
    }

    #[test]
    fn test_binary_unicode_content() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_binary_collector(&output_path);
        let frames = vec![make_frame("函数名", "/путь/к/файл.py", 42)];

        // WHEN
        collector
            .collect(
                1,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::empty(),
            )
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let reader = ProfileReader::open(&output_path).expect("Failed to open");
        let mut cursor = reader.samples();
        let sample = cursor.next().unwrap().unwrap();
        let frame = reader.get_frame(sample.frames[0]).expect("Invalid frame");
        let funcname = reader
            .get_string(frame.func_name_idx)
            .expect("Invalid string");
        assert_eq!(funcname, "函数名");
    }

    #[test]
    fn test_binary_zero_line_number() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_binary_collector(&output_path);
        let frames = vec![make_frame("func", "test.py", 0)];

        // WHEN
        collector
            .collect(
                1,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::empty(),
            )
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let reader = ProfileReader::open(&output_path).expect("Failed to open");
        let mut cursor = reader.samples();
        let sample = cursor.next().unwrap().unwrap();
        let frame = reader.get_frame(sample.frames[0]).expect("Invalid frame");
        assert_eq!(frame.lineno, 0);
    }

    #[test]
    fn test_binary_negative_line_number() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_binary_collector(&output_path);
        let frames = vec![make_frame("func", "test.py", -1)];

        // WHEN
        collector
            .collect(
                1,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::empty(),
            )
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let reader = ProfileReader::open(&output_path).expect("Failed to open");
        let mut cursor = reader.samples();
        let sample = cursor.next().unwrap().unwrap();
        let frame = reader.get_frame(sample.frames[0]).expect("Invalid frame");
        assert_eq!(frame.lineno, -1);
    }

    #[test]
    fn test_binary_chain_with_offset() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_binary_collector(&output_path);
        let fresh = vec![make_frame("fresh", "fresh.py", 1)];
        let cached = vec![
            make_frame("skip_this", "skip.py", 1),
            make_frame("include_this", "include.py", 2),
            make_frame("include_too", "include.py", 3),
        ];
        let frame_list = make_chain_frame_list(fresh, cached, 1);

        // WHEN
        collector
            .collect(1, 1_000_000, &frame_list, ThreadStatus::empty())
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let reader = ProfileReader::open(&output_path).expect("Failed to open");
        let mut cursor = reader.samples();
        let sample = cursor.next().unwrap().unwrap();

        let funcnames: Vec<String> = sample
            .frames
            .iter()
            .map(|&fidx| {
                let frame = reader.get_frame(fidx).expect("Invalid frame");
                reader
                    .get_string(frame.func_name_idx)
                    .expect("Invalid string")
                    .to_string()
            })
            .collect();

        assert_eq!(sample.frames.len(), 3); // fresh + 2 from cached
        assert!(funcnames.contains(&"fresh".to_string()));
        assert!(funcnames.contains(&"include_this".to_string()));
        assert!(funcnames.contains(&"include_too".to_string()));
        assert!(!funcnames.contains(&"skip_this".to_string()));
    }

    #[test]
    fn test_binary_status_flags_preserved() {
        use chronon_formats::collectors::binary_format::StatusFlags;

        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_binary_collector(&output_path);
        let frames = vec![make_frame("func", "test.py", 42)];
        let frame_list = make_frame_list(&frames);

        let statuses = vec![
            ThreadStatus::empty(),
            ThreadStatus::HAS_GIL,
            ThreadStatus::ON_CPU,
            ThreadStatus::HAS_GIL | ThreadStatus::ON_CPU,
            ThreadStatus::HAS_EXCEPTION,
            ThreadStatus::IN_GC,
            ThreadStatus::GIL_REQUESTED,
            ThreadStatus::HAS_GIL | ThreadStatus::ON_CPU | ThreadStatus::IN_GC,
            ThreadStatus::HAS_GIL
                | ThreadStatus::ON_CPU
                | ThreadStatus::GIL_REQUESTED
                | ThreadStatus::HAS_EXCEPTION
                | ThreadStatus::IN_GC,
        ];

        // WHEN
        for (i, &status) in statuses.iter().enumerate() {
            collector
                .collect(1, 1_000_000 + i as u64 * 1000, &frame_list, status)
                .unwrap();
        }
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let reader = ProfileReader::open(&output_path).expect("Failed to open");
        // Test array count fits in u32
        let expected_count = statuses.len() as u32;
        assert_eq!(reader.sample_count(), expected_count);

        let expected_flags: Vec<StatusFlags> = statuses
            .iter()
            .map(|&ts| {
                // Status flags use only low 6 bits; truncation from u32 to u8 is safe
                StatusFlags::from_bits_truncate(ts.bits() as u8)
            })
            .collect();

        let mut read_flags: Vec<StatusFlags> = Vec::new();
        let mut cursor = reader.samples();
        while let Some(Ok(sample)) = cursor.next() {
            read_flags.push(sample.status);
        }

        assert_eq!(
            expected_flags, read_flags,
            "ThreadStatus flags should be preserved through BinaryCollector round-trip"
        );
    }

    #[test]
    fn test_binary_status_flags_with_rle() {
        use chronon_formats::collectors::binary_format::StatusFlags;

        // GIVEN
        // RLE encoding path: identical stacks with varying status flags
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_binary_collector(&output_path);
        let frames = vec![make_frame("func", "test.py", 42)];
        let frame_list = make_frame_list(&frames);

        // WHEN
        // Same stack, alternating status (tests RLE status per-sample storage)
        let mut expected_flags = Vec::new();
        for i in 0..20u64 {
            let status = if i % 2 == 0 {
                ThreadStatus::HAS_GIL | ThreadStatus::ON_CPU
            } else {
                ThreadStatus::HAS_GIL
            };
            expected_flags.push(status);
            collector
                .collect(1, 1_000_000 + i * 1000, &frame_list, status)
                .unwrap();
        }
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let reader = ProfileReader::open(&output_path).expect("Failed to open");

        let mut read_flags: Vec<StatusFlags> = Vec::new();
        let mut cursor = reader.samples();
        while let Some(Ok(sample)) = cursor.next() {
            read_flags.push(sample.status);
        }

        let expected: Vec<StatusFlags> = expected_flags
            .iter()
            .map(|&ts| {
                // Status flags use only low 6 bits; truncation from u32 to u8 is safe
                StatusFlags::from_bits_truncate(ts.bits() as u8)
            })
            .collect();

        assert_eq!(
            expected, read_flags,
            "Status flags should be preserved per-sample even through RLE encoding"
        );
    }

    #[cfg(all(feature = "native", any(target_os = "linux", target_os = "macos")))]
    mod hybrid_tests {
        use super::*;

        #[test]
        fn test_binary_hybrid_python_only() {
            // GIVEN
            let (_temp, output_path) = temp_output_path();
            let mut collector = new_binary_collector(&output_path);

            let hybrid = HybridStack::with_frames(vec![
                make_hybrid_python_frame("py_inner", "inner.py", 10),
                make_hybrid_python_frame("py_outer", "outer.py", 20),
            ]);
            let frame_list = FrameList::from_hybrid(hybrid);

            // WHEN
            collector
                .collect(1, 1_000_000, &frame_list, ThreadStatus::empty())
                .unwrap();
            Box::new(collector)
                .finish(&output_path)
                .expect("Failed to finish");

            let reader = ProfileReader::open(&output_path).expect("Failed to open");
            let mut cursor = reader.samples();
            let sample = cursor.next().unwrap().unwrap();

            // THEN
            let funcnames: Vec<String> = sample
                .frames
                .iter()
                .map(|&fidx| {
                    let frame = reader.get_frame(fidx).expect("Invalid frame");
                    reader
                        .get_string(frame.func_name_idx)
                        .expect("Invalid string")
                        .to_string()
                })
                .collect();

            assert_eq!(sample.frames.len(), 2);
            assert!(funcnames.contains(&"py_inner".to_string()));
            assert!(funcnames.contains(&"py_outer".to_string()));
        }

        #[test]
        fn test_binary_hybrid_native_with_symbol() {
            // GIVEN
            let (_temp, output_path) = temp_output_path();
            let mut collector = new_binary_collector(&output_path);

            let hybrid = HybridStack::with_frames(vec![
                make_hybrid_native_frame_with_symbol("malloc", "libc.so.6", Some(100), 0x7fff_1234),
                make_hybrid_native_frame_with_symbol(
                    "PyObject_Call",
                    "libpython3.12.so",
                    Some(200),
                    0x7fff_5678,
                ),
            ]);
            let frame_list = FrameList::from_hybrid(hybrid);

            // WHEN
            collector
                .collect(1, 1_000_000, &frame_list, ThreadStatus::empty())
                .unwrap();
            Box::new(collector)
                .finish(&output_path)
                .expect("Failed to finish");

            let reader = ProfileReader::open(&output_path).expect("Failed to open");
            let mut cursor = reader.samples();
            let sample = cursor.next().unwrap().unwrap();

            // THEN
            let funcnames: Vec<String> = sample
                .frames
                .iter()
                .map(|&fidx| {
                    let frame = reader.get_frame(fidx).expect("Invalid frame");
                    reader
                        .get_string(frame.func_name_idx)
                        .expect("Invalid string")
                        .to_string()
                })
                .collect();

            assert_eq!(sample.frames.len(), 2);
            assert!(funcnames.contains(&"malloc".to_string()));
            assert!(funcnames.contains(&"PyObject_Call".to_string()));
        }

        #[test]
        fn test_binary_hybrid_native_without_symbol() {
            // GIVEN
            let (_temp, output_path) = temp_output_path();
            let mut collector = new_binary_collector(&output_path);

            let hybrid = HybridStack::with_frames(vec![
                make_hybrid_native_frame_no_symbol(0xdead_beef),
                make_hybrid_native_frame_no_symbol(0xcafe_babe),
            ]);
            let frame_list = FrameList::from_hybrid(hybrid);

            // WHEN
            collector
                .collect(1, 1_000_000, &frame_list, ThreadStatus::empty())
                .unwrap();
            Box::new(collector)
                .finish(&output_path)
                .expect("Failed to finish");

            let reader = ProfileReader::open(&output_path).expect("Failed to open");
            let mut cursor = reader.samples();
            let sample = cursor.next().unwrap().unwrap();

            // THEN
            let funcnames: Vec<String> = sample
                .frames
                .iter()
                .map(|&fidx| {
                    let frame = reader.get_frame(fidx).expect("Invalid frame");
                    reader
                        .get_string(frame.func_name_idx)
                        .expect("Invalid string")
                        .to_string()
                })
                .collect();

            assert_eq!(sample.frames.len(), 2);
            assert!(funcnames.iter().any(|n| n.contains("deadbeef")));
            assert!(funcnames.iter().any(|n| n.contains("cafebabe")));
        }

        #[test]
        fn test_binary_hybrid_mixed_frames() {
            // GIVEN
            let (_temp, output_path) = temp_output_path();
            let mut collector = new_binary_collector(&output_path);

            let hybrid = HybridStack::with_frames(vec![
                make_hybrid_python_frame("py_top", "top.py", 1),
                make_hybrid_native_frame_with_symbol("c_middle", "libext.so", Some(50), 0x1234),
                make_hybrid_python_frame("py_bottom", "bottom.py", 100),
            ]);
            let frame_list = FrameList::from_hybrid(hybrid);

            // WHEN
            collector
                .collect(1, 1_000_000, &frame_list, ThreadStatus::empty())
                .unwrap();
            Box::new(collector)
                .finish(&output_path)
                .expect("Failed to finish");

            let reader = ProfileReader::open(&output_path).expect("Failed to open");
            let mut cursor = reader.samples();
            let sample = cursor.next().unwrap().unwrap();

            // THEN
            let funcnames: Vec<String> = sample
                .frames
                .iter()
                .map(|&fidx| {
                    let frame = reader.get_frame(fidx).expect("Invalid frame");
                    reader
                        .get_string(frame.func_name_idx)
                        .expect("Invalid string")
                        .to_string()
                })
                .collect();

            assert_eq!(sample.frames.len(), 3);
            assert!(funcnames.contains(&"py_top".to_string()));
            assert!(funcnames.contains(&"c_middle".to_string()));
            assert!(funcnames.contains(&"py_bottom".to_string()));
        }

        #[test]
        fn test_binary_hybrid_empty_stack() {
            // GIVEN
            let (_temp, output_path) = temp_output_path();
            let mut collector = new_binary_collector(&output_path);

            let hybrid = HybridStack::with_frames(vec![]);
            let frame_list = FrameList::from_hybrid(hybrid);

            // WHEN
            collector
                .collect(1, 1_000_000, &frame_list, ThreadStatus::empty())
                .unwrap();
            Box::new(collector)
                .finish(&output_path)
                .expect("Failed to finish");

            let reader = ProfileReader::open(&output_path).expect("Failed to open");
            let mut cursor = reader.samples();
            let sample = cursor.next().unwrap().unwrap();

            // THEN
            assert_eq!(sample.frames.len(), 0);
        }

        #[test]
        fn test_binary_hybrid_native_line_none() {
            // GIVEN
            let (_temp, output_path) = temp_output_path();
            let mut collector = new_binary_collector(&output_path);

            let hybrid = HybridStack::with_frames(vec![make_hybrid_native_frame_with_symbol(
                "func_no_line",
                "module.so",
                None,
                0x1234,
            )]);
            let frame_list = FrameList::from_hybrid(hybrid);

            // WHEN
            collector
                .collect(1, 1_000_000, &frame_list, ThreadStatus::empty())
                .unwrap();
            Box::new(collector)
                .finish(&output_path)
                .expect("Failed to finish");

            let reader = ProfileReader::open(&output_path).expect("Failed to open");
            let mut cursor = reader.samples();
            let sample = cursor.next().unwrap().unwrap();
            let frame = reader.get_frame(sample.frames[0]).expect("Invalid frame");

            // THEN
            assert_eq!(frame.lineno, -1);
        }

        #[test]
        fn test_binary_hybrid_verifies_frame_order() {
            // GIVEN
            let (_temp, output_path) = temp_output_path();
            let mut collector = new_binary_collector(&output_path);

            let hybrid = HybridStack::with_frames(vec![
                make_hybrid_python_frame("inner", "inner.py", 1),
                make_hybrid_native_frame_with_symbol("middle", "lib.so", Some(50), 0x1234),
                make_hybrid_python_frame("outer", "outer.py", 100),
            ]);
            let frame_list = FrameList::from_hybrid(hybrid);

            // WHEN
            collector
                .collect(1, 1_000_000, &frame_list, ThreadStatus::empty())
                .unwrap();
            Box::new(collector)
                .finish(&output_path)
                .expect("Failed to finish");

            let reader = ProfileReader::open(&output_path).expect("Failed to open");
            let mut cursor = reader.samples();
            let sample = cursor.next().unwrap().unwrap();

            // THEN
            let funcnames: Vec<String> = sample
                .frames
                .iter()
                .map(|&fidx| {
                    let frame = reader.get_frame(fidx).expect("Invalid frame");
                    reader
                        .get_string(frame.func_name_idx)
                        .expect("Invalid string")
                        .to_string()
                })
                .collect();

            assert_eq!(funcnames, vec!["outer", "middle", "inner"]);
        }

        #[test]
        fn test_binary_hybrid_native_module_as_file() {
            // GIVEN
            let (_temp, output_path) = temp_output_path();
            let mut collector = new_binary_collector(&output_path);

            let hybrid = HybridStack::with_frames(vec![make_hybrid_native_frame_with_symbol(
                "func",
                "/usr/lib/libc.so.6",
                Some(42),
                0x1234,
            )]);
            let frame_list = FrameList::from_hybrid(hybrid);

            // WHEN
            collector
                .collect(1, 1_000_000, &frame_list, ThreadStatus::empty())
                .unwrap();
            Box::new(collector)
                .finish(&output_path)
                .expect("Failed to finish");

            let reader = ProfileReader::open(&output_path).expect("Failed to open");
            let mut cursor = reader.samples();
            let sample = cursor.next().unwrap().unwrap();
            let frame = reader.get_frame(sample.frames[0]).expect("Invalid frame");
            let filename = reader
                .get_string(frame.file_name_idx)
                .expect("Invalid string");

            // THEN
            assert_eq!(filename, "/usr/lib/libc.so.6");
        }

        #[test]
        fn test_binary_hybrid_unsymbolized_format() {
            // GIVEN
            let (_temp, output_path) = temp_output_path();
            let mut collector = new_binary_collector(&output_path);

            let hybrid = HybridStack::with_frames(vec![make_hybrid_native_frame_no_symbol(
                0x1234_5678_abcd,
            )]);
            let frame_list = FrameList::from_hybrid(hybrid);

            // WHEN
            collector
                .collect(1, 1_000_000, &frame_list, ThreadStatus::empty())
                .unwrap();
            Box::new(collector)
                .finish(&output_path)
                .expect("Failed to finish");

            let reader = ProfileReader::open(&output_path).expect("Failed to open");
            let mut cursor = reader.samples();
            let sample = cursor.next().unwrap().unwrap();
            let frame = reader.get_frame(sample.frames[0]).expect("Invalid frame");
            let funcname = reader
                .get_string(frame.func_name_idx)
                .expect("Invalid string");
            let filename = reader
                .get_string(frame.file_name_idx)
                .expect("Invalid string");

            // THEN
            assert_eq!(funcname, "<0x12345678abcd>");
            assert_eq!(filename, "<unknown>");
            assert_eq!(frame.lineno, -1);
        }

        #[test]
        fn test_binary_hybrid_unicode_native_symbol() {
            // GIVEN
            let (_temp, output_path) = temp_output_path();
            let mut collector = new_binary_collector(&output_path);

            let hybrid = HybridStack::with_frames(vec![make_hybrid_native_frame_with_symbol(
                "函数名称",
                "/путь/модуль.so",
                Some(42),
                0x1234,
            )]);
            let frame_list = FrameList::from_hybrid(hybrid);

            // WHEN
            collector
                .collect(1, 1_000_000, &frame_list, ThreadStatus::empty())
                .unwrap();
            Box::new(collector)
                .finish(&output_path)
                .expect("Failed to finish");

            let reader = ProfileReader::open(&output_path).expect("Failed to open");
            let mut cursor = reader.samples();
            let sample = cursor.next().unwrap().unwrap();
            let frame = reader.get_frame(sample.frames[0]).expect("Invalid frame");
            let funcname = reader
                .get_string(frame.func_name_idx)
                .expect("Invalid string");
            let filename = reader
                .get_string(frame.file_name_idx)
                .expect("Invalid string");

            // THEN
            assert_eq!(funcname, "函数名称");
            assert_eq!(filename, "/путь/модуль.so");
        }

        #[test]
        fn test_binary_hybrid_deep_stack() {
            // GIVEN
            let (_temp, output_path) = temp_output_path();
            let mut collector = new_binary_collector(&output_path);

            let frames: Vec<HybridFrame> = (0..100)
                .map(|i| {
                    if i % 2 == 0 {
                        make_hybrid_python_frame(
                            &format!("py_func_{i}"),
                            &format!("file_{i}.py"),
                            i,
                        )
                    } else {
                        make_hybrid_native_frame_with_symbol(
                            &format!("native_func_{i}"),
                            &format!("lib_{i}.so"),
                            Some(i as u32),
                            0x1000 + i as u64,
                        )
                    }
                })
                .collect();

            let hybrid = HybridStack::with_frames(frames);
            let frame_list = FrameList::from_hybrid(hybrid);

            // WHEN
            collector
                .collect(1, 1_000_000, &frame_list, ThreadStatus::empty())
                .unwrap();
            Box::new(collector)
                .finish(&output_path)
                .expect("Failed to finish");

            let reader = ProfileReader::open(&output_path).expect("Failed to open");
            let mut cursor = reader.samples();
            let sample = cursor.next().unwrap().unwrap();

            // THEN
            assert_eq!(sample.frames.len(), 100);
        }
    }
}

mod gecko_collector {
    use super::*;

    fn new_gecko_collector(output_path: &str) -> GeckoCollector {
        GeckoCollector::new(output_path, 1234, 1_000_000, 1000).expect("create gecko collector")
    }

    #[test]
    fn test_gecko_valid_json_structure() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_gecko_collector(&output_path);
        let frames = vec![make_frame("test_func", "test.py", 42)];

        // WHEN
        collector
            .collect(
                1,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::empty(),
            )
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let json = read_json_file(&output_path);
        assert!(json.get("meta").is_some(), "Should have 'meta'");
        assert!(json.get("threads").is_some(), "Should have 'threads'");
        assert!(json.get("shared").is_some(), "Should have 'shared'");
        assert!(
            json["shared"].get("stringArray").is_some(),
            "Should have stringArray"
        );
    }

    #[test]
    fn test_gecko_nine_categories() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_gecko_collector(&output_path);
        let frames = vec![make_frame("func", "test.py", 1)];

        // WHEN
        collector
            .collect(
                1,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::empty(),
            )
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let json = read_json_file(&output_path);
        let categories = json["meta"]["categories"]
            .as_array()
            .expect("categories array");
        assert_eq!(categories.len(), 9, "Should have exactly 9 categories");

        let names: Vec<&str> = categories
            .iter()
            .map(|c| c["name"].as_str().unwrap())
            .collect();
        for expected in &[
            "Other",
            "Python",
            "Native",
            "GC",
            "GIL",
            "CPU",
            "Code Type",
            "Opcodes",
            "Exception",
        ] {
            assert!(names.contains(expected), "Missing category: {expected}");
        }
    }

    #[test]
    fn test_gecko_thread_data_structure() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_gecko_collector(&output_path);
        let frames = vec![make_frame("func", "test.py", 1)];

        // WHEN
        collector
            .collect(
                1,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::empty(),
            )
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let json = read_json_file(&output_path);
        let threads = json["threads"].as_array().expect("threads array");
        assert!(!threads.is_empty(), "Should have at least one thread");

        let thread = &threads[0];
        assert!(thread.get("samples").is_some(), "Should have samples");
        assert!(thread.get("stackTable").is_some(), "Should have stackTable");
        assert!(thread.get("frameTable").is_some(), "Should have frameTable");
        assert!(thread.get("funcTable").is_some(), "Should have funcTable");
    }

    #[test]
    fn test_gecko_string_deduplication() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_gecko_collector(&output_path);
        let frames = vec![make_frame("duplicate_name", "test.py", 1)];
        let frame_list = make_frame_list(&frames);

        // WHEN
        collect_n_samples(&mut collector, 10, 1, &frame_list, ThreadStatus::empty());
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let json = read_json_file(&output_path);
        let string_array = json["shared"]["stringArray"]
            .as_array()
            .expect("stringArray");
        let count = string_array
            .iter()
            .filter(|s| s.as_str() == Some("duplicate_name"))
            .count();
        assert_eq!(count, 1, "String should appear only once (deduplicated)");
    }

    #[test]
    fn test_gecko_gil_markers() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_gecko_collector(&output_path);
        let frames = vec![make_frame("func", "test.py", 1)];
        let frame_list = make_frame_list(&frames);

        // WHEN
        collector
            .collect(1, 1_000_000, &frame_list, ThreadStatus::HAS_GIL)
            .unwrap();
        collector
            .collect(1, 2_000_000, &frame_list, ThreadStatus::empty())
            .unwrap();
        collector
            .collect(1, 3_000_000, &frame_list, ThreadStatus::HAS_GIL)
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let content = std::fs::read_to_string(&output_path).expect("Failed to read");
        assert!(
            content.contains("GIL") || content.contains("HasGIL") || content.contains("NoGIL"),
            "Should contain GIL-related content"
        );
    }

    #[test]
    fn test_gecko_cpu_markers() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_gecko_collector(&output_path);
        let frames = vec![make_frame("func", "test.py", 1)];
        let frame_list = make_frame_list(&frames);

        // WHEN
        collector
            .collect(1, 1_000_000, &frame_list, ThreadStatus::ON_CPU)
            .unwrap();
        collector
            .collect(1, 2_000_000, &frame_list, ThreadStatus::empty())
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let content = std::fs::read_to_string(&output_path).expect("Failed to read");
        assert!(
            content.contains("CPU") || content.contains("OnCPU") || content.contains("OffCPU"),
            "Should contain CPU-related content"
        );
    }

    #[test]
    fn test_gecko_exception_markers() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_gecko_collector(&output_path);
        let frames = vec![make_frame("func", "test.py", 1)];
        let frame_list = make_frame_list(&frames);

        // WHEN
        collector
            .collect(1, 1_000_000, &frame_list, ThreadStatus::empty())
            .unwrap();
        collector
            .collect(1, 2_000_000, &frame_list, ThreadStatus::HAS_EXCEPTION)
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let content = std::fs::read_to_string(&output_path).expect("Failed to read");
        assert!(
            content.contains("Exception") || content.contains("HasException"),
            "Should contain exception-related content"
        );
    }

    #[test]
    fn test_gecko_skip_idle() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = GeckoCollector::with_options(
            &output_path,
            1234,
            1_000_000,
            1000,
            GeckoOptions { skip_idle: true },
        )
        .expect("create gecko collector");
        let frames = vec![make_frame("idle_func", "test.py", 1)];
        let frame_list = make_frame_list(&frames);

        // WHEN
        collector
            .collect(1, 1_000_000, &frame_list, ThreadStatus::empty())
            .unwrap(); // Idle
        collector
            .collect(1, 2_000_000, &frame_list, ThreadStatus::HAS_GIL)
            .unwrap(); // Active
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let json = read_json_file(&output_path);
        assert!(json.get("threads").is_some());
    }

    #[test]
    fn test_gecko_empty_no_output() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let collector = new_gecko_collector(&output_path);

        // WHEN
        let result = Box::new(collector).finish(&output_path);

        // THEN
        assert!(
            result.is_ok(),
            "Empty collector should complete without error"
        );
    }
}

mod speedscope_collector {
    use super::*;

    fn new_speedscope_collector(output_path: &str) -> SpeedscopeCollector {
        SpeedscopeCollector::new(output_path, 1_000_000, 1000).expect("create speedscope collector")
    }

    #[test]
    fn test_speedscope_valid_json() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_speedscope_collector(&output_path);
        let frames = vec![make_frame("test_func", "test.py", 42)];

        // WHEN
        collector
            .collect(
                1,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::empty(),
            )
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let json = read_json_file(&output_path);
        assert!(json.get("$schema").is_some(), "Should have $schema");
        assert!(json.get("profiles").is_some(), "Should have profiles");
        assert!(json.get("shared").is_some(), "Should have shared");

        let schema = json["$schema"].as_str().unwrap();
        assert!(
            schema.contains("speedscope"),
            "Schema should reference speedscope"
        );
    }

    #[test]
    fn test_speedscope_profile_structure() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_speedscope_collector(&output_path);
        let frames = vec![make_frame("func", "test.py", 1)];

        // WHEN
        collector
            .collect(
                1,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::empty(),
            )
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let json = read_json_file(&output_path);
        let profiles = json["profiles"].as_array().expect("profiles array");
        assert!(!profiles.is_empty(), "Should have at least one profile");

        let profile = &profiles[0];
        assert_eq!(profile["type"].as_str(), Some("sampled"));
        assert_eq!(profile["unit"].as_str(), Some("microseconds"));
        assert!(profile.get("samples").is_some(), "Should have samples");
        assert!(profile.get("weights").is_some(), "Should have weights");
    }

    #[test]
    fn test_speedscope_samples_weights_match() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_speedscope_collector(&output_path);
        let frames = vec![make_frame("func", "test.py", 1)];
        let frame_list = make_frame_list(&frames);

        // WHEN
        collect_n_samples(&mut collector, 10, 1, &frame_list, ThreadStatus::empty());
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let json = read_json_file(&output_path);
        let profile = &json["profiles"][0];

        let samples = profile["samples"].as_array().expect("samples array");
        let weights = profile["weights"].as_array().expect("weights array");
        assert_eq!(
            samples.len(),
            weights.len(),
            "samples and weights must have same length"
        );
        assert_eq!(
            samples.len(),
            1,
            "Identical consecutive stacks should be run-length compressed"
        );
        assert_eq!(
            weights[0].as_u64().expect("weight"),
            10_000,
            "Weight should accumulate sample interval across equal samples"
        );
    }

    #[test]
    fn test_speedscope_frame_deduplication() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_speedscope_collector(&output_path);
        let frames = vec![make_frame("dup_func", "test.py", 1)];
        let frame_list = make_frame_list(&frames);

        // WHEN
        collect_n_samples(&mut collector, 10, 1, &frame_list, ThreadStatus::empty());
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let json = read_json_file(&output_path);
        let shared_frames = json["shared"]["frames"].as_array().expect("frames array");
        let dup_count = shared_frames
            .iter()
            .filter(|f| f["name"].as_str() == Some("dup_func"))
            .count();
        assert_eq!(dup_count, 1, "Frame should appear only once (deduplicated)");
    }

    #[test]
    fn test_speedscope_weight_calculation() {
        // GIVEN
        let sample_interval_us = 1000u64;
        let (_temp, output_path) = temp_output_path();
        let mut collector = SpeedscopeCollector::new(&output_path, 1_000_000, sample_interval_us)
            .expect("create speedscope collector");
        let frames = vec![make_frame("func", "test.py", 1)];

        // WHEN
        collector
            .collect(
                1,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::empty(),
            )
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let json = read_json_file(&output_path);
        let weights = json["profiles"][0]["weights"].as_array().expect("weights");
        assert!(!weights.is_empty());
        assert_eq!(weights[0].as_u64().expect("weight"), sample_interval_us);
    }

    #[test]
    fn test_speedscope_stack_transitions_create_new_runs() {
        // GIVEN
        let sample_interval_us = 1000u64;
        let (_temp, output_path) = temp_output_path();
        let mut collector = SpeedscopeCollector::new(&output_path, 1_000_000, sample_interval_us)
            .expect("create speedscope collector");

        let frames_a = vec![
            make_frame("root", "test.py", 1),
            make_frame("a", "test.py", 2),
        ];
        let frames_b = vec![
            make_frame("root", "test.py", 1),
            make_frame("b", "test.py", 3),
        ];
        let list_a = make_frame_list(&frames_a);
        let list_b = make_frame_list(&frames_b);

        // WHEN
        for i in 0..2u64 {
            collector
                .collect(
                    1,
                    1_000_000 + i * sample_interval_us,
                    &list_a,
                    ThreadStatus::empty(),
                )
                .unwrap();
        }
        for i in 0..3u64 {
            collector
                .collect(
                    1,
                    1_002_000 + i * sample_interval_us,
                    &list_b,
                    ThreadStatus::empty(),
                )
                .unwrap();
        }
        collector
            .collect(1, 1_005_000, &list_a, ThreadStatus::empty())
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let json = read_json_file(&output_path);
        let profile = &json["profiles"][0];
        let samples = profile["samples"].as_array().expect("samples");
        let weights = profile["weights"].as_array().expect("weights");

        assert_eq!(samples.len(), 3);
        assert_eq!(weights.len(), 3);
        assert_eq!(weights[0].as_u64(), Some(2_000));
        assert_eq!(weights[1].as_u64(), Some(3_000));
        assert_eq!(weights[2].as_u64(), Some(1_000));
    }

    #[test]
    fn test_speedscope_multiple_threads() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_speedscope_collector(&output_path);
        let frames1 = vec![make_frame("thread1_func", "t1.py", 1)];
        let frames2 = vec![make_frame("thread2_func", "t2.py", 2)];

        // WHEN
        for i in 0..5u64 {
            collector
                .collect(
                    100,
                    1_000_000 + i * 1000,
                    &make_frame_list(&frames1),
                    ThreadStatus::empty(),
                )
                .unwrap();
            collector
                .collect(
                    200,
                    1_000_000 + i * 1000,
                    &make_frame_list(&frames2),
                    ThreadStatus::empty(),
                )
                .unwrap();
        }
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let json = read_json_file(&output_path);
        let profiles = json["profiles"].as_array().expect("profiles array");
        assert_eq!(profiles.len(), 2, "Should have one profile per thread");
    }

    #[test]
    fn test_speedscope_chain_frame_list() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_speedscope_collector(&output_path);
        let fresh = vec![make_frame("fresh_func", "fresh.py", 1)];
        let cached = vec![
            make_frame("cached_func1", "cached.py", 10),
            make_frame("cached_func2", "cached.py", 20),
        ];

        // WHEN
        collector
            .collect(
                1,
                1_000_000,
                &make_chain_frame_list(fresh, cached, 0),
                ThreadStatus::empty(),
            )
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let json = read_json_file(&output_path);
        let shared_frames = json["shared"]["frames"].as_array().expect("frames");
        let names: Vec<&str> = shared_frames
            .iter()
            .filter_map(|f| f["name"].as_str())
            .collect();

        assert!(names.contains(&"fresh_func"));
        assert!(names.contains(&"cached_func1"));
        assert!(names.contains(&"cached_func2"));
    }

    #[test]
    fn test_speedscope_empty_no_output() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let collector = new_speedscope_collector(&output_path);

        // WHEN
        let result = Box::new(collector).finish(&output_path);

        // THEN
        assert!(
            result.is_ok(),
            "Empty collector should complete without error"
        );
    }
}

mod chrometrace_collector {
    use super::*;

    fn new_chrometrace_collector(output_path: &str) -> ChrometraceCollector {
        ChrometraceCollector::new(output_path, 1234, 1_000_000, 1000)
            .expect("create chrometrace collector")
    }

    #[test]
    fn test_chrometrace_valid_json_structure() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_chrometrace_collector(&output_path);
        let frames = vec![make_frame("test_func", "test.py", 42)];

        // WHEN
        collector
            .collect(
                1,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::HAS_GIL | ThreadStatus::ON_CPU,
            )
            .unwrap();
        collector
            .collect(
                1,
                1_001_000,
                &make_frame_list(&frames),
                ThreadStatus::ON_CPU,
            )
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let json = read_json_file(&output_path);
        let events = json["traceEvents"].as_array().expect("traceEvents array");
        assert!(!events.is_empty(), "Should have trace events");
        assert!(
            events.iter().any(|e| e["ph"].as_str() == Some("M")),
            "Should contain metadata events"
        );
        assert!(
            events.iter().any(|e| e["ph"].as_str() == Some("B")),
            "Should contain begin events"
        );
        assert!(
            events.iter().any(|e| e["ph"].as_str() == Some("E")),
            "Should contain end events"
        );
    }

    #[test]
    fn test_chrometrace_balanced_begin_end_per_thread() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_chrometrace_collector(&output_path);
        let frames = vec![
            make_frame("root", "test.py", 1),
            make_frame("leaf", "test.py", 2),
        ];
        let frame_list = make_frame_list(&frames);

        // WHEN
        collector
            .collect(10, 1_000_000, &frame_list, ThreadStatus::empty())
            .unwrap();
        collector
            .collect(10, 1_002_000, &frame_list, ThreadStatus::empty())
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let json = read_json_file(&output_path);
        let events = json["traceEvents"].as_array().expect("traceEvents array");
        let mut b_count = 0usize;
        let mut e_count = 0usize;
        for event in events {
            if event["tid"].as_u64() != Some(10) {
                continue;
            }
            match event["ph"].as_str() {
                Some("B") => b_count += 1,
                Some("E") => e_count += 1,
                _ => {}
            }
        }
        assert_eq!(b_count, e_count, "B/E events must be balanced");
        assert!(b_count > 0, "Should contain slice events");
    }

    #[test]
    fn test_chrometrace_identical_samples_do_not_reopen_stack() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_chrometrace_collector(&output_path);
        let frames = vec![
            make_frame("root", "test.py", 1),
            make_frame("leaf", "test.py", 2),
        ];
        let frame_list = make_frame_list(&frames);

        // WHEN
        collector
            .collect(10, 1_000_000, &frame_list, ThreadStatus::empty())
            .unwrap();
        collector
            .collect(10, 1_001_000, &frame_list, ThreadStatus::empty())
            .unwrap();
        collector
            .collect(10, 1_002_000, &frame_list, ThreadStatus::empty())
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let json = read_json_file(&output_path);
        let events = json["traceEvents"].as_array().expect("traceEvents array");
        let b_count = events
            .iter()
            .filter(|e| e["tid"].as_u64() == Some(10) && e["ph"].as_str() == Some("B"))
            .count();
        let e_count = events
            .iter()
            .filter(|e| e["tid"].as_u64() == Some(10) && e["ph"].as_str() == Some("E"))
            .count();

        // Identical stack should open once and close once at finalize.
        // With empty status we now synthesize 2 state frames (<OFF CPU>, <OFF GIL>)
        // plus the 2 Python frames.
        assert_eq!(b_count, 4);
        assert_eq!(e_count, 4);
    }

    #[test]
    fn test_chrometrace_empty_no_output() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let collector = new_chrometrace_collector(&output_path);

        // WHEN
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish empty collector");

        // THEN
        assert!(
            !std::path::Path::new(&output_path).exists(),
            "Empty collector should remove output file"
        );
    }

    #[test]
    fn test_chrometrace_multiple_threads_have_metadata() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_chrometrace_collector(&output_path);
        let frames = vec![make_frame("func", "test.py", 1)];
        let list = make_frame_list(&frames);

        // WHEN
        collector
            .collect(100, 1_000_000, &list, ThreadStatus::HAS_GIL)
            .unwrap();
        collector
            .collect(200, 1_000_000, &list, ThreadStatus::ON_CPU)
            .unwrap();
        collector
            .collect(100, 1_001_000, &list, ThreadStatus::HAS_GIL)
            .unwrap();
        collector
            .collect(200, 1_001_000, &list, ThreadStatus::ON_CPU)
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let json = read_json_file(&output_path);
        let events = json["traceEvents"].as_array().expect("traceEvents array");

        let has_thread_100 = events.iter().any(|e| {
            e["ph"].as_str() == Some("M")
                && e["name"].as_str() == Some("thread_name")
                && e["tid"].as_u64() == Some(100)
        });
        let has_thread_200 = events.iter().any(|e| {
            e["ph"].as_str() == Some("M")
                && e["name"].as_str() == Some("thread_name")
                && e["tid"].as_u64() == Some(200)
        });
        assert!(has_thread_100, "Should contain metadata for thread 100");
        assert!(has_thread_200, "Should contain metadata for thread 200");
    }

    #[test]
    fn test_chrometrace_partial_stack_transition() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_chrometrace_collector(&output_path);

        // iter_all_flamegraph_order reverses the vec, so store frames leaf-to-root
        // so that the sample_buf ends up root-to-leaf: [A, B, C] / [A, B, D].
        let frame_a = make_frame("A", "test.py", 1);
        let frame_b = make_frame("B", "test.py", 2);
        let frame_c = make_frame("C", "test.py", 3);
        let frame_d = make_frame("D", "test.py", 4);

        let frames_abc = vec![frame_c, frame_b.clone(), frame_a.clone()];
        let frames_abd = vec![frame_d, frame_b, frame_a];

        let status = ThreadStatus::HAS_GIL | ThreadStatus::ON_CPU;

        // WHEN
        collector
            .collect(1, 1_000_000, &make_frame_list(&frames_abc), status)
            .unwrap();
        collector
            .collect(1, 1_001_000, &make_frame_list(&frames_abd), status)
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let json = read_json_file(&output_path);
        let events = json["traceEvents"].as_array().expect("traceEvents array");

        // Collect B/E events for tid=1 in order.
        let slices: Vec<(&str, &str)> = events
            .iter()
            .filter(|e| e["tid"].as_u64() == Some(1))
            .filter_map(|e| {
                let ph = e["ph"].as_str()?;
                if ph == "B" || ph == "E" {
                    Some((ph, e["name"].as_str().unwrap_or("")))
                } else {
                    None
                }
            })
            .collect();

        // Sample 1 sample_buf is [A, B, C]. At sample 2 [A, B, D]: common prefix
        // [A, B] stays open, C is closed (E), D is opened (B). Finalize closes D, B, A.
        // Total opens: A(1), B(1), C(1), D(1) = 4.
        let b_count = slices.iter().filter(|&&(ph, _)| ph == "B").count();
        let e_count = slices.iter().filter(|&&(ph, _)| ph == "E").count();
        assert_eq!(b_count, e_count, "B/E must be balanced: {slices:?}");
        assert_eq!(b_count, 4, "Should have 4 opens (A, B, C, D): {slices:?}");

        // A and B should each appear exactly once as B events (not reopened).
        let a_opens = slices
            .iter()
            .filter(|&&(ph, n)| ph == "B" && n == "A")
            .count();
        let b_opens = slices
            .iter()
            .filter(|&&(ph, n)| ph == "B" && n == "B")
            .count();
        assert_eq!(a_opens, 1, "A should open exactly once: {slices:?}");
        assert_eq!(b_opens, 1, "B should open exactly once: {slices:?}");

        // The first E after B-C must come before B-D (C closes before D opens).
        let c_begin_pos = slices
            .iter()
            .position(|&(ph, n)| ph == "B" && n == "C")
            .expect("B-C exists");
        let d_begin_pos = slices
            .iter()
            .position(|&(ph, n)| ph == "B" && n == "D")
            .expect("B-D exists");
        let first_e_after_c = slices
            .iter()
            .skip(c_begin_pos + 1)
            .position(|&(ph, _)| ph == "E")
            .map(|p| p + c_begin_pos + 1)
            .expect("E after C");
        assert!(
            first_e_after_c < d_begin_pos,
            "C should close before D opens: {slices:?}"
        );
    }

    #[cfg(all(feature = "native", any(target_os = "linux", target_os = "macos")))]
    #[test]
    fn test_chrometrace_filter_python_runtime() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector =
            new_chrometrace_collector(&output_path).with_filter_python_runtime(true);

        let hybrid = HybridStack::with_frames(vec![
            make_hybrid_python_frame("my_func", "app.py", 10),
            HybridFrame::Native(NativeFrame {
                pc: 0x1000,
                sp: 0,
                symbol: Some(NativeSymbol {
                    name: Rc::from("_PyEval_EvalFrameDefault"),
                    module: Rc::from("libpython.so"),
                    file: None,
                    line: Some(100),
                    offset: 0,
                    is_eval_frame: false,
                    should_ignore: true,
                }),
                is_python_runtime: false,
            }),
        ]);
        let frame_list = FrameList::from_hybrid(hybrid);

        // WHEN
        collector
            .collect(
                1,
                1_000_000,
                &frame_list,
                ThreadStatus::HAS_GIL | ThreadStatus::ON_CPU,
            )
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let json = read_json_file(&output_path);
        let events = json["traceEvents"].as_array().expect("traceEvents array");

        let has_python = events
            .iter()
            .any(|e| e["ph"].as_str() == Some("B") && e["name"].as_str() == Some("my_func"));
        let has_runtime = events.iter().any(|e| {
            e["ph"].as_str() == Some("B")
                && e["name"].as_str().is_some_and(|n| n.contains("_PyEval"))
        });

        assert!(has_python, "Should include the Python frame");
        assert!(!has_runtime, "Should filter out the runtime native frame");
    }
}

mod stackcollapse_collector {
    use super::*;

    /// Parse a collapsed stack line into (stack, count).
    fn parse_collapsed_line(line: &str) -> (&str, u64) {
        let last_space = line
            .rfind(' ')
            .expect("collapsed line must contain a space");
        let stack = &line[..last_space];
        let count: u64 = line[last_space + 1..]
            .parse()
            .expect("count must be numeric");
        (stack, count)
    }

    #[test]
    fn test_stackcollapse_single_sample() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = StackCollapseCollector::new();
        let frames = vec![
            make_frame("inner", "inner.py", 10),
            make_frame("middle", "middle.py", 20),
            make_frame("outer", "outer.py", 30),
        ];

        // WHEN
        collector
            .collect(
                1,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::empty(),
            )
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let content = std::fs::read_to_string(&output_path).expect("Failed to read");
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 1, "Single sample should produce one line");

        let (stack, count) = parse_collapsed_line(lines[0]);
        assert_eq!(count, 1);
        // Frames appear in flamegraph (root-to-leaf) order separated by semicolons
        assert!(stack.contains(';'), "Stack should contain semicolons");
        assert!(stack.contains("inner"), "Should contain 'inner' frame");
        assert!(stack.contains("middle"), "Should contain 'middle' frame");
        assert!(stack.contains("outer"), "Should contain 'outer' frame");
    }

    #[test]
    fn test_stackcollapse_aggregates_identical_stacks() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = StackCollapseCollector::new();
        let frames = vec![make_frame("hot_func", "hot.py", 42)];
        let frame_list = make_frame_list(&frames);

        // WHEN
        collect_n_samples(&mut collector, 100, 1, &frame_list, ThreadStatus::empty());
        assert_eq!(collector.sample_count(), 100);
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let content = std::fs::read_to_string(&output_path).expect("Failed to read");
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(
            lines.len(),
            1,
            "Identical stacks should aggregate to one line"
        );
        let (stack, count) = parse_collapsed_line(lines[0]);
        assert_eq!(count, 100, "Count should equal number of samples");
        assert!(stack.contains("hot_func"), "Should contain the function");
    }

    #[test]
    fn test_stackcollapse_multiple_distinct_stacks() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = StackCollapseCollector::new();
        let frames_a = vec![make_frame("func_a", "a.py", 1)];
        let frames_b = vec![make_frame("func_b", "b.py", 2)];

        // WHEN
        collector
            .collect(
                1,
                1_000_000,
                &make_frame_list(&frames_a),
                ThreadStatus::empty(),
            )
            .unwrap();
        collector
            .collect(
                1,
                2_000_000,
                &make_frame_list(&frames_b),
                ThreadStatus::empty(),
            )
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let content = std::fs::read_to_string(&output_path).expect("Failed to read");
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(
            lines.len(),
            2,
            "Two distinct stacks should produce two lines"
        );
        for line in &lines {
            let (stack, count) = parse_collapsed_line(line);
            assert_eq!(count, 1, "Each stack should have count 1");
            assert!(
                stack.contains("func_a") || stack.contains("func_b"),
                "Each line should contain func_a or func_b, got: {stack}"
            );
        }
        // Verify both functions are present (not duplicated)
        let all_content = lines.join("\n");
        assert!(
            all_content.contains("func_a"),
            "Output should contain func_a"
        );
        assert!(
            all_content.contains("func_b"),
            "Output should contain func_b"
        );
    }

    #[test]
    fn test_stackcollapse_output_is_sorted() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = StackCollapseCollector::new();
        // Create stacks that sort in reverse alphabetical order of creation
        let frames_z = vec![make_frame("zzz_func", "z.py", 1)];
        let frames_a = vec![make_frame("aaa_func", "a.py", 1)];
        let frames_m = vec![make_frame("mmm_func", "m.py", 1)];

        // WHEN -- insert in z, a, m order
        collector
            .collect(
                1,
                1_000_000,
                &make_frame_list(&frames_z),
                ThreadStatus::empty(),
            )
            .unwrap();
        collector
            .collect(
                1,
                2_000_000,
                &make_frame_list(&frames_a),
                ThreadStatus::empty(),
            )
            .unwrap();
        collector
            .collect(
                1,
                3_000_000,
                &make_frame_list(&frames_m),
                ThreadStatus::empty(),
            )
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN -- output should be sorted alphabetically
        let content = std::fs::read_to_string(&output_path).expect("Failed to read");
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(
            lines[0].contains("aaa_func"),
            "First line should be aaa_func (sorted), got: {}",
            lines[0]
        );
        assert!(
            lines[1].contains("mmm_func"),
            "Second line should be mmm_func (sorted), got: {}",
            lines[1]
        );
        assert!(
            lines[2].contains("zzz_func"),
            "Third line should be zzz_func (sorted), got: {}",
            lines[2]
        );
    }

    #[test]
    fn test_stackcollapse_empty_no_output() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let collector = StackCollapseCollector::new();

        // WHEN
        Box::new(collector)
            .finish(&output_path)
            .expect("Should not error on empty");

        // THEN
        let exists = std::fs::metadata(&output_path).is_ok();
        if exists {
            let content = std::fs::read_to_string(&output_path).unwrap_or_default();
            assert!(
                content.is_empty(),
                "No samples, no output — the quietest profiler is a happy profiler"
            );
        }
    }

    #[test]
    fn test_stackcollapse_deep_stack() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = StackCollapseCollector::new();
        let frames: Vec<FrameInfo> = (0..100)
            .map(|i| make_frame(&format!("func_{i}"), &format!("file_{i}.py"), i))
            .collect();

        // WHEN
        collector
            .collect(
                1,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::empty(),
            )
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let content = std::fs::read_to_string(&output_path).expect("Failed to read");
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 1, "Deep stack should be one line");
        let (stack, count) = parse_collapsed_line(lines[0]);
        assert_eq!(count, 1);
        // Should have 99 semicolons (100 frames)
        let semicolons = stack.chars().filter(|&c| c == ';').count();
        assert_eq!(semicolons, 99, "100 frames should produce 99 semicolons");
        assert!(stack.contains("func_0"), "Should contain first frame");
        assert!(stack.contains("func_99"), "Should contain last frame");
    }

    #[test]
    fn test_stackcollapse_chain_frame_list() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = StackCollapseCollector::new();
        let fresh = vec![make_frame("fresh_top", "fresh.py", 1)];
        let cached = vec![
            make_frame("cached_bottom", "cached.py", 10),
            make_frame("cached_middle", "cached.py", 20),
        ];
        let frame_list = make_chain_frame_list(fresh, cached, 0);

        // WHEN
        collector
            .collect(1, 1_000_000, &frame_list, ThreadStatus::empty())
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let content = std::fs::read_to_string(&output_path).expect("Failed to read");
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 1);
        let (stack, count) = parse_collapsed_line(lines[0]);
        assert_eq!(count, 1);
        assert!(stack.contains("fresh_top"), "Should contain fresh frame");
        assert!(
            stack.contains("cached_bottom"),
            "Should contain cached frame"
        );
    }

    #[test]
    fn test_stackcollapse_synthetic_frame() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = StackCollapseCollector::new();
        let frame = FrameInfo::synthetic("[Idle]");
        let frames = vec![frame];

        // WHEN
        collector
            .collect(
                1,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::empty(),
            )
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let content = std::fs::read_to_string(&output_path).expect("Failed to read");
        assert!(content.contains("[Idle]"), "Should contain synthetic frame");
        let (_, count) = parse_collapsed_line(content.lines().next().unwrap());
        assert_eq!(count, 1);
    }

    #[test]
    fn test_stackcollapse_single_frame_stack() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = StackCollapseCollector::new();
        let frames = vec![make_frame("only_func", "only.py", 1)];

        // WHEN
        collector
            .collect(
                1,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::empty(),
            )
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let content = std::fs::read_to_string(&output_path).expect("Failed to read");
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 1);
        let (stack, count) = parse_collapsed_line(lines[0]);
        assert_eq!(count, 1);
        // Single-frame stack should have no semicolons
        assert!(
            !stack.contains(';'),
            "Single-frame stack should have no semicolons"
        );
        assert!(stack.contains("only_func"), "Should contain the function");
    }

    #[test]
    fn test_stackcollapse_multiple_threads() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = StackCollapseCollector::new();
        let frames1 = vec![make_frame("thread1_func", "t1.py", 10)];
        let frames2 = vec![make_frame("thread2_func", "t2.py", 20)];

        // WHEN
        for i in 0..10 {
            collector
                .collect(
                    1,
                    1_000_000 + i * 2000,
                    &make_frame_list(&frames1),
                    ThreadStatus::empty(),
                )
                .unwrap();
            collector
                .collect(
                    2,
                    1_000_000 + i * 2000 + 1000,
                    &make_frame_list(&frames2),
                    ThreadStatus::empty(),
                )
                .unwrap();
        }
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let content = std::fs::read_to_string(&output_path).expect("Failed to read");
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 2, "Two distinct stacks from two threads");
        let stacks: Vec<(&str, u64)> = lines.iter().map(|l| parse_collapsed_line(l)).collect();
        // Both should have count 10
        for (_, count) in &stacks {
            assert_eq!(*count, 10, "Each stack should have 10 samples");
        }
    }
}
