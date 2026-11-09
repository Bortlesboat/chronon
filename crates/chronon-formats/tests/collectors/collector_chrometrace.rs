//! Integration tests for `ChrometraceCollector`.

use chronon_formats::collectors::{ChrometraceCollector, Collector, FrameFilters};
use chronon_model::{FrameList, ThreadStatus};
use perfetto_protos::track_event::track_event::Type;

use crate::chrometrace_trace::{
    bool_annotation, event_category, event_name, int_annotation, metadata_json, process_descriptor,
    read_chrometrace_trace, string_annotation, thread_descriptor, thread_event_count,
    thread_events, uint_annotation,
};
use crate::collector_common::*;

fn new_chrometrace_collector(output_path: &str) -> ChrometraceCollector {
    ChrometraceCollector::new(output_path, 1_000_000, std::num::NonZeroU64::new(1000))
        .expect("create Chrometrace collector")
}

#[test]
fn test_chrometrace_identical_samples_do_not_reopen_stack() {
    // GIVEN
    let (_temp, output_path) = temp_output_path();
    let mut collector = new_chrometrace_collector(&output_path);
    let frame_list = make_frame_list(&[
        make_frame("root", "test.py", 1),
        make_frame("leaf", "test.py", 2),
    ]);

    // WHEN
    collector.set_sample_interval_ns(1_000_400.0);
    for timestamp in [1_000_000, 1_001_001, 1_002_000] {
        collector
            .collect(0, 10, timestamp, &frame_list, ThreadStatus::empty())
            .unwrap();
    }
    Box::new(collector).finish().unwrap();

    // THEN
    let trace = read_chrometrace_trace(&output_path);
    let begin_count = thread_event_count(&trace, 0, 10, Type::TYPE_SLICE_BEGIN);
    let end_count = thread_event_count(&trace, 0, 10, Type::TYPE_SLICE_END);

    // One state frame plus two Python frames opens once and closes at finish.
    assert_eq!(begin_count, 3);
    assert_eq!(end_count, 3);
    assert!(
        !thread_events(&trace, 0, 10).any(|(_, event)| event.type_() == Type::TYPE_INSTANT),
        "identical samples must not emit flow packets"
    );
}

#[test]
fn test_chrometrace_does_not_charge_timestamp_gaps_to_stacks() {
    let (_temp, output_path) = temp_output_path();
    let mut collector = new_chrometrace_collector(&output_path);
    let first = make_frame_list(&[make_frame("first", "test.py", 1)]);
    let second = make_frame_list(&[make_frame("second", "test.py", 2)]);

    collector
        .collect(0, 1, 1_000_000, &first, ThreadStatus::empty())
        .unwrap();
    collector
        .collect(0, 1, 6_000_000, &second, ThreadStatus::empty())
        .unwrap();
    Box::new(collector).finish().unwrap();

    let trace = read_chrometrace_trace(&output_path);
    let first_end_timestamp_ns = thread_events(&trace, 0, 1)
        .find_map(|(packet, event)| {
            (event.type_() == Type::TYPE_SLICE_END).then(|| packet.timestamp())
        })
        .expect("first stack end");
    let second_timestamp_ns = thread_events(&trace, 0, 1)
        .find_map(|(packet, event)| {
            (event.type_() == Type::TYPE_SLICE_BEGIN && event_name(&trace, event) == Some("second"))
                .then(|| packet.timestamp())
        })
        .expect("second stack transition");
    assert_eq!(first_end_timestamp_ns, 1_000_000);
    assert_eq!(second_timestamp_ns, 5_000_000_000);
}

#[test]
fn test_chrometrace_long_identical_run_stays_compact() {
    // GIVEN
    let (_temp, output_path) = temp_output_path();
    let mut collector = new_chrometrace_collector(&output_path);
    let frame_list = make_frame_list(&[make_frame("steady", "test.py", 1)]);

    // WHEN
    for timestamp in 1_000_000..1_010_000 {
        collector
            .collect(0, 1, timestamp, &frame_list, ThreadStatus::HAS_GIL)
            .unwrap();
    }
    let sample_count = collector.sample_count();
    Box::new(collector).finish().unwrap();

    // THEN
    assert_eq!(sample_count, 10_000);
    let trace = read_chrometrace_trace(&output_path);
    assert!(
        trace.packet.len() < 16,
        "identical samples produced {} packets",
        trace.packet.len()
    );
    assert!(!thread_events(&trace, 0, 1).any(|(_, event)| event.type_() == Type::TYPE_INSTANT));
}

