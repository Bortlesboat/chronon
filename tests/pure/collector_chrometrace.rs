//! Integration tests for `ChrometraceCollector`.

use chronon::python::stack::ThreadStatus;
use chronon::types::FrameList;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use chronon::HybridStack;
use chronon_formats::collectors::{ChrometraceCollector, Collector};

use crate::collector_common::*;
mod chrometrace_collector {
    use super::*;

    fn new_chrometrace_collector(output_path: &str) -> ChrometraceCollector {
        ChrometraceCollector::new(output_path, 1_000_000, std::num::NonZeroU64::new(1000))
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
                0,
                1,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::HAS_GIL | ThreadStatus::ON_CPU,
            )
            .unwrap();
        collector
            .collect(
                0,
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
    fn test_chrometrace_distinguishes_gil_states() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_chrometrace_collector(&output_path);
        let frames = vec![make_frame("test_func", "test.py", 42)];
        let frame_list = make_frame_list(&frames);

        // WHEN
        for (timestamp, status) in [
            (1_000_000, ThreadStatus::HAS_GIL),
            (1_001_000, ThreadStatus::GIL_REQUESTED),
            (1_002_000, ThreadStatus::empty()),
        ] {
            collector
                .collect(0, 1, timestamp, &frame_list, status)
                .unwrap();
        }
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let json = read_json_file(&output_path);
        let events = json["traceEvents"].as_array().expect("traceEvents array");
        let gil_states: Vec<_> = events
            .iter()
            .filter(|event| {
                event["ph"].as_str() == Some("B") && event["cat"].as_str() == Some("thread_state")
            })
            .map(|event| event["name"].as_str().expect("thread state name"))
            .collect();

        assert_eq!(gil_states, ["<HAS GIL>", "<WAITING FOR GIL>", "<NO GIL>"]);

        let gil_requested_at = |ts: u64| {
            events.iter().any(|event| {
                event["ph"].as_str() == Some("B")
                    && event["ts"].as_u64() == Some(ts)
                    && event["args"]["gil_requested"].as_u64() == Some(1)
            })
        };
        assert!(gil_requested_at(1_001_000));
        assert!(!gil_requested_at(1_000_000));
        assert!(!gil_requested_at(1_002_000));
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
            .collect(0, 10, 1_000_000, &frame_list, ThreadStatus::empty())
            .unwrap();
        collector
            .collect(0, 10, 1_002_000, &frame_list, ThreadStatus::empty())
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
            .collect(0, 10, 1_000_000, &frame_list, ThreadStatus::empty())
            .unwrap();
        collector
            .collect(0, 10, 1_001_000, &frame_list, ThreadStatus::empty())
            .unwrap();
        collector
            .collect(0, 10, 1_002_000, &frame_list, ThreadStatus::empty())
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
        // With empty status we synthesize 1 state frame (<NO GIL>)
        // plus the 2 Python frames.
        assert_eq!(b_count, 3);
        assert_eq!(e_count, 3);
    }

    #[test]
    fn test_chrometrace_empty_no_output() {
        // GIVEN a destination that does not yet exist
        let (_dir, output_path) = absent_output_path();
        let collector = new_chrometrace_collector(&output_path);

        // WHEN
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish empty collector");

        // THEN the destination is never created, and no sidecar is left behind
        assert!(
            !std::path::Path::new(&output_path).exists(),
            "Empty collector must not create the output file"
        );
        assert!(
            leftover_temp_sidecars(&output_path).is_empty(),
            "Empty collector must not leave a temporary sidecar"
        );
    }

