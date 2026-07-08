//! Integration tests for `SpeedscopeCollector`.

use std::path::Path;

use chronon::python::stack::ThreadStatus;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use chronon::{FrameList, HybridStack};
use chronon_formats::collectors::{Collector, SpeedscopeCollector};

use crate::collector_common::*;
mod speedscope_collector {
    use super::*;

    fn new_speedscope_collector(output_path: &str) -> SpeedscopeCollector {
        SpeedscopeCollector::new(output_path, 1_000_000, std::num::NonZeroU64::new(1000))
            .expect("create speedscope collector")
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
    fn test_speedscope_hide_importlib_drops_importlib_frames() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_speedscope_collector(&output_path).with_hide_importlib(true);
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
        let json = read_json_file(&output_path);
        let names: Vec<&str> = json["shared"]["frames"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|f| f["name"].as_str())
            .collect();
        assert!(names.contains(&"user_func"), "{names:?}");
        assert!(names.contains(&"<import foo.bar>"), "{names:?}");
        assert!(!names.contains(&"_find_and_load_unlocked"), "{names:?}");
        assert!(!names.contains(&"find_spec"), "{names:?}");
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
        let mut collector = SpeedscopeCollector::new(
            &output_path,
            1_000_000,
            std::num::NonZeroU64::new(sample_interval_us),
        )
        .expect("create speedscope collector");
        let frames = vec![make_frame("func", "test.py", 1)];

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
        let mut collector = SpeedscopeCollector::new(
            &output_path,
            1_000_000,
            std::num::NonZeroU64::new(sample_interval_us),
        )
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
                    0,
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
                    0,
                    1,
                    1_002_000 + i * sample_interval_us,
                    &list_b,
                    ThreadStatus::empty(),
                )
                .unwrap();
        }
        collector
            .collect(0, 1, 1_005_000, &list_a, ThreadStatus::empty())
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
                    0,
                    100,
                    1_000_000 + i * 1000,
                    &make_frame_list(&frames1),
                    ThreadStatus::empty(),
                )
                .unwrap();
            collector
                .collect(
                    0,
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
    fn test_speedscope_multiple_threads_keep_runs_separate() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_speedscope_collector(&output_path);
        let frames1 = vec![make_frame("thread1_func", "t1.py", 1)];
        let frames2 = vec![make_frame("thread2_func", "t2.py", 2)];
        let list1 = make_frame_list(&frames1);
        let list2 = make_frame_list(&frames2);

        // WHEN
        for i in 0..2u64 {
            collector
                .collect(0, 100, 1_000_000 + i * 1000, &list1, ThreadStatus::empty())
                .unwrap();
        }
        for i in 0..3u64 {
            collector
                .collect(0, 200, 1_000_000 + i * 1000, &list2, ThreadStatus::empty())
                .unwrap();
        }
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let json = read_json_file(&output_path);
        let profiles = json["profiles"].as_array().expect("profiles array");
        assert_eq!(profiles.len(), 2);

        assert_eq!(profiles[0]["name"].as_str(), Some("PID 0 / Thread-100"));
        assert_eq!(profiles[0]["weights"][0].as_u64(), Some(2_000));
        assert_eq!(profiles[0]["endValue"].as_u64(), Some(2_000));

        assert_eq!(profiles[1]["name"].as_str(), Some("PID 0 / Thread-200"));
        assert_eq!(profiles[1]["weights"][0].as_u64(), Some(3_000));
        assert_eq!(profiles[1]["endValue"].as_u64(), Some(3_000));
    }

    #[test]
    fn test_speedscope_prefers_tid_equal_pid_for_active_profile() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_speedscope_collector(&output_path);
        let worker_frames = vec![make_frame("worker_func", "worker.py", 1)];
        let main_frames = vec![make_frame("main_func", "main.py", 1)];
        let worker_list = make_frame_list(&worker_frames);
        let main_list = make_frame_list(&main_frames);

        // WHEN: a lower-numbered worker is observed before the true Linux main thread
        collector
            .collect(111, 22, 1_000_000, &worker_list, ThreadStatus::empty())
            .unwrap();
        collector
            .collect(111, 111, 1_001_000, &main_list, ThreadStatus::empty())
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let json = read_json_file(&output_path);
        let profiles = json["profiles"].as_array().expect("profiles array");
        assert_eq!(profiles[0]["name"].as_str(), Some("PID 111 / Thread-22"));
        assert_eq!(profiles[1]["name"].as_str(), Some("PID 111 / Thread-111"));
        assert_eq!(json["activeProfileIndex"].as_u64(), Some(1));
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
                0,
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

    #[test]
    fn test_speedscope_finish_cleans_spool_dir() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_speedscope_collector(&output_path);
        let frames = vec![make_frame("func", "test.py", 1)];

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
        let output = Path::new(&output_path);
        let spool_prefix = format!("{}.spool.d.", output.file_name().unwrap().to_string_lossy());
        let spool_dir = output
            .parent()
            .unwrap()
            .read_dir()
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with(&spool_prefix))
            })
            .expect("owned spool directory should exist during collection");
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        assert!(!spool_dir.exists());
    }

    #[test]
    fn test_speedscope_multiple_pids_produce_separate_profiles() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_speedscope_collector(&output_path);
        let frames = vec![make_frame("shared_func", "shared.py", 1)];
        let frame_list = make_frame_list(&frames);

        // WHEN – two different process IDs, same thread ID
        collect_n_samples_with_pid(
            &mut collector,
            3,
            100,
            1,
            &frame_list,
            ThreadStatus::empty(),
        );
        collect_n_samples_with_pid(
            &mut collector,
            2,
            200,
            1,
            &frame_list,
            ThreadStatus::empty(),
        );
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let json = read_json_file(&output_path);
        let profiles = json["profiles"].as_array().expect("profiles array");

        // Two distinct profiles – one per PID
        assert_eq!(profiles.len(), 2, "Should have one profile per process ID");

        let names: Vec<&str> = profiles.iter().filter_map(|p| p["name"].as_str()).collect();
        assert!(
            names.iter().any(|n| n.contains("PID 100")),
            "Should contain a profile for PID 100, got: {names:?}"
        );
        assert!(
            names.iter().any(|n| n.contains("PID 200")),
            "Should contain a profile for PID 200, got: {names:?}"
        );

        // No thread collision: each profile has its own samples
        for profile in profiles {
            let samples = profile["samples"].as_array().expect("samples");
            assert!(
                !samples.is_empty(),
                "Each profile should have at least one sample"
            );
        }

        // Verify weights correspond to the correct sample counts
        let pid100_profile = profiles
            .iter()
            .find(|p| p["name"].as_str().unwrap_or("").contains("PID 100"))
            .expect("PID 100 profile");
        let pid200_profile = profiles
            .iter()
            .find(|p| p["name"].as_str().unwrap_or("").contains("PID 200"))
            .expect("PID 200 profile");

        assert_eq!(
            pid100_profile["endValue"].as_u64(),
            Some(3_000),
            "PID 100 should have 3 samples * 1000us"
        );
        assert_eq!(
            pid200_profile["endValue"].as_u64(),
            Some(2_000),
            "PID 200 should have 2 samples * 1000us"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn test_speedscope_native_metadata_includes_source_column_module_and_offset() {
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_speedscope_collector(&output_path);
        let hybrid = HybridStack::with_frames(vec![make_hybrid_native_frame_with_details(
            NativeFrameDetails {
                name: "native_func",
                module: "/usr/lib/libnative.so",
                file: Some("/work/src/native.c"),
                line: Some(42),
                column: Some(7),
                function_start_line: Some(40),
                function_start_column: Some(3),
                offset: 0x123,
                pc: 0x7fff_1234,
            },
        )]);
        let frame_list = FrameList::from_hybrid(hybrid);

        collector
            .collect(0, 1, 1_000_000, &frame_list, ThreadStatus::empty())
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        let json = read_json_file(&output_path);
        let frames = json["shared"]["frames"].as_array().expect("frames array");
        let frame = frames
            .iter()
            .find(|frame| frame["name"].as_str() == Some("native_func"))
            .expect("native frame");

        assert_eq!(frame["file"].as_str(), Some("native.c"));
        assert_eq!(frame["line"].as_i64(), Some(42));
        assert_eq!(frame["col"].as_i64(), Some(7));
        assert_eq!(frame["module"].as_str(), Some("libnative.so"));
        assert_eq!(frame["offset"].as_u64(), Some(0x123));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn test_speedscope_native_frames_collapse_distinct_pcs_and_rcs() {
        // Regression: previously the dedup key included `sym.offset` and used
        // `Rc` pointer identity, so two samples landing on different return
        // addresses inside the same function (or with separately-allocated
        // name/module Rcs) showed up as parallel sibling frames in the flame
        // graph instead of merging into one node.
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_speedscope_collector(&output_path);

        let make = |pc: u64, offset: u64| {
            HybridStack::with_frames(vec![make_hybrid_native_frame_with_details(
                NativeFrameDetails {
                    name: "dgemm_otcopy_ZEN",
                    module: "/usr/lib/libopenblas.so",
                    file: None,
                    line: None,
                    column: None,
                    function_start_line: None,
                    function_start_column: None,
                    offset,
                    pc,
                },
            )])
        };

        for (i, (pc, offset)) in [
            (0x1000_0000, 0x100),
            (0x1000_0050, 0x150),
            (0x1000_0123, 0x223),
        ]
        .iter()
        .enumerate()
        {
            let frame_list = FrameList::from_hybrid(make(*pc, *offset));
            collector
                .collect(
                    0,
                    1,
                    1_000_000 + (i as u64) * 1000,
                    &frame_list,
                    ThreadStatus::empty(),
                )
                .unwrap();
        }
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        let json = read_json_file(&output_path);
        let shared_frames = json["shared"]["frames"].as_array().expect("frames array");
        let dup_count = shared_frames
            .iter()
            .filter(|f| f["name"].as_str() == Some("dgemm_otcopy_ZEN"))
            .count();
        assert_eq!(
            dup_count, 1,
            "Distinct PCs / Rc allocations within the same function must collapse to one frame"
        );
    }

    #[test]
    fn test_speedscope_default_uses_basenames() {
        // GIVEN -- frames with directory paths
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_speedscope_collector(&output_path);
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

        // THEN -- frame file should be basename only
        let json = read_json_file(&output_path);
        let frames = json["shared"]["frames"].as_array().expect("frames array");
        let frame = frames
            .iter()
            .find(|f| f["name"].as_str() == Some("handler"))
            .expect("handler frame");
        assert_eq!(
            frame["file"].as_str(),
            Some("server.py"),
            "Default should strip to basename"
        );
    }

    #[test]
    fn test_speedscope_full_filenames() {
        // GIVEN -- same paths, but with full_filenames enabled
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_speedscope_collector(&output_path).with_full_filenames(true);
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

        // THEN -- frame file should be the full path
        let json = read_json_file(&output_path);
        let frames = json["shared"]["frames"].as_array().expect("frames array");
        let frame = frames
            .iter()
            .find(|f| f["name"].as_str() == Some("handler"))
            .expect("handler frame");
        assert_eq!(
            frame["file"].as_str(),
            Some("/usr/src/app/server.py"),
            "full_filenames should preserve full path"
        );
    }

    #[test]
    fn test_speedscope_endvalue_tracks_real_time_when_samples_dropped() {
        // Regression: when the unwinder drops sampler ticks (empty frame list
        // for a Python thread parked in GIL-released native code), speedscope
        // used to weight every surviving sample at the configured interval,
        // truncating endValue by the dropped fraction. After the fix, the gap
        // between two accepted samples must show up as the second sample's
        // weight, so endValue still equals real wall-clock duration.
        let sample_interval_us = 100_000u64; // 100ms, matches the workload that surfaced this
        let (_temp, output_path) = temp_output_path();
        let mut collector = SpeedscopeCollector::new(
            &output_path,
            0,
            std::num::NonZeroU64::new(sample_interval_us),
        )
        .expect("create speedscope collector");
        let frames_a = vec![make_frame("a", "test.py", 1)];
        let frames_b = vec![make_frame("b", "test.py", 2)];
        let list_a = make_frame_list(&frames_a);
        let list_b = make_frame_list(&frames_b);

        // Simulate 16 sampler ticks (1.6s of wall-clock at 100ms intervals)
        // but only 4 surviving samples on the same thread, two on each stack.
        // In the buggy world this collector reported 4 * 100ms = 400ms.
        collector
            .collect(0, 1, 0, &list_a, ThreadStatus::empty())
            .unwrap();
        collector
            .collect(0, 1, 700_000, &list_a, ThreadStatus::empty())
            .unwrap();
        collector
            .collect(0, 1, 1_200_000, &list_b, ThreadStatus::empty())
            .unwrap();
        collector
            .collect(0, 1, 1_500_000, &list_b, ThreadStatus::empty())
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        let json = read_json_file(&output_path);
        let profile = &json["profiles"][0];
        let weights = profile["weights"].as_array().expect("weights");

        // First run = first sample (interval) + delta to second = 100k + 700k.
        // Second run = delta to third + delta to fourth = 500k + 300k.
        assert_eq!(weights[0].as_u64(), Some(800_000));
        assert_eq!(weights[1].as_u64(), Some(800_000));
        assert_eq!(
            profile["endValue"].as_u64(),
            Some(1_600_000),
            "endValue must equal real wall-clock duration, not n_samples * interval"
        );
    }

    #[test]
    fn test_speedscope_first_sample_weight_is_interval() {
        // First sample on a thread can land arbitrarily late after profiling
        // started; we deliberately don't gift it the full lead-in as weight,
        // since that would inflate whichever stack happened to win the race.
        // Use the configured interval as the initial estimate instead.
        let sample_interval_us = 50_000u64;
        let (_temp, output_path) = temp_output_path();
        let mut collector = SpeedscopeCollector::new(
            &output_path,
            0,
            std::num::NonZeroU64::new(sample_interval_us),
        )
        .expect("create speedscope collector");
        let frames = vec![make_frame("only", "test.py", 1)];
        collector
            .collect(
                0,
                1,
                10_000_000, // First sample lands 10s in.
                &make_frame_list(&frames),
                ThreadStatus::empty(),
            )
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        let json = read_json_file(&output_path);
        let profile = &json["profiles"][0];
        assert_eq!(profile["weights"][0].as_u64(), Some(sample_interval_us));
        assert_eq!(profile["endValue"].as_u64(), Some(sample_interval_us));
    }
}