#[test]
fn test_chrometrace_distinguishes_gil_states() {
    let (_temp, output_path) = temp_output_path();
    let mut collector = new_chrometrace_collector(&output_path);
    let frame_list = make_frame_list(&[make_frame("test_func", "test.py", 42)]);

    for (timestamp, status) in [
        (1_000_000, ThreadStatus::HAS_GIL),
        (1_001_000, ThreadStatus::GIL_REQUESTED),
        (1_002_000, ThreadStatus::empty()),
    ] {
        collector
            .collect(0, 1, timestamp, &frame_list, status)
            .unwrap();
    }
    Box::new(collector).finish().unwrap();

    let trace = read_chrometrace_trace(&output_path);
    let gil_states: Vec<_> = thread_events(&trace, 0, 1)
        .filter(|(_, event)| {
            event.type_() == Type::TYPE_SLICE_BEGIN
                && event_category(&trace, event) == Some("thread_state")
        })
        .filter_map(|(_, event)| event_name(&trace, event))
        .collect();
    assert_eq!(gil_states, ["<HAS GIL>", "<WAITING FOR GIL>", "<NO GIL>"]);

    let gil_requested_at = |sample_us: u64| {
        let timestamp_ns = (sample_us - 1_000_000) * 1_000;
        thread_events(&trace, 0, 1).any(|(packet, event)| {
            packet.timestamp() == timestamp_ns
                && event.type_() == Type::TYPE_SLICE_BEGIN
                && bool_annotation(&trace, event, "gil_requested") == Some(true)
        })
    };
    assert!(gil_requested_at(1_001_000));
    assert!(!gil_requested_at(1_000_000));
    assert!(!gil_requested_at(1_002_000));
}

#[test]
fn test_chrometrace_empty_no_output() {
    // GIVEN a destination that does not yet exist
    let (_dir, output_path) = absent_output_path();
    let collector = new_chrometrace_collector(&output_path);

    // WHEN
    Box::new(collector).finish().unwrap();

    // THEN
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
    // Isolated directory so the sidecar check can't observe other tests'
    // temporaries (reserved names are destination-independent).
    let dir = tempfile::tempdir().expect("Failed to create temp dir");
    let output_path = dir.path().join("profile.out").to_string_lossy().to_string();
    std::fs::write(&output_path, b"previous profile").unwrap();
    let collector = new_chrometrace_collector(&output_path);

    Box::new(collector).finish().unwrap();

    assert_eq!(
        std::fs::read(&output_path).unwrap(),
        b"previous profile",
        "Empty run must not overwrite an existing file"
    );
    assert!(leftover_temp_sidecars(&output_path).is_empty());
}

#[test]
fn test_chrometrace_snapshot_closes_copy_and_collection_continues() {
    // GIVEN
    let (_temp, output_path) = temp_output_path();
    let snapshot_dir = tempfile::tempdir().expect("snapshot directory");
    let snapshot_path = snapshot_dir
        .path()
        .join("snapshot.pftrace")
        .to_string_lossy()
        .into_owned();
    let mut collector = new_chrometrace_collector(&output_path);
    let list = make_frame_list(&[make_frame("func", "test.py", 1)]);
    let status = ThreadStatus::HAS_GIL | ThreadStatus::ON_CPU;

    // WHEN
    collector.collect(0, 1, 1_000_000, &list, status).unwrap();
    collector.snapshot(&snapshot_path).unwrap();

    // THEN
    let snapshot_trace = read_chrometrace_trace(&snapshot_path);
    let snapshot_begins = thread_event_count(&snapshot_trace, 0, 1, Type::TYPE_SLICE_BEGIN);
    let snapshot_ends = thread_event_count(&snapshot_trace, 0, 1, Type::TYPE_SLICE_END);
    assert_eq!(snapshot_begins, snapshot_ends);
    assert!(snapshot_begins > 0);

    // WHEN
    let continued = make_frame_list(&[make_frame("after_snapshot", "test.py", 2)]);
    collector
        .collect(0, 1, 1_001_000, &continued, status)
        .unwrap();
    Box::new(collector).finish().unwrap();

    // THEN
    let final_trace = read_chrometrace_trace(&output_path);
    assert!(
        thread_events(&final_trace, 0, 1).any(|(_, event)| {
            event.type_() == Type::TYPE_SLICE_BEGIN
                && event_name(&final_trace, event) == Some("after_snapshot")
        }),
        "The live collector should remain usable after a snapshot"
    );
}

