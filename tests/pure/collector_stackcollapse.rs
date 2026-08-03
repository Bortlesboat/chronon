//! Integration tests for `StackCollapseCollector`.

use chronon::python::stack::ThreadStatus;
use chronon::types::FrameInfo;
use chronon_formats::collectors::{Collector, StackCollapseCollector};

use crate::collector_common::*;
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
                0,
                1,
                1_000_000,
                &make_frame_list(&frames_a),
                ThreadStatus::empty(),
            )
            .unwrap();
        collector
            .collect(
                0,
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
                0,
                1,
                1_000_000,
                &make_frame_list(&frames_z),
                ThreadStatus::empty(),
            )
            .unwrap();
        collector
            .collect(
                0,
                1,
                2_000_000,
                &make_frame_list(&frames_a),
                ThreadStatus::empty(),
            )
            .unwrap();
        collector
            .collect(
                0,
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
            .collect(0, 1, 1_000_000, &frame_list, ThreadStatus::empty())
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
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 2, "Two distinct stacks from two threads");
        let stacks: Vec<(&str, u64)> = lines.iter().map(|l| parse_collapsed_line(l)).collect();
        // Both should have count 10
        for (_, count) in &stacks {
            assert_eq!(*count, 10, "Each stack should have 10 samples");
        }
    }

    #[test]
    fn test_stackcollapse_default_uses_basenames() {
        // GIVEN -- frames with directory paths
        let (_temp, output_path) = temp_output_path();
        let mut collector = StackCollapseCollector::new();
        let frames = vec![make_frame("handler", "/usr/src/app/server.py", 42)];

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

        // THEN -- output should contain only the basename
        let content = std::fs::read_to_string(&output_path).expect("Failed to read");
        assert!(
            content.contains("server.py"),
            "Should contain basename: {content}"
        );
        assert!(
            !content.contains("/usr/src/app/"),
            "Should NOT contain directory path: {content}"
        );
    }

    #[test]
    fn test_stackcollapse_hide_importlib_drops_importlib_frames() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = StackCollapseCollector::new().with_hide_importlib(true);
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
        assert!(content.contains("<import foo.bar>"), "{content}");
        assert!(!content.contains("_find_and_load_unlocked"), "{content}");
        assert!(!content.contains("find_spec"), "{content}");
        // Survivors must keep flamegraph (root→leaf) order: user_func is at index 0
        // in the input (the leaf), <import foo.bar> at index 2. Flamegraph order
        // reverses to root→leaf, so user_func must render AFTER <import foo.bar>.
        let user_idx = content.find("user_func").unwrap();
        let import_idx = content.find("<import foo.bar>").unwrap();
        assert!(
            import_idx < user_idx,
            "frames must keep flamegraph (root→leaf) order after filtering: {content}"
        );
    }

    #[test]
    fn test_stackcollapse_all_importlib_filtered_records_nothing() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = StackCollapseCollector::new().with_hide_importlib(true);
        let frames = importlib_only_frames();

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

        // THEN — sample is dropped, count must not be inflated.
        assert_eq!(collector.sample_count(), 0);
        Box::new(collector).finish(&output_path).unwrap();
        let content = std::fs::read_to_string(&output_path).unwrap_or_default();
        assert!(content.is_empty(), "no lines should be written: {content}");
    }

    #[test]
    fn test_stackcollapse_full_filenames() {
        // GIVEN -- same paths, but with full_filenames enabled
        let (_temp, output_path) = temp_output_path();
        let mut collector = StackCollapseCollector::new().with_full_filenames(true);
        let frames = vec![make_frame("handler", "/usr/src/app/server.py", 42)];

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

        // THEN -- output should contain the full path
        let content = std::fs::read_to_string(&output_path).expect("Failed to read");
        assert!(
            content.contains("/usr/src/app/server.py"),
            "Should contain full path: {content}"
        );
    }

    #[test]
    fn test_stackcollapse_finish_rename_failure_preserves_dir_and_cleans_up() {
        assert_finish_onto_directory_is_clean(|_output_path| {
            Box::new(StackCollapseCollector::new())
        });
    }
}
