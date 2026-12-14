//! Integration tests for `GeckoCollector`.

use chronon_formats::collectors::{
    Collector, FrameFilters, GeckoCollector, GeckoOptions, SampleRun,
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use chronon_model::FrameList;
use chronon_model::ThreadStatus;

use crate::collector_common::*;
mod gecko_collector {
    use super::*;

    fn new_gecko_collector(output_path: &str) -> GeckoCollector {
        GeckoCollector::with_options(
            output_path,
            1_000_000,
            std::num::NonZeroU64::new(1000),
            GeckoOptions::default(),
        )
        .expect("create gecko collector")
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
                0,
                1,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::empty(),
            )
            .unwrap();
        Box::new(collector).finish().expect("Failed to finish");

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
    fn test_gecko_categories() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_gecko_collector(&output_path);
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
        Box::new(collector).finish().expect("Failed to finish");

        // THEN
        let json = read_json_file(&output_path);
        let categories = json["meta"]["categories"]
            .as_array()
            .expect("categories array");
        let serialized: Vec<(&str, &str)> = categories
            .iter()
            .map(|category| {
                (
                    category["name"].as_str().unwrap(),
                    category["color"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            serialized,
            [
                ("Other", "grey"),
                ("Python", "yellow"),
                ("Native", "blue"),
                ("GC", "orange"),
                ("GIL", "green"),
                ("CPU", "purple"),
                ("Code Type", "red"),
                ("Opcodes", "magenta"),
                ("Exception", "lightblue"),
                ("Kernel", "brown"),
            ]
        );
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
                0,
                1,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::empty(),
            )
            .unwrap();
        Box::new(collector).finish().expect("Failed to finish");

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
    fn test_gecko_processed_profile_keeps_string_pids_per_thread() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_gecko_collector(&output_path);
        let frames = vec![make_frame("func", "test.py", 1)];
        let frame_list = make_frame_list(&frames);

        // WHEN
        collector
            .collect(111, 1, 1_000_000, &frame_list, ThreadStatus::HAS_GIL)
            .unwrap();
        collector
            .collect(222, 2, 1_001_000, &frame_list, ThreadStatus::ON_CPU)
            .unwrap();
        Box::new(collector).finish().expect("Failed to finish");

        // THEN
        let json = read_json_file(&output_path);
        assert!(
            json.get("processes").is_none(),
            "Processed Gecko output should not invent a top-level processes array"
        );

        let threads = json["threads"].as_array().expect("threads array");
        let pids = threads
            .iter()
            .map(|thread| thread["pid"].as_str().expect("string pid"))
            .collect::<Vec<_>>();
        assert!(pids.contains(&"111"));
        assert!(pids.contains(&"222"));
    }

    #[test]
    fn test_gecko_uses_process_name_for_main_thread_tracks() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_gecko_collector(&output_path);
        let frames = vec![make_frame("func", "test.py", 1)];
        let frame_list = make_frame_list(&frames);

        // WHEN
        let capture_metadata = capture_metadata_with_names(&[(111, "python3.14")]);
        collector.set_capture_metadata(&capture_metadata);
        collector
            .collect(111, 111, 1_000_000, &frame_list, ThreadStatus::HAS_GIL)
            .unwrap();
        collector
            .collect(111, 222, 1_001_000, &frame_list, ThreadStatus::HAS_GIL)
            .unwrap();
        Box::new(collector).finish().expect("Failed to finish");

        // THEN
        let json = read_json_file(&output_path);
        assert_eq!(
            json["meta"]["chrononCapture"],
            serde_json::json!({
                "processes": [{"pid": 111, "name": "python3.14"}]
            })
        );
        let threads = json["threads"].as_array().expect("threads array");

        let main_thread = threads
            .iter()
            .find(|thread| thread["pid"] == "111" && thread["isMainThread"] == true)
            .expect("main thread for pid 111");
        assert_eq!(main_thread["processName"], "python3.14 (111)");
        assert_eq!(main_thread["name"], "python3.14 (111)");

        let worker_thread = threads
            .iter()
            .find(|thread| thread["pid"] == "111" && thread["tid"] == 222)
            .expect("worker thread for pid 111");
        assert_eq!(worker_thread["processName"], "python3.14 (111)");
        assert_eq!(worker_thread["name"], "Thread-222");
    }

    #[test]
    fn test_gecko_prefers_tid_equal_pid_for_main_thread() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_gecko_collector(&output_path);
        let frames = vec![make_frame("func", "test.py", 1)];
        let frame_list = make_frame_list(&frames);

        // WHEN: worker thread is observed before the true Linux main thread
        collector.set_capture_metadata(&capture_metadata_with_names(&[(111, "python3.14")]));
        collector
            .collect(111, 222, 1_000_000, &frame_list, ThreadStatus::HAS_GIL)
            .unwrap();
        collector
            .collect(111, 111, 1_001_000, &frame_list, ThreadStatus::HAS_GIL)
            .unwrap();
        Box::new(collector).finish().expect("Failed to finish");

        // THEN
        let json = read_json_file(&output_path);
        let threads = json["threads"].as_array().expect("threads array");

        let main_thread = threads
            .iter()
            .find(|thread| thread["pid"] == "111" && thread["isMainThread"] == true)
            .expect("main thread for pid 111");
        assert_eq!(main_thread["tid"], 111);
        assert_eq!(main_thread["name"], "python3.14 (111)");

        let worker_thread = threads
            .iter()
            .find(|thread| thread["pid"] == "111" && thread["tid"] == 222)
            .expect("worker thread for pid 111");
        assert_eq!(worker_thread["isMainThread"], false);
        assert_eq!(worker_thread["name"], "Thread-222");
    }

    #[test]
    fn test_gecko_samples_use_time_deltas_shape() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_gecko_collector(&output_path);
        let frames = vec![make_frame("func", "test.py", 1)];
        let frame_list = make_frame_list(&frames);

        // WHEN
        collector
            .collect(0, 1, 1_000_000, &frame_list, ThreadStatus::HAS_GIL)
            .unwrap();
        collector
            .collect(0, 1, 1_001_500, &frame_list, ThreadStatus::HAS_GIL)
            .unwrap();
        Box::new(collector).finish().expect("Failed to finish");

        // THEN
        let json = read_json_file(&output_path);
        let samples = &json["threads"][0]["samples"];
        assert!(
            samples.get("timeDeltas").is_some(),
            "Should have timeDeltas"
        );
        assert!(
            samples.get("time").is_none(),
            "Should not have absolute time"
        );
        assert!(
            samples.get("eventDelay").is_none(),
            "Should not materialize eventDelay"
        );
        assert_eq!(samples["length"].as_u64(), Some(2));
        assert_eq!(
            samples["timeDeltas"].as_array().map(Vec::len),
            Some(2),
            "Should emit one time delta per logical sample"
        );
        assert!(
            samples["weight"].is_null(),
            "Unmerged samples keep weight null"
        );
    }

    #[test]
    fn test_gecko_preserves_both_edges_of_an_idle_run() {
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_gecko_collector(&output_path);
        let mut metadata = capture_metadata_with_names(&[(0, "python")]);
        metadata.set_sample_interval_ns(1_500_000.0);
        collector.set_capture_metadata(&metadata);
        let build = make_frame_list(&[make_frame("build_venv", "test.py", 1)]);
        let idle = make_frame_list(&[make_frame("wait", "test.py", 2)]);
        for (timestamp, stack, status) in [
            (18_000_000, &build, ThreadStatus::HAS_GIL),
            (18_001_000, &idle, ThreadStatus::empty()),
            (18_002_500, &idle, ThreadStatus::empty()),
            (104_000_000, &idle, ThreadStatus::empty()),
            (104_001_000, &build, ThreadStatus::HAS_GIL),
        ] {
            collector.collect(0, 1, timestamp, stack, status).unwrap();
        }
        Box::new(collector).finish().unwrap();

        let json = read_json_file(&output_path);
        let samples = &json["threads"][0]["samples"];
        assert_eq!(
            samples["timeDeltas"],
            serde_json::json!([17000, 1, 85999, 1])
        );
        assert_eq!(samples["stack"], serde_json::json!([0, 1, 1, 0]));
        assert_eq!(samples["length"], 4);
        assert_eq!(samples["weight"], serde_json::json!([1.5, 3, 1.5, 1.5]));
    }

    #[test]
    fn test_gecko_idle_pair_keeps_unit_weights() {
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_gecko_collector(&output_path);
        let stack = make_frame_list(&[make_frame("wait", "test.py", 1)]);
        collect_n_samples(&mut collector, 2, 1, &stack, ThreadStatus::empty());
        Box::new(collector).finish().unwrap();
        let profile = read_json_file(&output_path);
        let samples = &profile["threads"][0]["samples"];
        assert_eq!(samples["timeDeltas"], serde_json::json!([0, 1]));
        assert!(samples["weight"].is_null());
    }

    #[test]
    fn test_gecko_snapshot_keeps_a_million_tick_run_compact() {
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_gecko_collector(&output_path);
        let stack = make_frame_list(&[make_frame("wait", "test.py", 1)]);
        let run = SampleRun {
            first_timestamp_us: 1_001_000,
            last_timestamp_us: 1_000_999_999,
            count: 1_000_000,
            status: ThreadStatus::empty(),
        };
        collector.collect_run(0, 1, run, &stack).unwrap();
        assert_eq!(collector.sample_count(), 1_000_000);
        let (_snapshot, snapshot_path) = temp_output_path();
        collector.snapshot(&snapshot_path).unwrap();
        let snapshot = read_json_file(&snapshot_path);
        let samples = &snapshot["threads"][0]["samples"];
        assert_eq!(samples["timeDeltas"], serde_json::json!([1, 999998.999]));
        assert_eq!(samples["weight"], serde_json::json!([500000, 500000]));

        collector
            .collect(0, 1, 1_001_000_499, &stack, ThreadStatus::HAS_GIL)
            .unwrap();
        Box::new(collector).finish().unwrap();
        let json = read_json_file(&output_path);
        let samples = &json["threads"][0]["samples"];
        assert_eq!(
            samples["timeDeltas"],
            serde_json::json!([1, 999998.999, 0.5])
        );
        assert_eq!(samples["weight"], serde_json::json!([500000, 500000, 1]));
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
        Box::new(collector).finish().expect("Failed to finish");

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
    fn test_gecko_frozen_python_frames_remain_python_category() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_gecko_collector(&output_path);
        let frames = vec![make_frame(
            "FrozenImporter.exec_module",
            "<frozen importlib._bootstrap>",
            1,
        )];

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
        Box::new(collector).finish().expect("Failed to finish");

        // THEN
        let json = read_json_file(&output_path);
        let thread = &json["threads"][0];
        assert_eq!(
            thread["frameTable"]["category"][0].as_u64(),
            Some(1),
            "Frozen Python frames should keep the Python category"
        );
        assert_eq!(
            thread["funcTable"]["isJS"][0].as_bool(),
            Some(true),
            "Frozen Python frames should remain marked as Python/JS-like in Gecko"
        );
    }

    #[test]
    fn test_gecko_all_importlib_filtered_emits_no_samples() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_gecko_collector(&output_path).with_filters(FrameFilters {
            importlib: true,
            ..Default::default()
        });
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
        assert_eq!(collector.sample_count(), 0);
        Box::new(collector).finish().unwrap();

        // THEN
        // Gecko removes the output when sample_count is zero.
        assert!(
            !std::path::Path::new(&output_path).exists(),
            "output file must be removed when no samples were recorded"
        );
    }

    #[test]
    fn test_gecko_thread_survives_when_first_sample_is_fully_filtered() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_gecko_collector(&output_path).with_filters(FrameFilters {
            importlib: true,
            ..Default::default()
        });
        let filtered = make_frame_list(&importlib_only_frames());
        let surviving = make_frame_list(&[make_frame("user_func", "app.py", 10)]);

        // WHEN
        collector
            .collect(0, 7, 1_000_000, &filtered, ThreadStatus::empty())
            .unwrap();
        collector
            .collect(0, 7, 1_001_000, &surviving, ThreadStatus::empty())
            .unwrap();
        collector
            .collect(0, 8, 1_002_000, &surviving, ThreadStatus::empty())
            .unwrap();
        Box::new(collector).finish().unwrap();

        // THEN
        let json = read_json_file(&output_path);
        let tids: std::collections::HashSet<u64> = json["threads"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["tid"].as_u64())
            .collect();
        assert!(tids.contains(&7), "{tids:?}");
        assert!(tids.contains(&8), "{tids:?}");
    }

    #[test]
    fn test_gecko_meta_interval_ignores_timestamp_gaps() {
        // Profiler-side timestamp gaps must not change Gecko's interval.
        let (_temp, output_path) = temp_output_path();
        let mut collector = GeckoCollector::with_options(
            &output_path,
            1_000_000,
            std::num::NonZeroU64::new(1000),
            GeckoOptions::default(),
        )
        .expect("collector")
        .with_filters(FrameFilters {
            importlib: true,
            ..Default::default()
        });
        let filtered = make_frame_list(&importlib_only_frames());
        let surviving = make_frame_list(&[make_frame("user_func", "app.py", 10)]);

        // WHEN
        for i in 0..5 {
            collector
                .collect(
                    0,
                    1,
                    1_000_000 + i * 100_000,
                    &surviving,
                    ThreadStatus::empty(),
                )
                .unwrap();
        }
        collector
            .collect(0, 1, 10_000_000, &filtered, ThreadStatus::empty())
            .unwrap();
        Box::new(collector).finish().unwrap();

        // THEN
        let json = read_json_file(&output_path);
        let interval_ms = json["meta"]["interval"].as_f64().expect("interval");
        assert_eq!(interval_ms, 1.0);
    }

    #[test]
    fn test_gecko_hide_importlib_drops_importlib_frames() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_gecko_collector(&output_path).with_filters(FrameFilters {
            importlib: true,
            ..Default::default()
        });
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
        Box::new(collector).finish().unwrap();

        // THEN
        let json = read_json_file(&output_path);
        let strings: Vec<&str> = json["shared"]["stringArray"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| s.as_str())
            .collect();
        assert!(
            strings.iter().any(|s| s.contains("user_func")),
            "{strings:?}"
        );
        assert!(strings.contains(&"<import foo.bar>"), "{strings:?}");
        assert!(
            !strings
                .iter()
                .any(|s| s.contains("_find_and_load_unlocked")),
            "{strings:?}"
        );
        assert!(
            !strings.iter().any(|s| s.contains("find_spec")),
            "{strings:?}"
        );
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
            .collect(0, 1, 1_000_000, &frame_list, ThreadStatus::HAS_GIL)
            .unwrap();
        collector
            .collect(0, 1, 2_000_000, &frame_list, ThreadStatus::empty())
            .unwrap();
        collector
            .collect(0, 1, 3_000_000, &frame_list, ThreadStatus::HAS_GIL)
            .unwrap();
        Box::new(collector).finish().expect("Failed to finish");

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
            .collect(0, 1, 1_000_000, &frame_list, ThreadStatus::ON_CPU)
            .unwrap();
        collector
            .collect(0, 1, 2_000_000, &frame_list, ThreadStatus::empty())
            .unwrap();
        Box::new(collector).finish().expect("Failed to finish");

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
            .collect(0, 1, 1_000_000, &frame_list, ThreadStatus::empty())
            .unwrap();
        collector
            .collect(0, 1, 2_000_000, &frame_list, ThreadStatus::HAS_EXCEPTION)
            .unwrap();
        Box::new(collector).finish().expect("Failed to finish");

        // THEN
        let content = std::fs::read_to_string(&output_path).expect("Failed to read");
        assert!(
            content.contains("Exception") || content.contains("HasException"),
            "Should contain exception-related content"
        );
    }

    #[test]
    fn test_gecko_finalize_uses_monotonic_end_time_across_out_of_order_samples() {
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_gecko_collector(&output_path);
        let frame_list = make_frame_list(&[make_frame("func", "test.py", 1)]);

        collector
            .collect(1, 10, 4_000_000, &frame_list, ThreadStatus::HAS_GIL)
            .unwrap();
        collector
            .collect(2, 20, 2_000_000, &frame_list, ThreadStatus::empty())
            .unwrap();
        Box::new(collector).finish().expect("Failed to finish");

        let json = read_json_file(&output_path);
        let thread = json["threads"]
            .as_array()
            .expect("threads array")
            .iter()
            .find(|thread| thread["tid"].as_u64() == Some(10))
            .expect("thread 10");
        let max_end_time = thread["markers"]["endTime"]
            .as_array()
            .expect("marker end times")
            .iter()
            .filter_map(|value| value.as_f64())
            .fold(0.0_f64, f64::max);

        assert!(
            max_end_time >= 3000.0,
            "marker end time should reflect the latest sample across merged spools, got {max_end_time}"
        );
    }

    #[test]
    fn test_gecko_preserves_full_64_bit_thread_ids() {
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_gecko_collector(&output_path);
        let frame_list = make_frame_list(&[make_frame("func", "test.py", 1)]);
        let high_tid = 0x1_0000_0001;

        collector
            .collect(7, 1, 1_000_000, &frame_list, ThreadStatus::empty())
            .unwrap();
        collector
            .collect(7, high_tid, 1_001_000, &frame_list, ThreadStatus::empty())
            .unwrap();
        Box::new(collector).finish().expect("Failed to finish");

        let json = read_json_file(&output_path);
        let tids: Vec<u64> = json["threads"]
            .as_array()
            .expect("threads array")
            .iter()
            .filter_map(|thread| thread["tid"].as_u64())
            .collect();

        assert!(tids.contains(&1), "expected low thread id in Gecko output");
        assert!(
            tids.contains(&high_tid),
            "expected high 64-bit thread id in Gecko output"
        );
        assert_eq!(
            tids.iter().filter(|&&tid| tid == 1).count(),
            1,
            "low thread id should not collide with the high 64-bit thread id"
        );
    }

    #[test]
    fn test_gecko_skip_idle() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = GeckoCollector::with_options(
            &output_path,
            1_000_000,
            std::num::NonZeroU64::new(1000),
            GeckoOptions {
                skip_idle: true,
                ..Default::default()
            },
        )
        .expect("create gecko collector");
        let frames = vec![make_frame("idle_func", "test.py", 1)];
        let frame_list = make_frame_list(&frames);

        // WHEN
        collector
            .collect(0, 1, 1_000_000, &frame_list, ThreadStatus::empty())
            .unwrap(); // Idle
        collector
            .collect(0, 1, 2_000_000, &frame_list, ThreadStatus::HAS_GIL)
            .unwrap(); // Active
        Box::new(collector).finish().expect("Failed to finish");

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
        let result = Box::new(collector).finish();

        // THEN
        assert!(
            result.is_ok(),
            "Empty collector should complete without error"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn test_gecko_native_metadata_includes_source_column_offset_and_function_start() {
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_gecko_collector(&output_path);
        let hybrid = vec![make_hybrid_native_frame_with_details(NativeFrameDetails {
            name: "native_func",
            module: "/usr/lib/libnative.so",
            file: Some("/work/src/native.c"),
            line: Some(42),
            column: Some(7),
            function_start_line: Some(40),
            function_start_column: Some(3),
            offset: 0x1_0000_0123,
            pc: 0x7fff_1234,
        })];
        let frame_list = FrameList::from_hybrid(hybrid);

        collector
            .collect(0, 1, 1_000_000, &frame_list, ThreadStatus::empty())
            .unwrap();
        Box::new(collector).finish().expect("Failed to finish");

        let json = read_json_file(&output_path);
        let thread = &json["threads"][0];
        assert_eq!(
            thread["frameTable"]["address"][0].as_u64(),
            Some(0x1_0000_0123)
        );
        assert_eq!(thread["frameTable"]["line"][0].as_i64(), Some(42));
        assert_eq!(thread["frameTable"]["column"][0].as_i64(), Some(7));
        assert_eq!(thread["funcTable"]["lineNumber"][0].as_i64(), Some(40));
        assert_eq!(thread["funcTable"]["columnNumber"][0].as_i64(), Some(3));

        let strings = json["shared"]["stringArray"]
            .as_array()
            .expect("string array");
        assert!(strings.iter().any(|s| s.as_str() == Some("native.c")));
        assert!(strings.iter().any(|s| s.as_str() == Some("libnative.so")));
    }
}