#[test]
fn test_chrometrace_multiple_threads_have_descriptors() {
    // GIVEN
    let (_temp, output_path) = temp_output_path();
    let mut collector = new_chrometrace_collector(&output_path);
    let list = make_frame_list(&[make_frame("func", "test.py", 1)]);

    // WHEN
    collector
        .collect(0, 100, 1_000_000, &list, ThreadStatus::HAS_GIL)
        .unwrap();
    collector
        .collect(0, 200, 1_000_000, &list, ThreadStatus::ON_CPU)
        .unwrap();
    Box::new(collector).finish().unwrap();

    // THEN
    let trace = read_chrometrace_trace(&output_path);
    assert!(thread_descriptor(&trace, 0, 100).is_some());
    assert!(thread_descriptor(&trace, 0, 200).is_some());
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
    Box::new(collector).finish().unwrap();

    // THEN
    let trace = read_chrometrace_trace(&output_path);
    let main = thread_descriptor(&trace, 111, 111).expect("main thread descriptor");
    assert_eq!(
        main.thread
            .as_ref()
            .and_then(|thread| thread.legacy_sort_index),
        Some(0)
    );
}

#[test]
fn test_chrometrace_partial_stack_transition() {
    // GIVEN
    let (_temp, output_path) = temp_output_path();
    let mut collector = new_chrometrace_collector(&output_path);

    // FrameList iteration reverses these into root-to-leaf order.
    let frame_a = make_frame("A", "test.py", 1);
    let frame_b = make_frame("B", "test.py", 2);
    let frames_abc = vec![
        make_frame("C", "test.py", 3),
        frame_b.clone(),
        frame_a.clone(),
    ];
    let frames_abd = vec![make_frame("D", "test.py", 4), frame_b, frame_a];
    let status = ThreadStatus::HAS_GIL | ThreadStatus::ON_CPU;

    // WHEN
    collector
        .collect(0, 1, 1_000_000, &make_frame_list(&frames_abc), status)
        .unwrap();
    collector
        .collect(0, 1, 1_001_000, &make_frame_list(&frames_abd), status)
        .unwrap();
    Box::new(collector).finish().unwrap();

    // THEN
    let trace = read_chrometrace_trace(&output_path);
    let slices: Vec<_> = thread_events(&trace, 0, 1)
        .filter(|(_, event)| matches!(event.type_(), Type::TYPE_SLICE_BEGIN | Type::TYPE_SLICE_END))
        .map(|(_, event)| (event.type_(), event_name(&trace, event)))
        .collect();
    let begin_count = slices
        .iter()
        .filter(|(kind, _)| *kind == Type::TYPE_SLICE_BEGIN)
        .count();
    let end_count = slices
        .iter()
        .filter(|(kind, _)| *kind == Type::TYPE_SLICE_END)
        .count();
    assert_eq!(begin_count, end_count, "B/E must be balanced: {slices:?}");
    assert_eq!(begin_count, 6, "Expected delta stack encoding: {slices:?}");
    for name in ["A", "B"] {
        assert_eq!(
            slices
                .iter()
                .filter(|(kind, event_name)| {
                    *kind == Type::TYPE_SLICE_BEGIN && *event_name == Some(name)
                })
                .count(),
            1,
            "{name} should not reopen: {slices:?}"
        );
    }
    let c_begin = slices
        .iter()
        .position(|(kind, name)| *kind == Type::TYPE_SLICE_BEGIN && *name == Some("C"))
        .unwrap();
    let d_begin = slices
        .iter()
        .position(|(kind, name)| *kind == Type::TYPE_SLICE_BEGIN && *name == Some("D"))
        .unwrap();
    let first_end_after_c = slices
        .iter()
        .enumerate()
        .skip(c_begin + 1)
        .find(|(_, (kind, _))| *kind == Type::TYPE_SLICE_END)
        .map(|(index, _)| index)
        .unwrap();
    assert!(first_end_after_c < d_begin, "C must close before D opens");
}