    #[test]
    fn test_chrometrace_empty_preserves_existing_output() {
        // GIVEN a pre-existing file at the destination, in an isolated directory
        // so the sidecar check can't observe other tests' temporaries (reserved
        // names are destination-independent).
        let dir = tempfile::tempdir().expect("Failed to create temp dir");
        let output_path = dir.path().join("profile.out").to_string_lossy().to_string();
        std::fs::write(&output_path, b"previous profile").unwrap();
        let collector = new_chrometrace_collector(&output_path);

        // WHEN an empty run finishes
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish empty collector");

        // THEN the prior file is left untouched (not clobbered or deleted)
        assert_eq!(
            std::fs::read(&output_path).unwrap(),
            b"previous profile",
            "Empty run must not overwrite an existing file"
        );
        assert!(leftover_temp_sidecars(&output_path).is_empty());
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
            .collect(0, 100, 1_000_000, &list, ThreadStatus::HAS_GIL)
            .unwrap();
        collector
            .collect(0, 200, 1_000_000, &list, ThreadStatus::ON_CPU)
            .unwrap();
        collector
            .collect(0, 100, 1_001_000, &list, ThreadStatus::HAS_GIL)
            .unwrap();
        collector
            .collect(0, 200, 1_001_000, &list, ThreadStatus::ON_CPU)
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
    fn test_chrometrace_prefers_tid_equal_pid_for_thread_sort_index() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_chrometrace_collector(&output_path);
        let list = make_frame_list(&[make_frame("func", "test.py", 1)]);

        // WHEN
        collector
            .collect(111, 22, 1_000_000, &list, ThreadStatus::HAS_GIL)
            .unwrap();
        collector
            .collect(111, 111, 1_001_000, &list, ThreadStatus::HAS_GIL)
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let json = read_json_file(&output_path);
        let events = json["traceEvents"].as_array().expect("traceEvents array");
        let main_sort = events
            .iter()
            .find(|e| {
                e["ph"].as_str() == Some("M")
                    && e["name"].as_str() == Some("thread_sort_index")
                    && e["pid"].as_i64() == Some(111)
                    && e["tid"].as_u64() == Some(111)
            })
            .expect("main thread sort metadata");
        assert_eq!(main_sort["args"]["sort_index"].as_u64(), Some(0));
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
            .collect(0, 1, 1_000_000, &make_frame_list(&frames_abc), status)
            .unwrap();
        collector
            .collect(0, 1, 1_001_000, &make_frame_list(&frames_abd), status)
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

        // Sample 1 sample_buf is [A, B, C, <HAS GIL>].
        // At sample 2 [A, B, D, <HAS GIL>], common prefix is [A, B].
        // We close C + <HAS GIL>, then open D + <HAS GIL>.
        // Total opens: sample1(4) + sample2 delta(2) = 6.
        let b_count = slices.iter().filter(|&&(ph, _)| ph == "B").count();
        let e_count = slices.iter().filter(|&&(ph, _)| ph == "E").count();
        assert_eq!(b_count, e_count, "B/E must be balanced: {slices:?}");
        assert_eq!(
            b_count, 6,
            "Should have 6 opens (A, B, C, D + state): {slices:?}"
        );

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

    #[test]
    fn test_chrometrace_empty_frame_list_is_skipped() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_chrometrace_collector(&output_path);
        let frames = vec![make_frame("func", "test.py", 1)];
        let frame_list = make_frame_list(&frames);
        let empty_list = FrameList::default();
        let status = ThreadStatus::HAS_GIL | ThreadStatus::ON_CPU;

        // WHEN — real sample, then empty, then real again.
        collector
            .collect(0, 1, 1_000_000, &frame_list, status)
            .unwrap();
        collector
            .collect(0, 1, 1_001_000, &empty_list, status)
            .unwrap();
        collector
            .collect(0, 1, 1_002_000, &frame_list, status)
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let json = read_json_file(&output_path);
        let events = json["traceEvents"].as_array().expect("traceEvents array");

        // The empty sample should be silently dropped.  The two real samples
        // have identical stacks, so the stack is opened once and closed once
        // at finalize — just like consecutive identical samples.
        let b_count = events
            .iter()
            .filter(|e| e["tid"].as_u64() == Some(1) && e["ph"].as_str() == Some("B"))
            .count();
        let e_count = events
            .iter()
            .filter(|e| e["tid"].as_u64() == Some(1) && e["ph"].as_str() == Some("E"))
            .count();
        assert_eq!(b_count, e_count, "B/E must be balanced");
        assert_eq!(
            b_count, 2,
            "Stack should open once for state+frame (empty sample skipped)"
        );
    }

