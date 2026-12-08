//! Integration tests for `BinaryCollector`.

use chronon_formats::collectors::binary_format::ProfileReader;
use chronon_formats::collectors::{
    BinaryCollector, Collector, FrameFilters, PreparedReplay, SampleRun,
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use chronon_model::HybridFrame;
use chronon_model::ThreadStatus;
use chronon_model::{FrameInfo, FrameList, LocationInfo};

use crate::collector_common::*;
mod binary_collector {
    use super::*;

    #[cfg(target_os = "linux")]
    fn observe_directory_events(
        directory: &std::path::Path,
        action: impl FnOnce(),
    ) -> Vec<(u32, String)> {
        use std::ffi::CString;
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::os::unix::ffi::OsStrExt;

        // SAFETY: inotify_init1 takes flags only and returns a new descriptor.
        let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
        assert!(fd >= 0, "inotify_init1 failed");
        // SAFETY: the successful call above returned an owned descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let path =
            CString::new(directory.as_os_str().as_bytes()).expect("directory path has no NUL");
        // SAFETY: path is NUL-terminated and both descriptors remain live.
        let watch = unsafe {
            libc::inotify_add_watch(
                fd.as_raw_fd(),
                path.as_ptr(),
                libc::IN_CREATE | libc::IN_MOVED_TO,
            )
        };
        assert!(watch >= 0, "inotify_add_watch failed");

        action();

        let mut buffer = [0u8; 4096];
        // SAFETY: buffer is writable for its full length and fd is live.
        let count = unsafe { libc::read(fd.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len()) };
        assert!(count >= 0, "inotify read failed");

        let mut events = Vec::new();
        let mut offset = 0;
        while offset < count as usize {
            // SAFETY: inotify returns complete event records. The header can be
            // unaligned in the byte buffer, so read it with read_unaligned.
            let event = unsafe {
                std::ptr::read_unaligned(buffer[offset..].as_ptr().cast::<libc::inotify_event>())
            };
            let name_start = offset + std::mem::size_of::<libc::inotify_event>();
            let name_end = name_start + event.len as usize;
            let nul = buffer[name_start..name_end]
                .iter()
                .position(|byte| *byte == 0)
                .unwrap_or(event.len as usize);
            let name = String::from_utf8_lossy(&buffer[name_start..name_start + nul]).into_owned();
            events.push((event.mask, name));
            offset = name_end;
        }
        events
    }

    fn new_binary_collector(output_path: &str) -> BinaryCollector {
        BinaryCollector::new(
            output_path,
            (3, 12, 0),
            1_000_000,
            std::num::NonZeroU64::new(1000),
            true,
        )
        .expect("Failed to create collector")
    }

    #[test]
    fn shared_caller_ids_match_materialized_stacks() {
        use std::rc::Rc;
        let mut frames = importlib_mixed_frames();
        frames.resize(16, make_frame("caller", "app.py", 4));
        let callers = Rc::new(frames);
        let replacement = Rc::new(importlib_only_frames());
        let encode = |materialize| {
            let file = tempfile::NamedTempFile::new().unwrap();
            let mut collector = new_binary_collector(file.path().to_str().unwrap());
            for (tick, (tail, start, importlib)) in [
                (&callers, 0, true),
                (&callers, 0, true),
                (&callers, 0, true),
                (&callers, 1, true),
                (&callers, 1, false),
                (&replacement, 1, false),
                (&replacement, 1, false),
            ]
            .into_iter()
            .enumerate()
            {
                let leaf = make_frame("leaf", "app.py", tick as i32 + 1);
                let mut stack = FrameList::chain(vec![leaf], Rc::clone(tail), start);
                if materialize {
                    stack = FrameList::owned(stack.into_vec());
                }
                collector = collector.with_filters(FrameFilters {
                    importlib,
                    ..FrameFilters::default()
                });
                collector
                    .collect(1, 42, tick as u64, &stack, ThreadStatus::empty())
                    .unwrap();
            }
            Box::new(collector).finish().unwrap();
            std::fs::read(file.path()).unwrap()
        };
        assert!(encode(false) == encode(true));
    }

    #[test]
    fn average_survives_binary_snapshots_and_selected_replay() {
        use chronon_formats::collectors::SpeedscopeCollector;
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("capture.bin");
        let snapshot = dir.path().join("snapshot.bin");
        let output = dir.path().join("selected.json");
        let frames = FrameList::owned(vec![FrameInfo::synthetic("work")]);
        let mut writer = new_binary_collector(binary.to_str().unwrap());
        writer.set_sample_interval_ns(2_500.5);
        writer
            .collect(1, 1, 10, &frames, ThreadStatus::empty())
            .unwrap();
        writer.snapshot(snapshot.to_str().unwrap()).unwrap();
        writer.set_sample_interval_ns(5_000.5);
        writer
            .collect(1, 1, 20, &frames, ThreadStatus::empty())
            .unwrap();
        Box::new(writer).finish().unwrap();
        for (path, count, average) in [(&snapshot, 1, 2_500.5), (&binary, 2, 5_000.5)] {
            let reader = ProfileReader::open(path).unwrap();
            assert_eq!(reader.sample_count(), count);
            assert_eq!(reader.sample_interval().unwrap().get(), 1_000);
            assert_eq!(
                reader.capture_metadata().unwrap().sample_interval_ns(),
                Some(average)
            );
        }
        let reader = ProfileReader::open(binary).unwrap();
        let mut selected = SpeedscopeCollector::new(output.to_str().unwrap(), None).unwrap();
        selected.set_capture_metadata(reader.capture_metadata().unwrap());
        selected
            .collect(1, 1, 20, &frames, ThreadStatus::empty())
            .unwrap();
        Box::new(selected).finish().unwrap();
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(output).unwrap()).unwrap();
        assert_eq!(json["profiles"][0]["endValue"], 5.0005);
        assert_eq!(json["profiles"][0]["weights"], serde_json::json!([5.0005]));
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn prepared_binary_matches_live_with_filtered_and_mixed_stacks() {
        let directory = tempfile::tempdir().unwrap();
        let direct_path = directory.path().join("direct.bin");
        let prepared_path = directory.path().join("prepared.bin");
        let build = |path: &std::path::Path| {
            new_binary_collector(path.to_str().unwrap()).with_filters(FrameFilters {
                python_runtime: true,
                importlib: true,
            })
        };
        let mut direct = build(&direct_path);
        let mut prepared = PreparedReplay::from(build(&prepared_path));
        let mut python = make_frame("work", "/src/worker.py", 12);
        python.opcode = Some(44);
        let import = make_frame("bootstrap", "<frozen importlib._bootstrap>", 1);
        let mut kernel = make_hybrid_native_frame_with_details(NativeFrameDetails {
            name: "kernel_work",
            module: "kernel",
            file: Some("worker.c"),
            line: Some(20),
            column: Some(4),
            function_start_line: Some(18),
            function_start_column: None,
            offset: 0,
            pc: 0x4321,
        });
        if let HybridFrame::Native(frame) = &mut kernel {
            frame.kind = chronon_model::NativeFrameKind::Kernel;
        }
        let stacks = [
            FrameList::owned(vec![]),
            FrameList::owned(vec![import.clone()]),
            FrameList::from_hybrid(vec![
                HybridFrame::Python(python),
                HybridFrame::Python(import),
                make_hybrid_native_frame_with_runtime_symbol(
                    "runtime",
                    "python",
                    Some(1),
                    0x1234,
                    true,
                ),
                kernel,
                make_hybrid_native_frame_no_symbol(0x5678),
            ]),
        ];
        for (index, frames) in stacks.iter().enumerate() {
            let stack = prepared.prepare_stack(frames).unwrap();
            for offset in [0, 1] {
                let timestamp = 1_000_000 + index as u64 * 1000 + offset;
                direct
                    .collect(1, 2, timestamp, frames, ThreadStatus::ON_CPU)
                    .unwrap();
                if let Some(stack) = stack {
                    let sample = prepared
                        .prepare_sample(1, 2, timestamp, ThreadStatus::ON_CPU)
                        .unwrap()
                        .unwrap();
                    prepared.collect_sample(stack, sample).unwrap();
                }
            }
        }
        Box::new(direct).finish().unwrap();
        prepared.finish().unwrap();
        assert_eq!(
            std::fs::read(&direct_path).unwrap(),
            std::fs::read(prepared_path).unwrap()
        );
        assert_eq!(ProfileReader::open(direct_path).unwrap().sample_count(), 2);
    }

    #[test]
    fn binary_collector_writes_sample_runs() {
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_binary_collector(&output_path).with_filters(FrameFilters {
            importlib: true,
            ..FrameFilters::default()
        });
        collector
            .collect_run(
                1,
                2,
                SampleRun {
                    first_timestamp_us: 1_000_000,
                    last_timestamp_us: 1_002_000,
                    count: 3,
                    status: ThreadStatus::ON_CPU,
                },
                &make_frame_list(&[make_frame("weighted", "test.py", 42)]),
            )
            .unwrap();
        collector
            .collect_run(
                1,
                2,
                SampleRun {
                    first_timestamp_us: 1_003_000,
                    last_timestamp_us: 1_005_000,
                    count: 3,
                    status: ThreadStatus::ON_CPU,
                },
                &make_frame_list(&[make_frame("bootstrap", "<frozen importlib._bootstrap>", 1)]),
            )
            .unwrap();

        Box::new(collector).finish().unwrap();

        assert_eq!(ProfileReader::open(&output_path).unwrap().sample_count(), 3);
    }

    #[test]
    fn test_binary_snapshot_recovers_after_output_error() {
        let temp = tempfile::tempdir().expect("create temporary directory");
        let output_path = temp.path().join("profile.bin");
        let snapshot_path = temp.path().join("snapshot.bin");
        let missing_path = temp.path().join("missing").join("snapshot.bin");
        let output = output_path.to_str().expect("UTF-8 output path");
        let snapshot = snapshot_path.to_str().expect("UTF-8 snapshot path");
        let missing = missing_path.to_str().expect("UTF-8 missing path");
        let mut collector = new_binary_collector(output);
        let frames = vec![make_frame("snapshot", "test.py", 42)];

        collector
            .collect(
                1,
                1,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::empty(),
            )
            .expect("collect sample");
        let error = collector
            .snapshot(missing)
            .expect_err("snapshot below a missing directory must fail");

        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        collector.snapshot(snapshot).expect("write snapshot");
        assert_eq!(ProfileReader::open(snapshot).unwrap().sample_count(), 1);

        Box::new(collector).finish().expect("finish profile");
        assert_eq!(ProfileReader::open(output).unwrap().sample_count(), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn binary_snapshot_appears_by_atomic_rename() {
        let temp = tempfile::tempdir().expect("create temporary directory");
        let output_path = temp.path().join("profile.bin");
        let snapshot_path = temp.path().join("snapshot.bin");
        let output = output_path.to_str().expect("UTF-8 output path");
        let snapshot = snapshot_path.to_str().expect("UTF-8 snapshot path");
        let mut collector = new_binary_collector(output);
        collector
            .collect(
                1,
                1,
                1_000_000,
                &make_frame_list(&[make_frame("snapshot", "test.py", 42)]),
                ThreadStatus::empty(),
            )
            .expect("collect sample");

        let events = observe_directory_events(temp.path(), || {
            collector.snapshot(snapshot).expect("write snapshot");
        });
        assert!(events
            .iter()
            .any(|(mask, name)| name == "snapshot.bin" && mask & libc::IN_MOVED_TO != 0));
        assert!(!events
            .iter()
            .any(|(mask, name)| name == "snapshot.bin" && mask & libc::IN_CREATE != 0));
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
                1,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::empty(),
            )
            .unwrap();
        Box::new(collector).finish().expect("Failed to finish");

        // THEN
        let reader = ProfileReader::open(&output_path).expect("Failed to open");
        assert_eq!(reader.stats().compression, "zstd");
        let mut cursor = reader.samples().expect("open sample stream");
        let mut count = 0;
        while let Some(Ok(_)) = cursor.next_sample() {
            count += 1;
        }
        assert_eq!(count, 1);
    }

    #[test]
    fn test_binary_uncompressed_readable() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = BinaryCollector::new(
            &output_path,
            (3, 12, 0),
            1_000_000,
            std::num::NonZeroU64::new(1000),
            false,
        )
        .expect("Failed to create collector");
        let frames = vec![make_frame("plain", "test.py", 42)];

        // WHEN
        collector
            .collect(
                1,
                1,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::empty(),
            )
            .unwrap();
        Box::new(collector).finish().expect("Failed to finish");

        // THEN
        let reader = ProfileReader::open(&output_path).expect("Failed to open");
        assert_eq!(reader.stats().compression, "none");
        let mut cursor = reader.samples().expect("open sample stream");
        let mut count = 0;
        while let Some(Ok(_)) = cursor.next_sample() {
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
                1,
                12345,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::empty(),
            )
            .unwrap();
        Box::new(collector).finish().expect("Failed to finish");

        // THEN
        let reader = ProfileReader::open(&output_path).expect("Failed to open");
        assert_eq!(reader.sample_count(), 1);
        let mut cursor = reader.samples().expect("open sample stream");
        let sample = cursor.next_sample().unwrap().unwrap();
        assert_eq!(sample.thread_id.as_u64(), 12345);
        assert_eq!(sample.frames.len(), 1);
        let funcname = reader
            .resolve(sample.frames[0])
            .expect("Invalid string")
            .func_name;
        assert_eq!(funcname, "my_func");
    }

    #[test]
    fn test_binary_nonzero_process_id_roundtrip() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_binary_collector(&output_path);
        let frames = vec![make_frame("worker", "worker.py", 7)];
        let process_id: i32 = 42;

        // WHEN
        collector
            .collect(
                process_id,
                9999,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::empty(),
            )
            .unwrap();
        Box::new(collector).finish().expect("Failed to finish");

        // THEN
        let reader = ProfileReader::open(&output_path).expect("Failed to open");
        assert_eq!(reader.sample_count(), 1);
        let mut cursor = reader.samples().expect("open sample stream");
        let sample = cursor.next_sample().unwrap().unwrap();
        assert_eq!(sample.thread_id.as_u64(), 9999);
        assert_eq!(sample.process_id.as_u32() as i32, process_id);
        assert_eq!(sample.frames.len(), 1);
        let funcname = reader
            .resolve(sample.frames[0])
            .expect("Invalid string")
            .func_name;
        assert_eq!(funcname, "worker");
    }

    #[test]
    fn test_binary_preserves_python_opcodes() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_binary_collector(&output_path);
        let frame_list = FrameList::owned(vec![FrameInfo {
            file_name: "test.py".into(),
            location: LocationInfo {
                lineno: 42,
                end_lineno: 42,
                column: 0,
                end_column: 0,
            },
            func_name: "opcode_target".into(),
            opcode: Some(124),
            entry_frame: Default::default(),
            basename_start: 0,
        }]);

        // WHEN
        collector
            .collect(1, 12345, 1_000_000, &frame_list, ThreadStatus::empty())
            .unwrap();
        Box::new(collector).finish().expect("Failed to finish");

        // THEN
        let reader = ProfileReader::open(&output_path).expect("Failed to open");
        let mut cursor = reader.samples().expect("open sample stream");
        let sample = cursor.next_sample().unwrap().unwrap();
        let frame = reader
            .frames()
            .get(sample.frames[0] as usize)
            .expect("Invalid frame");
        assert_eq!(frame.position.opcode, Some(124));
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
                    1,
                    100,
                    1_000_000 + i * 2000,
                    &make_frame_list(&frames1),
                    ThreadStatus::empty(),
                )
                .unwrap();
            collector
                .collect(
                    1,
                    200,
                    1_000_000 + i * 2000 + 1000,
                    &make_frame_list(&frames2),
                    ThreadStatus::empty(),
                )
                .unwrap();
        }
        Box::new(collector).finish().expect("Failed to finish");

        // THEN
        let reader = ProfileReader::open(&output_path).expect("Failed to open");
        assert_eq!(reader.sample_count(), 20);
        let (mut t100, mut t200) = (0, 0);
        let mut cursor = reader.samples().expect("open sample stream");
        while let Some(Ok(sample)) = cursor.next_sample() {
            match sample.thread_id.as_u64() {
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
                1,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::empty(),
            )
            .unwrap();
        Box::new(collector).finish().expect("Failed to finish");

        // THEN
        let reader = ProfileReader::open(&output_path).expect("Failed to open");
        let mut cursor = reader.samples().expect("open sample stream");
        let sample = cursor.next_sample().unwrap().unwrap();
        let funcnames: Vec<String> = sample
            .frames
            .iter()
            .map(|&fidx| {
                reader
                    .resolve(fidx)
                    .expect("Invalid string")
                    .func_name
                    .to_string()
            })
            .collect();
        assert_eq!(sample.frames.len(), 2);
        assert!(funcnames.contains(&"inner".to_string()));
        assert!(funcnames.contains(&"outer".to_string()));
    }

    #[test]
    fn test_binary_hide_importlib_drops_importlib_frames() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_binary_collector(&output_path).with_filters(FrameFilters {
            importlib: true,
            ..Default::default()
        });
        let frames = importlib_mixed_frames();

        // WHEN
        collector
            .collect(
                1,
                1,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::empty(),
            )
            .unwrap();
        Box::new(collector).finish().unwrap();

        // THEN
        let funcnames = read_sample_funcnames(&output_path);
        assert!(
            funcnames.contains(&"user_func".to_string()),
            "{funcnames:?}"
        );
        assert!(
            funcnames.contains(&"<import foo.bar>".to_string()),
            "{funcnames:?}"
        );
        assert!(
            !funcnames.contains(&"_find_and_load_unlocked".to_string()),
            "{funcnames:?}"
        );
        assert!(
            !funcnames.contains(&"find_spec".to_string()),
            "{funcnames:?}"
        );
        assert_eq!(funcnames.len(), 2);
    }

    #[test]
    fn test_binary_all_importlib_filtered_emits_no_sample() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_binary_collector(&output_path).with_filters(FrameFilters {
            importlib: true,
            ..Default::default()
        });
        let frames = importlib_only_frames();

        // WHEN
        collector
            .collect(
                1,
                1,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::empty(),
            )
            .unwrap();
        assert_eq!(collector.sample_count(), 0);
        Box::new(collector).finish().unwrap();

        // THEN
        let reader = ProfileReader::open(&output_path).unwrap();
        let mut cursor = reader.samples().expect("open sample stream");
        assert!(cursor.next_sample().is_none());
    }

    /// Read the first sample's frame func names from a binary profile.
    fn read_sample_funcnames(path: &str) -> Vec<String> {
        let reader = ProfileReader::open(path).unwrap();
        let mut cursor = reader.samples().expect("open sample stream");
        let sample = cursor.next_sample().unwrap().unwrap();
        sample
            .frames
            .iter()
            .map(|&fidx| reader.resolve(fidx).unwrap().func_name.to_string())
            .collect()
    }

    #[test]
    fn test_binary_combined_frame_list() {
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
                1,
                1_000_000,
                &make_combined_frame_list(fresh, cached, 0),
                ThreadStatus::empty(),
            )
            .unwrap();
        Box::new(collector).finish().expect("Failed to finish");

        // THEN
        let reader = ProfileReader::open(&output_path).expect("Failed to open");
        let mut cursor = reader.samples().expect("open sample stream");
        let sample = cursor.next_sample().unwrap().unwrap();
        let funcnames: Vec<String> = sample
            .frames
            .iter()
            .map(|&fidx| {
                reader
                    .resolve(fidx)
                    .expect("Invalid string")
                    .func_name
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
        Box::new(collector).finish().expect("Failed to finish");

        // THEN
        let reader = ProfileReader::open(&output_path).expect("Failed to open");
        assert_eq!(reader.sample_count(), 1000);
        let mut cursor = reader.samples().expect("open sample stream");
        let mut count = 0;
        while let Some(Ok(_)) = cursor.next_sample() {
            count += 1;
        }
        assert_eq!(count, 1000);
    }

    #[test]
    fn test_binary_repeated_stack_cache_tracks_interleaved_threads() {
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_binary_collector(&output_path);
        let a = make_frame_list(&[make_frame("same", "a.py", 10)]);
        let new_line = make_frame_list(&[make_frame("same", "a.py", 20)]);
        let new_file = make_frame_list(&[make_frame("same", "b.py", 20)]);
        let new_func = make_frame_list(&[make_frame("changed", "b.py", 20)]);
        let samples = [
            (1, &a),
            (2, &a),
            (1, &a),
            (2, &a),
            (1, &new_line),
            (2, &new_file),
            (1, &new_func),
        ];

        for (i, (thread_id, stack)) in samples.into_iter().enumerate() {
            collector
                .collect(
                    1,
                    thread_id,
                    1_000_000 + i as u64 * 1000,
                    stack,
                    ThreadStatus::empty(),
                )
                .unwrap();
        }
        Box::new(collector).finish().unwrap();

        let reader = ProfileReader::open(&output_path).unwrap();
        let mut cursor = reader.samples().unwrap();
        for (file, func, line) in [
            ("a.py", "same", 10),
            ("a.py", "same", 10),
            ("a.py", "same", 10),
            ("a.py", "same", 10),
            ("a.py", "same", 20),
            ("b.py", "same", 20),
            ("b.py", "changed", 20),
        ] {
            let sample = cursor.next_sample().unwrap().unwrap();
            let frame = reader.resolve(sample.frames[0]).unwrap();
            assert_eq!(frame.file_name, file);
            assert_eq!(frame.func_name, func);
            assert_eq!(frame.line, line);
        }
        assert!(cursor.next_sample().is_none());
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
                1,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::empty(),
            )
            .unwrap();
        Box::new(collector).finish().expect("Failed to finish");

        // THEN
        let reader = ProfileReader::open(&output_path).expect("Failed to open");
        let mut cursor = reader.samples().expect("open sample stream");
        let sample = cursor.next_sample().unwrap().unwrap();
        let funcname = reader
            .resolve(sample.frames[0])
            .expect("Invalid string")
            .func_name;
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
                1,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::empty(),
            )
            .unwrap();
        Box::new(collector).finish().expect("Failed to finish");

        // THEN
        let reader = ProfileReader::open(&output_path).expect("Failed to open");
        let mut cursor = reader.samples().expect("open sample stream");
        let sample = cursor.next_sample().unwrap().unwrap();
        let frame = reader
            .frames()
            .get(sample.frames[0] as usize)
            .expect("Invalid frame");
        assert_eq!(frame.position.lineno, 0);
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
                1,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::empty(),
            )
            .unwrap();
        Box::new(collector).finish().expect("Failed to finish");

        // THEN
        let reader = ProfileReader::open(&output_path).expect("Failed to open");
        let mut cursor = reader.samples().expect("open sample stream");
        let sample = cursor.next_sample().unwrap().unwrap();
        let frame = reader
            .frames()
            .get(sample.frames[0] as usize)
            .expect("Invalid frame");
        assert_eq!(frame.position.lineno, -1);
    }

    #[test]
    fn test_binary_combined_frames_with_offset() {
        // GIVEN
        let (_temp, output_path) = temp_output_path();
        let mut collector = new_binary_collector(&output_path);
        let fresh = vec![make_frame("fresh", "fresh.py", 1)];
        let cached = vec![
            make_frame("skip_this", "skip.py", 1),
            make_frame("include_this", "include.py", 2),
            make_frame("include_too", "include.py", 3),
        ];
        let frame_list = make_combined_frame_list(fresh, cached, 1);

        // WHEN
        collector
            .collect(1, 1, 1_000_000, &frame_list, ThreadStatus::empty())
            .unwrap();
        Box::new(collector).finish().expect("Failed to finish");

        // THEN
        let reader = ProfileReader::open(&output_path).expect("Failed to open");
        let mut cursor = reader.samples().expect("open sample stream");
        let sample = cursor.next_sample().unwrap().unwrap();

        let funcnames: Vec<String> = sample
            .frames
            .iter()
            .map(|&fidx| {
                reader
                    .resolve(fidx)
                    .expect("Invalid string")
                    .func_name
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
        use chronon_model::ThreadStatus;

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
            ThreadStatus::from_bits_retain(0x8000_00c1),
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
                .collect(1, 1, 1_000_000 + i as u64 * 1000, &frame_list, status)
                .unwrap();
        }
        Box::new(collector).finish().expect("Failed to finish");

        // THEN
        let reader = ProfileReader::open(&output_path).expect("Failed to open");
        // Test array count fits in u32
        let expected_count = statuses.len() as u32;
        assert_eq!(reader.sample_count(), expected_count);

        let expected_flags: Vec<ThreadStatus> = statuses
            .iter()
            .map(|&ts| ThreadStatus::from_bits_truncate(ts.bits()))
            .collect();

        let mut read_flags: Vec<ThreadStatus> = Vec::new();
        let mut cursor = reader.samples().expect("open sample stream");
        while let Some(Ok(sample)) = cursor.next_sample() {
            read_flags.push(sample.status);
        }

        assert_eq!(
            expected_flags, read_flags,
            "ThreadStatus flags should be preserved through BinaryCollector round-trip"
        );
    }

    #[test]
    fn test_binary_status_flags_with_rle() {
        use chronon_model::ThreadStatus;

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
                .collect(1, 1, 1_000_000 + i * 1000, &frame_list, status)
                .unwrap();
        }
        Box::new(collector).finish().expect("Failed to finish");

        // THEN
        let reader = ProfileReader::open(&output_path).expect("Failed to open");

        let mut read_flags: Vec<ThreadStatus> = Vec::new();
        let mut cursor = reader.samples().expect("open sample stream");
        while let Some(Ok(sample)) = cursor.next_sample() {
            read_flags.push(sample.status);
        }

        let expected: Vec<ThreadStatus> = expected_flags
            .iter()
            .map(|&ts| ThreadStatus::from_bits_truncate(ts.bits()))
            .collect();

        assert_eq!(
            expected, read_flags,
            "Status flags should be preserved per-sample even through RLE encoding"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    mod hybrid_tests {
        use super::*;

        #[test]
        fn test_binary_hybrid_python_only() {
            // GIVEN
            let (_temp, output_path) = temp_output_path();
            let mut collector = new_binary_collector(&output_path);

            let hybrid = vec![
                make_hybrid_python_frame("py_inner", "inner.py", 10),
                make_hybrid_python_frame("py_outer", "outer.py", 20),
            ];
            let frame_list = FrameList::from_hybrid(hybrid);

            // WHEN
            collector
                .collect(1, 1, 1_000_000, &frame_list, ThreadStatus::empty())
                .unwrap();
            Box::new(collector).finish().expect("Failed to finish");

            // THEN
            let reader = ProfileReader::open(&output_path).expect("Failed to open");
            let mut cursor = reader.samples().expect("open sample stream");
            let sample = cursor.next_sample().unwrap().unwrap();

            let funcnames: Vec<String> = sample
                .frames
                .iter()
                .map(|&fidx| {
                    reader
                        .resolve(fidx)
                        .expect("Invalid string")
                        .func_name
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

            let hybrid = vec![
                make_hybrid_native_frame_with_symbol("malloc", "libc.so.6", Some(100), 0x7fff_1234),
                make_hybrid_native_frame_with_symbol(
                    "PyObject_Call",
                    "libpython3.12.so",
                    Some(200),
                    0x7fff_5678,
                ),
            ];
            let frame_list = FrameList::from_hybrid(hybrid);

            // WHEN
            collector
                .collect(1, 1, 1_000_000, &frame_list, ThreadStatus::empty())
                .unwrap();
            Box::new(collector).finish().expect("Failed to finish");

            // THEN
            let reader = ProfileReader::open(&output_path).expect("Failed to open");
            let mut cursor = reader.samples().expect("open sample stream");
            let sample = cursor.next_sample().unwrap().unwrap();

            let funcnames: Vec<String> = sample
                .frames
                .iter()
                .map(|&fidx| {
                    reader
                        .resolve(fidx)
                        .expect("Invalid string")
                        .func_name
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

            let hybrid = vec![
                make_hybrid_native_frame_no_symbol(0xdead_beef),
                make_hybrid_native_frame_no_symbol(0xcafe_babe),
            ];
            let frame_list = FrameList::from_hybrid(hybrid);

            // WHEN
            collector
                .collect(1, 1, 1_000_000, &frame_list, ThreadStatus::empty())
                .unwrap();
            Box::new(collector).finish().expect("Failed to finish");

            // THEN
            let reader = ProfileReader::open(&output_path).expect("Failed to open");
            let mut cursor = reader.samples().expect("open sample stream");
            let sample = cursor.next_sample().unwrap().unwrap();

            let funcnames: Vec<String> = sample
                .frames
                .iter()
                .map(|&fidx| {
                    reader
                        .resolve(fidx)
                        .expect("Invalid string")
                        .func_name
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

            let hybrid = vec![
                make_hybrid_python_frame("py_top", "top.py", 1),
                make_hybrid_native_frame_with_symbol("c_middle", "libext.so", Some(50), 0x1234),
                make_hybrid_python_frame("py_bottom", "bottom.py", 100),
            ];
            let frame_list = FrameList::from_hybrid(hybrid);

            // WHEN
            collector
                .collect(1, 1, 1_000_000, &frame_list, ThreadStatus::empty())
                .unwrap();
            Box::new(collector).finish().expect("Failed to finish");

            // THEN
            let reader = ProfileReader::open(&output_path).expect("Failed to open");
            let mut cursor = reader.samples().expect("open sample stream");
            let sample = cursor.next_sample().unwrap().unwrap();

            let funcnames: Vec<String> = sample
                .frames
                .iter()
                .map(|&fidx| {
                    reader
                        .resolve(fidx)
                        .expect("Invalid string")
                        .func_name
                        .to_string()
                })
                .collect();

            assert_eq!(sample.frames.len(), 3);
            assert!(funcnames.contains(&"py_top".to_string()));
            assert!(funcnames.contains(&"c_middle".to_string()));
            assert!(funcnames.contains(&"py_bottom".to_string()));
        }

        #[test]
        fn test_binary_hybrid_empty_stack_records_nothing() {
            // GIVEN
            let (_temp, output_path) = temp_output_path();
            let mut collector = new_binary_collector(&output_path);

            let hybrid = vec![];
            let frame_list = FrameList::from_hybrid(hybrid);

            // WHEN
            collector
                .collect(1, 1, 1_000_000, &frame_list, ThreadStatus::empty())
                .unwrap();
            assert_eq!(collector.sample_count(), 0);
            Box::new(collector).finish().expect("Failed to finish");

            // THEN
            // An empty stack must not produce a phantom zero-frame entry
            // in the spool. Replay would otherwise see meaningless samples.
            let reader = ProfileReader::open(&output_path).expect("Failed to open");
            let mut cursor = reader.samples().expect("open sample stream");
            assert!(cursor.next_sample().is_none());
        }

        #[test]
        fn test_binary_hybrid_native_line_none() {
            // GIVEN
            let (_temp, output_path) = temp_output_path();
            let mut collector = new_binary_collector(&output_path);

            let hybrid = vec![make_hybrid_native_frame_with_symbol(
                "func_no_line",
                "module.so",
                None,
                0x1234,
            )];
            let frame_list = FrameList::from_hybrid(hybrid);

            // WHEN
            collector
                .collect(1, 1, 1_000_000, &frame_list, ThreadStatus::empty())
                .unwrap();
            Box::new(collector).finish().expect("Failed to finish");

            // THEN
            let reader = ProfileReader::open(&output_path).expect("Failed to open");
            let mut cursor = reader.samples().expect("open sample stream");
            let sample = cursor.next_sample().unwrap().unwrap();
            let frame = reader
                .frames()
                .get(sample.frames[0] as usize)
                .expect("Invalid frame");
            assert_eq!(frame.position.lineno, -1);
        }

        #[test]
        fn test_binary_hybrid_verifies_frame_order() {
            // GIVEN
            let (_temp, output_path) = temp_output_path();
            let mut collector = new_binary_collector(&output_path);

            let hybrid = vec![
                make_hybrid_python_frame("inner", "inner.py", 1),
                make_hybrid_native_frame_with_symbol("middle", "lib.so", Some(50), 0x1234),
                make_hybrid_python_frame("outer", "outer.py", 100),
            ];
            let frame_list = FrameList::from_hybrid(hybrid);

            // WHEN
            collector
                .collect(1, 1, 1_000_000, &frame_list, ThreadStatus::empty())
                .unwrap();
            Box::new(collector).finish().expect("Failed to finish");

            // THEN
            let reader = ProfileReader::open(&output_path).expect("Failed to open");
            let mut cursor = reader.samples().expect("open sample stream");
            let sample = cursor.next_sample().unwrap().unwrap();

            let funcnames: Vec<String> = sample
                .frames
                .iter()
                .map(|&fidx| {
                    reader
                        .resolve(fidx)
                        .expect("Invalid string")
                        .func_name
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

            let hybrid = vec![make_hybrid_native_frame_with_symbol(
                "func",
                "/usr/lib/libc.so.6",
                Some(42),
                0x1234,
            )];
            let frame_list = FrameList::from_hybrid(hybrid);

            // WHEN
            collector
                .collect(1, 1, 1_000_000, &frame_list, ThreadStatus::empty())
                .unwrap();
            Box::new(collector).finish().expect("Failed to finish");

            // THEN
            let reader = ProfileReader::open(&output_path).expect("Failed to open");
            let mut cursor = reader.samples().expect("open sample stream");
            let sample = cursor.next_sample().unwrap().unwrap();
            let filename = reader
                .resolve(sample.frames[0])
                .expect("Invalid string")
                .file_name;
            assert_eq!(filename, "/usr/lib/libc.so.6");
        }

        #[test]
        fn test_binary_hybrid_native_source_file_and_column_are_preserved() {
            let (_temp, output_path) = temp_output_path();
            let mut collector = new_binary_collector(&output_path);

            let hybrid = vec![make_hybrid_native_frame_with_details(NativeFrameDetails {
                name: "native_func",
                module: "/usr/lib/libnative.so",
                file: Some("/work/src/native.c"),
                line: Some(42),
                column: Some(7),
                function_start_line: Some(40),
                function_start_column: Some(3),
                offset: 0x123,
                pc: 0x7fff_1234,
            })];
            let frame_list = FrameList::from_hybrid(hybrid);

            collector
                .collect(1, 1, 1_000_000, &frame_list, ThreadStatus::empty())
                .unwrap();
            Box::new(collector).finish().expect("Failed to finish");

            let reader = ProfileReader::open(&output_path).expect("Failed to open");
            let mut cursor = reader.samples().expect("open sample stream");
            let sample = cursor.next_sample().unwrap().unwrap();
            let frame = reader.resolve(sample.frames[0]).expect("Invalid frame");

            assert_eq!(frame.file_name, "/work/src/native.c");
            assert_eq!(frame.line, 42);
            assert_eq!(frame.column, Some(7));
        }

        #[test]
        fn test_binary_hybrid_unsymbolized_format() {
            // GIVEN
            let (_temp, output_path) = temp_output_path();
            let mut collector = new_binary_collector(&output_path);

            let hybrid = vec![make_hybrid_native_frame_no_symbol(0x1234_5678_abcd)];
            let frame_list = FrameList::from_hybrid(hybrid);

            // WHEN
            collector
                .collect(1, 1, 1_000_000, &frame_list, ThreadStatus::empty())
                .unwrap();
            Box::new(collector).finish().expect("Failed to finish");

            // THEN
            let reader = ProfileReader::open(&output_path).expect("Failed to open");
            let mut cursor = reader.samples().expect("open sample stream");
            let sample = cursor.next_sample().unwrap().unwrap();
            let resolved = reader.resolve(sample.frames[0]).expect("Invalid string");
            let funcname = resolved.func_name;
            let filename = resolved.file_name;
            assert_eq!(funcname, "<0x12345678abcd>");
            assert_eq!(filename, "<unknown>");
            assert_eq!(resolved.line, -1);
        }

        #[test]
        fn test_binary_hybrid_unicode_native_symbol() {
            // GIVEN
            let (_temp, output_path) = temp_output_path();
            let mut collector = new_binary_collector(&output_path);

            let hybrid = vec![make_hybrid_native_frame_with_symbol(
                "函数名称",
                "/путь/модуль.so",
                Some(42),
                0x1234,
            )];
            let frame_list = FrameList::from_hybrid(hybrid);

            // WHEN
            collector
                .collect(1, 1, 1_000_000, &frame_list, ThreadStatus::empty())
                .unwrap();
            Box::new(collector).finish().expect("Failed to finish");

            // THEN
            let reader = ProfileReader::open(&output_path).expect("Failed to open");
            let mut cursor = reader.samples().expect("open sample stream");
            let sample = cursor.next_sample().unwrap().unwrap();
            let resolved = reader.resolve(sample.frames[0]).expect("Invalid string");
            let funcname = resolved.func_name;
            let filename = resolved.file_name;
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

            let hybrid = frames;
            let frame_list = FrameList::from_hybrid(hybrid);

            // WHEN
            collector
                .collect(1, 1, 1_000_000, &frame_list, ThreadStatus::empty())
                .unwrap();
            Box::new(collector).finish().expect("Failed to finish");

            // THEN
            let reader = ProfileReader::open(&output_path).expect("Failed to open");
            let mut cursor = reader.samples().expect("open sample stream");
            let sample = cursor.next_sample().unwrap().unwrap();
            assert_eq!(sample.frames.len(), 100);
        }
    }

    #[test]
    fn test_binary_drop_without_finish_leaves_no_files() {
        // GIVEN a collector with recorded samples that is never finished
        let (_dir, output_path) = absent_output_path();
        let mut collector = new_binary_collector(&output_path);
        let frames = vec![make_frame("worker", "app.py", 10)];
        collector
            .collect(
                1,
                1,
                1_000_000,
                &make_frame_list(&frames),
                ThreadStatus::empty(),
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
    fn test_binary_finish_rename_failure_preserves_dir_and_cleans_up() {
        assert_finish_onto_directory_is_clean(|output_path| {
            Box::new(new_binary_collector(output_path))
        });
    }
}
