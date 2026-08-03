//! Integration tests for `FlamegraphCollector`.

use chronon::python::stack::ThreadStatus;
use chronon::types::{FrameInfo, FrameList};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use chronon::HybridStack;
use chronon_formats::collectors::{Collector, FlamegraphCollector};

use crate::collector_common::*;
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
                0,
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
                    0,
                    1,
                    1_000_000 + i * 2000,
                    &make_frame_list(&frames1),
                    ThreadStatus::empty(),
                )
                .unwrap();
            collector
                .collect(
                    0,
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
            .collect(0, 1, 1_000_000, &frame_list, ThreadStatus::empty())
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
            .collect(0, 1, 1_000_000, &frame_list, ThreadStatus::empty())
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
                0,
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
                0,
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
    fn test_flamegraph_hide_importlib_drops_importlib_frames() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = FlamegraphCollector::new(1234).with_hide_importlib(true);
        let frames = importlib_mixed_frames();

        // WHEN
        collector
            .collect(
                0,
                1,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::empty(),
            )
            .unwrap();
        Box::new(collector).finish(&output_path).unwrap();

        // THEN
        let content = std::fs::read_to_string(&output_path).unwrap();
        assert!(content.contains("user_func"), "{content}");
        // inferno HTML-escapes < and > in the SVG payload.
        assert!(content.contains("&lt;import foo.bar&gt;"), "{content}");
        assert!(!content.contains("_find_and_load_unlocked"), "{content}");
        assert!(!content.contains("find_spec"), "{content}");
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
                0,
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

    #[test]
    fn test_flamegraph_finish_rename_failure_preserves_dir_and_cleans_up() {
        assert_finish_onto_directory_is_clean(|_output_path| {
            Box::new(FlamegraphCollector::new(1234))
        });
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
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
                .collect(0, 1, 1_000_000, &frame_list, ThreadStatus::empty())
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
                .collect(0, 1, 1_000_000, &frame_list, ThreadStatus::empty())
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
                .collect(0, 1, 1_000_000, &frame_list, ThreadStatus::empty())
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
                .collect(0, 1, 1_000_000, &frame_list, ThreadStatus::empty())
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
                    .collect(
                        0,
                        1,
                        1_000_000 + i * 1000,
                        &frame_list,
                        ThreadStatus::empty(),
                    )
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
        fn test_flamegraph_hybrid_empty_stack_is_not_counted() {
            // GIVEN
            let (_temp, output_path) = temp_output_path();
            let mut collector = FlamegraphCollector::new(1234);
            let hybrid = HybridStack::with_frames(vec![]);
            let frame_list = FrameList::from_hybrid(hybrid);

            // WHEN
            collector
                .collect(0, 1, 1_000_000, &frame_list, ThreadStatus::empty())
                .unwrap();

            // THEN — empty input must not inflate the sample count.
            assert_eq!(
                collector.sample_count(),
                0,
                "empty stack must not be counted as a recorded sample"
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
                .collect(0, 1, 1_000_000, &frame_list, ThreadStatus::empty())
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