    #[test]
    fn test_chrometrace_flow_events_connect_consecutive_samples() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_chrometrace_collector(&output_path);
        let frames = vec![make_frame("func", "test.py", 1)];
        let list = make_frame_list(&frames);
        let status = ThreadStatus::HAS_GIL | ThreadStatus::ON_CPU;

        // WHEN
        collector.collect(0, 1, 1_000_000, &list, status).unwrap();
        collector.collect(0, 1, 1_001_000, &list, status).unwrap();
        collector.collect(0, 1, 1_002_000, &list, status).unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let json = read_json_file(&output_path);
        let events = json["traceEvents"].as_array().expect("traceEvents array");

        let flow_starts: Vec<_> = events
            .iter()
            .filter(|e| e["tid"].as_u64() == Some(1) && e["ph"].as_str() == Some("s"))
            .collect();
        let flow_ends: Vec<_> = events
            .iter()
            .filter(|e| e["tid"].as_u64() == Some(1) && e["ph"].as_str() == Some("f"))
            .collect();

        // 3 samples produce 2 flow pairs (1→2, 2→3).
        assert_eq!(flow_starts.len(), 2, "Should have 2 flow start events");
        assert_eq!(flow_ends.len(), 2, "Should have 2 flow end events");

        // Each pair shares a unique flow id.
        for (s, f) in flow_starts.iter().zip(flow_ends.iter()) {
            assert_eq!(
                s["id"], f["id"],
                "Flow start and end should share the same id"
            );
        }

        // Flow ids are distinct across pairs.
        assert_ne!(
            flow_starts[0]["id"], flow_starts[1]["id"],
            "Flow ids should be unique across pairs"
        );

        // First flow connects ts 1_000_000 → 1_001_000.
        assert_eq!(flow_starts[0]["ts"].as_u64(), Some(1_000_000));
        assert_eq!(flow_ends[0]["ts"].as_u64(), Some(1_001_000));