#[test]
fn test_chrometrace_empty_frame_list_leaves_gap() {
    // GIVEN
    let (_temp, output_path) = temp_output_path();
    let mut collector = new_chrometrace_collector(&output_path);
    let frame_list = make_frame_list(&[make_frame("func", "test.py", 1)]);
    let status = ThreadStatus::HAS_GIL | ThreadStatus::ON_CPU;

    // WHEN
    collector
        .collect(0, 1, 1_000_000, &frame_list, status)
        .unwrap();
    collector
        .collect(0, 1, 1_001_000, &FrameList::default(), status)
        .unwrap();
    collector
        .collect(0, 1, 1_002_000, &frame_list, status)
        .unwrap();
    Box::new(collector).finish().unwrap();

    // THEN
    let trace = read_chrometrace_trace(&output_path);
    let begin_count = thread_event_count(&trace, 0, 1, Type::TYPE_SLICE_BEGIN);
    let end_count = thread_event_count(&trace, 0, 1, Type::TYPE_SLICE_END);
    assert_eq!(begin_count, end_count);
    assert_eq!(
        begin_count, 4,
        "State and frame should reopen after the empty sample"
    );
}

#[test]
fn test_chrometrace_single_sample_thread() {
    // GIVEN
    let (_temp, output_path) = temp_output_path();
    let mut collector = new_chrometrace_collector(&output_path);
    let list = make_frame_list(&[make_frame("short_lived", "worker.py", 1)]);

    // WHEN
    collector
        .collect(
            0,
            99,
            1_000_000,
            &list,
            ThreadStatus::HAS_GIL | ThreadStatus::ON_CPU,
        )
        .unwrap();
    Box::new(collector).finish().unwrap();

    // THEN
    let trace = read_chrometrace_trace(&output_path);
    let events: Vec<_> = thread_events(&trace, 0, 99).collect();
    let begin_count = events
        .iter()
        .filter(|(_, event)| event.type_() == Type::TYPE_SLICE_BEGIN)
        .count();
    let end_count = events
        .iter()
        .filter(|(_, event)| event.type_() == Type::TYPE_SLICE_END)
        .count();
    assert_eq!(begin_count, 2);
    assert_eq!(end_count, 2);
    assert!(events
        .iter()
        .filter(|(_, event)| event.type_() == Type::TYPE_SLICE_BEGIN)
        .all(|(packet, _)| packet.timestamp() == 0));
    assert!(events
        .iter()
        .filter(|(_, event)| event.type_() == Type::TYPE_SLICE_END)
        .all(|(packet, _)| packet.timestamp() == 1_000_000));
    assert!(
        events
            .iter()
            .all(|(_, event)| event.flow_ids.is_empty() && event.terminating_flow_ids.is_empty()),
        "A single sample should have no flows"
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn test_chrometrace_filter_python_runtime() {
    // GIVEN
    let (_temp, output_path) = temp_output_path();
    let mut collector = new_chrometrace_collector(&output_path).with_filters(FrameFilters {
        python_runtime: true,
        ..Default::default()
    });
    let frame_list = FrameList::from_hybrid(vec![
        make_hybrid_python_frame("my_func", "app.py", 10),
        make_hybrid_native_frame_with_runtime_symbol(
            "_PyEval_EvalFrameDefault",
            "libpython.so",
            Some(100),
            0x1000,
            true,
        ),
    ]);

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
    Box::new(collector).finish().unwrap();

    // THEN
    let trace = read_chrometrace_trace(&output_path);
    let names: Vec<_> = thread_events(&trace, 0, 1)
        .filter(|(_, event)| event.type_() == Type::TYPE_SLICE_BEGIN)
        .filter_map(|(_, event)| event_name(&trace, event))
        .collect();
    assert!(names.contains(&"my_func"));
    assert!(!names.iter().any(|name| name.contains("_PyEval")));
}

#[test]
fn test_chrometrace_filtered_gap_does_not_extend_prior_stack() {
    // GIVEN
    let (_temp, output_path) = temp_output_path();
    let mut collector = new_chrometrace_collector(&output_path).with_filters(FrameFilters {
        importlib: true,
        ..Default::default()
    });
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
    Box::new(collector).finish().unwrap();

    // THEN
    let trace = read_chrometrace_trace(&output_path);
    let first_close = thread_events(&trace, 0, 1)
        .filter(|(_, event)| event.type_() == Type::TYPE_SLICE_END)
        .map(|(packet, _)| packet.timestamp())
        .min()
        .expect("user_a must close");
    assert_eq!(first_close, 1_000_000);
}

#[test]
fn test_chrometrace_all_importlib_filtered_emits_no_events() {
    // GIVEN a destination that does not yet exist
    let (_dir, output_path) = absent_output_path();
    let mut collector = new_chrometrace_collector(&output_path).with_filters(FrameFilters {
        importlib: true,
        ..Default::default()
    });

    // WHEN
    collector
        .collect(
            0,
            1,
            1_000_000,
            &make_frame_list(&importlib_only_frames()),
            ThreadStatus::HAS_GIL | ThreadStatus::ON_CPU,
        )
        .unwrap();
    let sample_count = collector.sample_count();
    Box::new(collector).finish().unwrap();

    // THEN
    assert_eq!(sample_count, 0);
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
    let mut collector = new_chrometrace_collector(&output_path).with_filters(FrameFilters {
        importlib: true,
        ..Default::default()
    });

    // WHEN
    collector
        .collect(
            0,
            1,
            1_000_000,
            &make_frame_list(&importlib_mixed_frames()),
            ThreadStatus::HAS_GIL | ThreadStatus::ON_CPU,
        )
        .unwrap();
    Box::new(collector).finish().unwrap();

    // THEN
    let trace = read_chrometrace_trace(&output_path);
    let names: Vec<_> = thread_events(&trace, 0, 1)
        .filter(|(_, event)| event.type_() == Type::TYPE_SLICE_BEGIN)
        .filter_map(|(_, event)| event_name(&trace, event))
        .collect();
    assert!(names.contains(&"user_func"), "{names:?}");
    assert!(names.contains(&"<import foo.bar>"), "{names:?}");
    assert!(!names.contains(&"_find_and_load_unlocked"), "{names:?}");
    assert!(!names.contains(&"find_spec"), "{names:?}");
}

#[test]
fn test_chrometrace_multi_process_names_and_isolation() {
    // GIVEN
    let (_temp, output_path) = temp_output_path();
    let mut collector = new_chrometrace_collector(&output_path);
    let list_a = make_frame_list(&[make_frame("main_func", "app.py", 10)]);
    let list_b = make_frame_list(&[make_frame("worker_func", "worker.py", 20)]);
    let status = ThreadStatus::HAS_GIL | ThreadStatus::ON_CPU;

    // WHEN
    collector.set_capture_metadata(&capture_metadata_with_names(&[
        (100, "python\"worker\\test"),
        (200, "worker"),
    ]));
    for timestamp in [1_000_000, 1_001_000] {
        collector
            .collect(100, 1, timestamp, &list_a, status)
            .unwrap();
        collector
            .collect(200, 1, timestamp, &list_b, status)
            .unwrap();
    }
    Box::new(collector).finish().unwrap();

    // THEN
    let trace = read_chrometrace_trace(&output_path);
    let capture_metadata: serde_json::Value =
        serde_json::from_str(metadata_json(&trace, "chrononCapture").unwrap()).unwrap();
    assert_eq!(
        capture_metadata,
        serde_json::json!({
            "processes": [
                {"pid": 100, "name": "python\"worker\\test"},
                {"pid": 200, "name": "worker"}
            ]
        })
    );
    let process_a = process_descriptor(&trace, 100).unwrap();
    let process_b = process_descriptor(&trace, 200).unwrap();
    assert_eq!(
        process_a
            .process
            .as_ref()
            .and_then(|process| process.process_name.as_deref()),
        Some("python\"worker\\test")
    );
    assert_eq!(
        process_b
            .process
            .as_ref()
            .and_then(|process| process.process_name.as_deref()),
        Some("worker")
    );

    let thread_a = thread_descriptor(&trace, 100, 1).unwrap();
    let thread_b = thread_descriptor(&trace, 200, 1).unwrap();
    assert_ne!(thread_a.uuid, thread_b.uuid);
    assert_eq!(thread_a.parent_uuid, process_a.uuid);
    assert_eq!(thread_b.parent_uuid, process_b.uuid);

    for (pid, expected_name) in [(100, "main_func"), (200, "worker_func")] {
        let events: Vec<_> = thread_events(&trace, pid, 1).collect();
        assert!(events.iter().any(|(_, event)| {
            event.type_() == Type::TYPE_SLICE_BEGIN
                && event_name(&trace, event) == Some(expected_name)
        }));
        assert_eq!(
            events
                .iter()
                .filter(|(_, event)| event.type_() == Type::TYPE_SLICE_BEGIN)
                .count(),
            events
                .iter()
                .filter(|(_, event)| event.type_() == Type::TYPE_SLICE_END)
                .count()
        );
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn test_chrometrace_native_metadata_includes_source_column_module_and_offset() {
    // GIVEN
    let (_temp, output_path) = temp_output_path();
    let mut collector = new_chrometrace_collector(&output_path);
    let frame_list = FrameList::from_hybrid(vec![make_hybrid_native_frame_with_details(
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

    // WHEN
    collector
        .collect(0, 1, 1_000_000, &frame_list, ThreadStatus::ON_CPU)
        .unwrap();
    Box::new(collector).finish().unwrap();

    // THEN
    let trace = read_chrometrace_trace(&output_path);
    let event = thread_events(&trace, 0, 1)
        .map(|(_, event)| event)
        .find(|event| {
            event.type_() == Type::TYPE_SLICE_BEGIN
                && event_name(&trace, event) == Some("native_func")
        })
        .expect("native begin event");
    assert_eq!(string_annotation(&trace, event, "file"), Some("native.c"));
    assert_eq!(int_annotation(&trace, event, "line"), Some(42));
    assert_eq!(int_annotation(&trace, event, "col"), Some(7));
    assert_eq!(
        string_annotation(&trace, event, "module"),
        Some("libnative.so")
    );
    assert_eq!(uint_annotation(&trace, event, "offset"), Some(0x123));
    assert_eq!(bool_annotation(&trace, event, "has_gil"), Some(false));
    assert_eq!(bool_annotation(&trace, event, "on_cpu"), Some(true));
    assert_eq!(bool_annotation(&trace, event, "has_exception"), Some(false));
}

#[test]
fn test_chrometrace_python_path_rendering() {
    for (full_filenames, expected) in [(false, "app.py"), (true, "/work/src/app.py")] {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector =
            new_chrometrace_collector(&output_path).with_full_filenames(full_filenames);
        // WHEN
        collector
            .collect(
                0,
                1,
                1_000_000,
                &make_frame_list(&[make_frame("main", "/work/src/app.py", 10)]),
                ThreadStatus::HAS_GIL,
            )
            .unwrap();
        Box::new(collector).finish().unwrap();

        // THEN
        let trace = read_chrometrace_trace(&output_path);
        let event = thread_events(&trace, 0, 1)
            .map(|(_, event)| event)
            .find(|event| {
                event.type_() == Type::TYPE_SLICE_BEGIN && event_name(&trace, event) == Some("main")
            })
            .expect("main begin event");
        assert_eq!(string_annotation(&trace, event, "file"), Some(expected));
    }
}

#[test]
fn test_chrometrace_drop_without_finish_leaves_no_files() {
    let (_dir, output_path) = absent_output_path();
    let mut collector = new_chrometrace_collector(&output_path);
    collector
        .collect(
            0,
            1,
            1_000_000,
            &make_frame_list(&[make_frame("worker", "app.py", 10)]),
            ThreadStatus::ON_CPU,
        )
        .unwrap();

    drop(collector);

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
