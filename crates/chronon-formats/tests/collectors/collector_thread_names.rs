use chronon_formats::collectors::{Collector, GeckoCollector, GeckoOptions, SpeedscopeCollector};
use chronon_model::ThreadStatus;

use crate::chrometrace_trace::{read_chrometrace_trace, thread_descriptor, track_descriptors};
use crate::collector_common::{make_frame, make_frame_list, read_json_file, temp_output_path};

#[test]
fn perfetto_uses_saved_names_beyond_the_live_cache_capacity() {
    use chronon_formats::collectors::{CaptureMetadata, ChrometraceCollector};

    let (_temp, path) = temp_output_path();
    let mut metadata = CaptureMetadata::default();
    for tid in 1..=1025 {
        metadata.set_thread_name(11, tid, "saved");
    }
    let mut collector = ChrometraceCollector::new(&path, 0, None).unwrap();
    collector.set_capture_metadata(&metadata);
    let frames = make_frame_list(&[make_frame("work", "app.py", 1)]);
    for (tid, name) in [(1, None), (2, Some("live")), (3, Some(""))] {
        if let Some(name) = name {
            collector.set_thread_name(11, tid, name).unwrap();
        }
        collector
            .collect(11, tid, 1000, &frames, ThreadStatus::ON_CPU)
            .unwrap();
    }
    Box::new(collector).finish().unwrap();

    let trace = read_chrometrace_trace(path);
    for (tid, expected) in [(1, "saved"), (2, "live"), (3, "Thread-3")] {
        let descriptor = thread_descriptor(&trace, 11, tid).unwrap();
        assert_eq!(
            descriptor.thread.as_ref().unwrap().thread_name.as_deref(),
            Some(expected)
        );
    }
}

#[test]
fn perfetto_renames_keep_the_same_track_identity() {
    use chronon_formats::collectors::{ChrometraceCollector, PreparedReplay};
    let (_temp, path) = temp_output_path();
    let mut replay = PreparedReplay::from(ChrometraceCollector::new(&path, 0, None).unwrap());
    let frames = make_frame_list(&[make_frame("work", "app.py", 1)]);
    replay.set_thread_name(11, 2, "pt_data_pin").unwrap();
    let stack = replay.prepare_stack(&frames).unwrap().unwrap();
    let sample = replay
        .prepare_sample(11, 2, 1000, ThreadStatus::ON_CPU)
        .unwrap()
        .unwrap();
    replay.collect_sample(stack, sample).unwrap();
    replay.flush().unwrap();
    replay.set_thread_name(11, 2, "renamed").unwrap();
    replay.finish().unwrap();

    let trace = read_chrometrace_trace(path);
    let descriptors: Vec<_> = track_descriptors(&trace)
        .filter(|descriptor| {
            descriptor
                .thread
                .as_ref()
                .is_some_and(|thread| thread.pid == Some(11) && thread.tid == Some(2))
        })
        .collect();
    assert_eq!(descriptors.len(), 2);
    assert_eq!(descriptors[0].uuid, descriptors[1].uuid);
    for (descriptor, expected) in descriptors.iter().zip(["pt_data_pin", "renamed"]) {
        assert_eq!(
            descriptor.thread.as_ref().unwrap().thread_name.as_deref(),
            Some(expected)
        );
    }
}

#[test]
fn json_collectors_keep_thread_identity_and_use_latest_names() {
    let dir = tempfile::tempdir().unwrap();
    let frames = make_frame_list(&[make_frame("work", "app.py", 1)]);
    for gecko in [false, true] {
        let path = dir.path().join(if gecko {
            "gecko.json"
        } else {
            "speedscope.json"
        });
        let path = path.to_str().unwrap();
        let mut collector: Box<dyn Collector> = if gecko {
            Box::new(GeckoCollector::with_options(path, 0, None, GeckoOptions::default()).unwrap())
        } else {
            Box::new(SpeedscopeCollector::new(path, None).unwrap())
        };
        // Identical thread IDs and names in different processes stay separate.
        for pid in [11, 12] {
            collector.set_thread_name(pid, 2, "pt_data_pin").unwrap();
            collector
                .collect(pid, 2, 1000, &frames, ThreadStatus::ON_CPU)
                .unwrap();
        }
        collector
            .collect(11, 3, 1000, &frames, ThreadStatus::ON_CPU)
            .unwrap();
        collector.set_thread_name(11, 2, "pin\"worker\n").unwrap();
        collector
            .collect(11, 2, 2000, &frames, ThreadStatus::ON_CPU)
            .unwrap();
        collector.finish().unwrap();

        let output = read_json_file(path);
        let profiles = output[if gecko { "threads" } else { "profiles" }]
            .as_array()
            .unwrap();
        let mut names: Vec<_> = profiles
            .iter()
            .map(|profile| profile["name"].as_str().unwrap())
            .collect();
        names.sort_unstable();
        let expected = if gecko {
            ["Thread-3", "pin\"worker\n", "pt_data_pin"]
        } else {
            [
                "PID 11 / Thread-2 (pin\"worker\n)",
                "PID 11 / Thread-3",
                "PID 12 / Thread-2 (pt_data_pin)",
            ]
        };
        assert_eq!(names, expected);
    }
}