        // Second flow connects ts 1_001_000 → 1_002_000.
        assert_eq!(flow_starts[1]["ts"].as_u64(), Some(1_001_000));
        assert_eq!(flow_ends[1]["ts"].as_u64(), Some(1_002_000));
    }

    #[test]
    fn test_chrometrace_single_sample_thread() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_chrometrace_collector(&output_path);
        let frames = vec![make_frame("short_lived", "worker.py", 1)];
        let list = make_frame_list(&frames);
        let status = ThreadStatus::HAS_GIL | ThreadStatus::ON_CPU;

        // WHEN — thread appears exactly once (simulates a short-lived thread).
        collector.collect(0, 99, 1_000_000, &list, status).unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let json = read_json_file(&output_path);
        let events = json["traceEvents"].as_array().expect("traceEvents array");

        let thread_events: Vec<_> = events
            .iter()
            .filter(|e| e["tid"].as_u64() == Some(99))
            .collect();
        assert!(
            !thread_events.is_empty(),
            "Should have events for the thread"
        );

        // B/E must be balanced even with a single sample.
        let b_count = thread_events
            .iter()
            .filter(|e| e["ph"].as_str() == Some("B"))
            .count();
        let e_count = thread_events
            .iter()
            .filter(|e| e["ph"].as_str() == Some("E"))
            .count();
        assert_eq!(
            b_count, e_count,
            "B/E must be balanced for single-sample thread"
        );
        assert_eq!(b_count, 2, "Single sample should open state+frame once");

        // The B event opens at the sample timestamp.
        let begin = thread_events
            .iter()
            .find(|e| e["ph"].as_str() == Some("B"))
            .expect("Should have a B event");
        assert_eq!(begin["ts"].as_u64(), Some(1_000_000));

        // The E event closes at sample_ts + interval (1000 us).
        let end = thread_events
            .iter()
            .find(|e| e["ph"].as_str() == Some("E"))
            .expect("Should have an E event");
        assert_eq!(end["ts"].as_u64(), Some(1_001_000));

        // No flow events — only one sample, nothing to connect.
        let flow_count = thread_events
            .iter()
            .filter(|e| matches!(e["ph"].as_str(), Some("s" | "f")))
            .count();
        assert_eq!(flow_count, 0, "Single sample should have no flow events");
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn test_chrometrace_filter_python_runtime() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector =
            new_chrometrace_collector(&output_path).with_filter_python_runtime(true);

        let hybrid = HybridStack::with_frames(vec![
            make_hybrid_python_frame("my_func", "app.py", 10),
            make_hybrid_native_frame_with_symbol_flags(
                "_PyEval_EvalFrameDefault",
                "libpython.so",
                Some(100),
                0x1000,
                true,
            ),
        ]);
        let frame_list = FrameList::from_hybrid(hybrid);

        // WHEN
        collector
            .collect(
                0,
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

    #[test]
    fn test_chrometrace_thread_metadata_emitted_when_first_sample_is_filtered() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_chrometrace_collector(&output_path).with_hide_importlib(true);
        let filtered = make_frame_list(&importlib_only_frames());
        let surviving = make_frame_list(&[make_frame("user_func", "app.py", 10)]);
        let status = ThreadStatus::HAS_GIL | ThreadStatus::ON_CPU;

        // WHEN
        collector
            .collect(0, 7, 1_000_000, &filtered, status)
            .unwrap();
        collector
            .collect(0, 8, 1_001_000, &surviving, status)
            .unwrap();
        Box::new(collector).finish(&output_path).unwrap();

        // THEN
        let json = read_json_file(&output_path);
        let tids: std::collections::HashSet<u64> = json["traceEvents"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["ph"].as_str() == Some("M") && e["name"].as_str() == Some("thread_name"))
            .filter_map(|e| e["tid"].as_u64())
            .collect();
        assert!(tids.contains(&7), "{tids:?}");
        assert!(tids.contains(&8), "{tids:?}");
    }

    #[test]
    fn test_chrometrace_filtered_gap_does_not_extend_prior_stack() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_chrometrace_collector(&output_path).with_hide_importlib(true);
        let user_a = make_frame_list(&[make_frame("user_a", "app.py", 10)]);
        let filtered = make_frame_list(&importlib_only_frames());
        let user_b = make_frame_list(&[make_frame("user_b", "app.py", 20)]);
        let status = ThreadStatus::HAS_GIL | ThreadStatus::ON_CPU;

        // WHEN
        collector.collect(0, 1, 1_000_000, &user_a, status).unwrap();
        collector
            .collect(0, 1, 1_001_000, &filtered, status)
            .unwrap();
        collector.collect(0, 1, 1_002_000, &user_b, status).unwrap();
        Box::new(collector).finish(&output_path).unwrap();

        // THEN
        let json = read_json_file(&output_path);
        let user_a_close = json["traceEvents"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["tid"].as_u64() == Some(1) && e["ph"].as_str() == Some("E"))
            .filter_map(|e| e["ts"].as_u64())
            .min()
            .expect("user_a must close");
        assert!(user_a_close <= 1_001_000, "got E ts={user_a_close}");
    }

    #[test]
    fn test_chrometrace_all_importlib_filtered_emits_no_events() {
        // GIVEN a destination that does not yet exist
        let (_dir, output_path) = absent_output_path();
        let mut collector = new_chrometrace_collector(&output_path).with_hide_importlib(true);
        let frames = importlib_only_frames();
        let status = ThreadStatus::HAS_GIL | ThreadStatus::ON_CPU;

        // WHEN
        collector
            .collect(0, 1, 1_000_000, &make_frame_list(&frames), status)
            .unwrap();
        assert_eq!(collector.sample_count(), 0);
        Box::new(collector).finish(&output_path).unwrap();

        // THEN — finish() must not create the output when sample_count is 0, so
        // Perfetto isn't handed a phantom-event trace.
        assert!(
            !std::path::Path::new(&output_path).exists(),
            "output file must not be created when no samples were recorded"
        );
        assert!(leftover_temp_sidecars(&output_path).is_empty());
    }

    #[test]
    fn test_chrometrace_hide_importlib_drops_importlib_frames() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_chrometrace_collector(&output_path).with_hide_importlib(true);
        let frames = importlib_mixed_frames();

        // WHEN
        collector
            .collect(
                0,
                1,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::HAS_GIL | ThreadStatus::ON_CPU,
            )
            .unwrap();
        Box::new(collector).finish(&output_path).unwrap();

        // THEN
        let json = read_json_file(&output_path);
        let b_names: Vec<&str> = json["traceEvents"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["ph"].as_str() == Some("B"))
            .filter_map(|e| e["name"].as_str())
            .collect();
        assert!(b_names.contains(&"user_func"), "{b_names:?}");
        assert!(b_names.contains(&"<import foo.bar>"), "{b_names:?}");
        assert!(!b_names.contains(&"_find_and_load_unlocked"), "{b_names:?}");
        assert!(!b_names.contains(&"find_spec"), "{b_names:?}");
    }

    #[test]
    fn test_chrometrace_multi_process_names_and_isolation() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_chrometrace_collector(&output_path);
        let frames_a = vec![make_frame("main_func", "app.py", 10)];
        let frames_b = vec![make_frame("worker_func", "worker.py", 20)];
        let list_a = make_frame_list(&frames_a);
        let list_b = make_frame_list(&frames_b);
        let status = ThreadStatus::HAS_GIL | ThreadStatus::ON_CPU;

        // WHEN — set process names and collect samples from two distinct pids
        let capture_metadata = capture_metadata_with_names(&[(100, "python3.14"), (200, "worker")]);
        collector.set_capture_metadata(&capture_metadata);

        collector
            .collect(100, 1, 1_000_000, &list_a, status)
            .unwrap();
        collector
            .collect(100, 1, 1_001_000, &list_a, status)
            .unwrap();
        collector
            .collect(200, 1, 1_000_000, &list_b, status)
            .unwrap();
        collector
            .collect(200, 1, 1_001_000, &list_b, status)
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        // THEN
        let json = read_json_file(&output_path);
        assert_eq!(
            json["otherData"]["chrononCapture"],
            serde_json::json!({
                "processes": [
                    {"pid": 100, "name": "python3.14"},
                    {"pid": 200, "name": "worker"}
                ]
            })
        );
        let events = json["traceEvents"].as_array().expect("traceEvents array");

        // Verify distinct pid values appear in events.
        let pids: std::collections::HashSet<i64> =
            events.iter().filter_map(|e| e["pid"].as_i64()).collect();
        assert!(pids.contains(&100), "Should have events for pid 100");
        assert!(pids.contains(&200), "Should have events for pid 200");

        // Verify process_name metadata events carry the right names.
        let proc_name_events: Vec<_> = events
            .iter()
            .filter(|e| e["ph"].as_str() == Some("M") && e["name"].as_str() == Some("process_name"))
            .collect();
        assert_eq!(
            proc_name_events.len(),
            2,
            "Should have exactly 2 process_name metadata events"
        );

        let pid100_name = proc_name_events
            .iter()
            .find(|e| e["pid"].as_i64() == Some(100))
            .expect("process_name event for pid 100");
        assert_eq!(
            pid100_name["args"]["name"].as_str(),
            Some("python3.14"),
            "pid 100 should be named python3.14"
        );

        let pid200_name = proc_name_events
            .iter()
            .find(|e| e["pid"].as_i64() == Some(200))
            .expect("process_name event for pid 200");
        assert_eq!(
            pid200_name["args"]["name"].as_str(),
            Some("worker"),
            "pid 200 should be named worker"
        );

        // Verify threads from different processes don't collide:
        // both use tid=1 but belong to different pids so both should have
        // their own B events with the correct pid.
        let b_events_pid100: Vec<_> = events
            .iter()
            .filter(|e| {
                e["ph"].as_str() == Some("B")
                    && e["pid"].as_i64() == Some(100)
                    && e["tid"].as_u64() == Some(1)
            })
            .collect();
        let b_events_pid200: Vec<_> = events
            .iter()
            .filter(|e| {
                e["ph"].as_str() == Some("B")
                    && e["pid"].as_i64() == Some(200)
                    && e["tid"].as_u64() == Some(1)
            })
            .collect();
        assert!(
            !b_events_pid100.is_empty(),
            "pid 100 tid 1 should have B events"
        );
        assert!(
            !b_events_pid200.is_empty(),
            "pid 200 tid 1 should have B events"
        );

        // Verify each process has the right frame names.
        let has_main_func = b_events_pid100
            .iter()
            .any(|e| e["name"].as_str() == Some("main_func"));
        let has_worker_func = b_events_pid200
            .iter()
            .any(|e| e["name"].as_str() == Some("worker_func"));
        assert!(has_main_func, "pid 100 should contain main_func B event");
        assert!(
            has_worker_func,
            "pid 200 should contain worker_func B event"
        );

        // B/E balance per process.
        for pid in [100i64, 200] {
            let b_count = events
                .iter()
                .filter(|e| e["pid"].as_i64() == Some(pid) && e["ph"].as_str() == Some("B"))
                .count();
            let e_count = events
                .iter()
                .filter(|e| e["pid"].as_i64() == Some(pid) && e["ph"].as_str() == Some("E"))
                .count();
            assert_eq!(b_count, e_count, "B/E must be balanced for pid {pid}");
        }
    }

    #[test]
    fn test_chrometrace_process_name_metadata_escapes_json_special_chars() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_chrometrace_collector(&output_path);
        let frame_list = make_frame_list(&[make_frame("main_func", "app.py", 10)]);
        let process_name = "python\"worker\\test";

        // WHEN
        collector.set_capture_metadata(&capture_metadata_with_names(&[(100, process_name)]));
        collector
            .collect(
                100,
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
        let process_name_event = events
            .iter()
            .find(|e| {
                e["ph"].as_str() == Some("M")
                    && e["name"].as_str() == Some("process_name")
                    && e["pid"].as_i64() == Some(100)
            })
            .expect("process_name event");
        assert_eq!(
            process_name_event["args"]["name"].as_str(),
            Some(process_name)
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn test_chrometrace_native_metadata_includes_source_column_module_and_offset() {
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_chrometrace_collector(&output_path);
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
            .collect(0, 1, 1_000_000, &frame_list, ThreadStatus::ON_CPU)
            .unwrap();
        Box::new(collector)
            .finish(&output_path)
            .expect("Failed to finish");

        let json = read_json_file(&output_path);
        let events = json["traceEvents"].as_array().expect("traceEvents array");
        let event = events
            .iter()
            .find(|event| {
                event["ph"].as_str() == Some("B") && event["name"].as_str() == Some("native_func")
            })
            .expect("native begin event");

        assert_eq!(event["args"]["file"].as_str(), Some("native.c"));
        assert_eq!(event["args"]["line"].as_i64(), Some(42));
        assert_eq!(event["args"]["col"].as_i64(), Some(7));
        assert_eq!(event["args"]["module"].as_str(), Some("libnative.so"));
        assert_eq!(event["args"]["offset"].as_u64(), Some(0x123));
    }

    #[test]
    fn test_chrometrace_drop_without_finish_leaves_no_files() {
        // GIVEN a collector with recorded samples that is never finished
        let (_dir, output_path) = absent_output_path();
        let mut collector = new_chrometrace_collector(&output_path);
        let frames = vec![make_frame("worker", "app.py", 10)];
        collector
            .collect(
                0,
                1,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::ON_CPU,
            )
            .unwrap();

        // WHEN it is dropped without calling finish
        drop(collector);

        // THEN neither the destination nor any sidecar remains
        assert!(
            !std::path::Path::new(&output_path).exists(),
            "dropping without finish must not leave a file at the destination"
        );
        assert!(
            leftover_temp_sidecars(&output_path).is_empty(),
            "dropping without finish must remove the streaming sidecar"
        );
    }

    #[test]
    fn test_chrometrace_finish_rename_failure_preserves_dir_and_cleans_up() {
        assert_finish_onto_directory_is_clean(|output_path| {
            Box::new(new_chrometrace_collector(output_path))
        });
    }
}
