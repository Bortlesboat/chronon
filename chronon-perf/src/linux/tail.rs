//! Coordination between perf capture and live spool replay.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::*;

#[derive(Debug, thiserror::Error)]
#[error("perf output worker failed")]
pub(super) struct OutputWorkerFailed;

pub(super) struct LiveTailContext<'a> {
    pub(super) root_pid: i32,
    pub(super) output: &'a str,
    pub(super) include_kernel: bool,
    pub(super) running: &'a AtomicBool,
}

/// Run capture and live replay together, then combine their results.
///
/// A replay failure asks the capture loop to stop. The replay error wins when
/// capture stopped for that reason, so callers see the original output error.
pub(super) fn record_with_live_tail<F, T>(
    mut recorder: PerfRecorder,
    reader: LiveReader,
    processes: &mut FxHashSet<i32>,
    context: LiveTailContext<'_>,
    collector_factory: F,
    record: impl FnOnce(&mut PerfRecorder, &AtomicBool) -> Result<T>,
) -> Result<(T, stackpulse::RecordingSummary, PerfReplaySummary)>
where
    F: FnOnce(PerfCollectorContext) -> Result<PreparedReplay> + Send,
{
    let worker_error = AtomicBool::new(false);
    let capture_complete = AtomicBool::new(false);
    let capture_failed = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            run_tail_worker(
                reader,
                processes,
                context,
                collector_factory,
                &capture_complete,
                &capture_failed,
                &worker_error,
            )
        });
        let recording_result = record(&mut recorder, &worker_error);
        capture_failed.store(recording_result.is_err(), Ordering::SeqCst);
        // Finish the writer before marking capture complete. The reader must
        // see the spool trailer before it decides that replay is done.
        let finish_result = recorder.finish();
        capture_complete.store(true, Ordering::SeqCst);
        let tail_result: Result<PerfReplaySummary> = worker
            .join()
            .map_err(|_| io::Error::other("perf output worker panicked").into())
            .and_then(|result| result);
        // OutputWorkerFailed is only a signal from the capture loop. Preserve
        // the worker's specific collector or replay error when it is available.
        if recording_result
            .as_ref()
            .is_err_and(|error| error.is::<OutputWorkerFailed>())
        {
            if let Err(error) = tail_result {
                return Err(error);
            }
        }
        Ok((recording_result?, finish_result?, tail_result?))
    })
}

fn run_tail_worker<F>(
    mut reader: LiveReader,
    processes: &mut FxHashSet<i32>,
    context: LiveTailContext<'_>,
    collector_factory: F,
    capture_complete: &AtomicBool,
    capture_failed: &AtomicBool,
    worker_error: &AtomicBool,
) -> Result<PerfReplaySummary>
where
    F: FnOnce(PerfCollectorContext) -> Result<PreparedReplay>,
{
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        replay_tail(
            &mut reader,
            processes,
            context,
            collector_factory,
            capture_complete,
            capture_failed,
        )
    }))
    .unwrap_or_else(|_| Err(io::Error::other("perf output worker panicked").into()));
    if result.is_err() {
        worker_error.store(true, Ordering::SeqCst);
        // Perf-map cleanup still needs every process record, even after replay
        // fails. Drain metadata without trying to publish more samples.
        collect_processes_until_complete(&mut reader, processes);
    }
    result
}

fn replay_tail<F>(
    reader: &mut LiveReader,
    processes: &mut FxHashSet<i32>,
    context: LiveTailContext<'_>,
    collector_factory: F,
    capture_complete: &AtomicBool,
    capture_failed: &AtomicBool,
) -> Result<PerfReplaySummary>
where
    F: FnOnce(PerfCollectorContext) -> Result<PreparedReplay>,
{
    let collector = collector_factory(PerfCollectorContext {
        root_pid: context.root_pid,
        start_timestamp_us: reader
            .started_at()
            .map(|time| time.duration_since(UNIX_EPOCH))
            .transpose()?
            .unwrap_or_default()
            .as_micros()
            .try_into()
            .unwrap_or(u64::MAX),
        sample_interval_us: reader
            .nominal_interval()
            .unwrap_or_default()
            .as_micros()
            .try_into()
            .unwrap_or(u64::MAX),
    })?;
    let mut session = reader
        .symbolizer()
        .native(native_symbolizer_factory())
        .build()?
        .cache_stacks::<CachedPreparedStack>(LIVE_REPLAY_STACK_CACHE_LIMIT);
    let mut engine = ReplayEngine::new(collector, context.include_kernel);
    loop {
        if capture_complete.load(Ordering::SeqCst) && !context.running.load(Ordering::SeqCst) {
            return Err(PerfReplayCancelled.into());
        }
        match session.poll(Duration::from_millis(100))? {
            ReadStatus::Batch(mut batch) => {
                processes.extend(batch.processes().iter().map(|pid| pid.get()));
                for sample in batch.samples() {
                    if capture_complete.load(Ordering::SeqCst)
                        && !context.running.load(Ordering::SeqCst)
                    {
                        return Err(PerfReplayCancelled.into());
                    }
                    let timestamp = match sample.recorded_at()? {
                        Some(time) => time.duration_since(UNIX_EPOCH)?,
                        None => sample.monotonic_timestamp(),
                    };
                    let timestamp_us = timestamp.as_micros().try_into().unwrap_or(u64::MAX);
                    engine.process_stack(&mut batch, sample, timestamp_us)?;
                }
                engine.flush()?;
            }
            ReadStatus::Pending => {}
            ReadStatus::Finished(_) => break,
        }
    }
    let local_output_samples = engine.local_sample_count();
    let summary = PerfReplaySummary {
        output_samples: engine.sample_count(),
        local_output_samples: local_output_samples.unwrap_or(0),
        filtered_stack_samples: engine.filtered_stack_samples(),
    };
    // Drop the session's borrows before finalizing the collector. Do not publish
    // output until capture has ended successfully and replay was not canceled.
    drop(session);
    if capture_failed.load(Ordering::SeqCst) {
        return Err(io::Error::other("perf recording aborted").into());
    }
    if !context.running.load(Ordering::SeqCst) {
        return Err(PerfReplayCancelled.into());
    }
    engine.finish(context.output)?;
    if local_output_samples == Some(0) {
        remove_stale_output(context.output)?;
    }
    Ok(summary)
}

fn collect_processes_until_complete(reader: &mut LiveReader, processes: &mut FxHashSet<i32>) {
    loop {
        match reader.poll(Duration::from_millis(100)) {
            Ok(ReadStatus::Batch(batch)) => {
                processes.extend(batch.processes().iter().map(|pid| pid.get()));
            }
            Ok(ReadStatus::Pending) => {}
            Ok(ReadStatus::Finished(_)) | Err(_) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chronon_formats::collectors::StackCountCollector;
    use stackpulse::bench_support::{BenchSpoolSample, FrameMode, FrameRecord, LiveSpoolFixture};

    #[test]
    fn published_samples_reach_real_collectors_across_cache_and_handle_resets() {
        for (count, distinct) in [(100, false), (4200, true)] {
            let directory = tempfile::tempdir().unwrap();
            let spool = std::fs::File::create(directory.path().join("capture.spool")).unwrap();
            let (mut producer, mut reader) = LiveSpoolFixture::new(spool, true).unwrap();
            for index in 0..count {
                let address = 0x1500 + if distinct { index } else { 0 };
                producer
                    .append(&BenchSpoolSample {
                        timestamp_ns: index * 1_000_000,
                        process_id: 77,
                        thread_id: 78,
                        frames: vec![FrameRecord {
                            module_id: None,
                            file_relative_ip: address,
                            abs_ip: address,
                            mode: FrameMode::User,
                        }],
                    })
                    .unwrap();
            }
            producer.finish().unwrap();
            let output = directory.path().join("profile.collapsed");
            let mut processes = FxHashSet::default();
            let running = AtomicBool::new(true);
            let complete = AtomicBool::new(true);
            let summary = replay_tail(
                &mut reader,
                &mut processes,
                LiveTailContext {
                    root_pid: 77,
                    output: output.to_str().unwrap(),
                    include_kernel: false,
                    running: &running,
                },
                |_| Ok(StackCountCollector::collapsed(output.to_str().unwrap()).into()),
                &complete,
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(summary.output_samples, count);
            assert_eq!(summary.local_output_samples, count);
            let collapsed = std::fs::read_to_string(output).unwrap();
            let total: u64 = collapsed
                .lines()
                .map(|line| line.rsplit_once(' ').unwrap().1.parse::<u64>().unwrap())
                .sum();
            assert_eq!(total, count);
            assert_eq!(processes, [77].into_iter().collect());
            assert!(matches!(
                reader.poll(Duration::ZERO).unwrap(),
                ReadStatus::Finished(_)
            ));
        }
    }

    #[test]
    fn perf_map_changes_reach_output_across_published_batches() {
        let directory = tempfile::tempdir().unwrap();
        let spool = std::fs::File::create(directory.path().join("capture.spool")).unwrap();
        let (mut producer, mut reader) = LiveSpoolFixture::new(spool, true).unwrap();
        let mut session = reader
            .symbolizer()
            .perf_map_dir(directory.path())
            .build()
            .unwrap()
            .cache_stacks::<CachedPreparedStack>(LIVE_REPLAY_STACK_CACHE_LIMIT);
        let output = directory.path().join("profile.collapsed");
        let mut engine = ReplayEngine::new(
            StackCountCollector::collapsed(output.to_str().unwrap()).into(),
            false,
        );
        for (name, count) in [("before", 5), ("after_refresh", 7)] {
            std::fs::write(
                directory.path().join("perf-77.map"),
                format!("1500 10 {name}\n"),
            )
            .unwrap();
            for index in 0..count {
                producer
                    .append(&BenchSpoolSample {
                        timestamp_ns: index * 1_000_000,
                        process_id: 77,
                        thread_id: 78,
                        frames: vec![FrameRecord {
                            module_id: None,
                            file_relative_ip: 0x1500,
                            abs_ip: 0x1500,
                            mode: FrameMode::User,
                        }],
                    })
                    .unwrap();
            }
            producer.flush().unwrap();
            let mut delivered = 0;
            while let ReadStatus::Batch(mut batch) = session.poll(Duration::ZERO).unwrap() {
                delivered += batch.samples().len();
                for sample in batch.samples() {
                    engine.process_stack(&mut batch, sample, 0).unwrap();
                }
                engine.flush().unwrap();
            }
            assert_eq!(delivered, count as usize);
        }
        producer.finish().unwrap();
        assert!(matches!(
            session.poll(Duration::ZERO).unwrap(),
            ReadStatus::Finished(_)
        ));
        assert_eq!(engine.sample_count(), 12);
        engine.finish(output.to_str().unwrap()).unwrap();
        let collapsed = std::fs::read_to_string(output).unwrap();
        let mut lines: Vec<_> = collapsed.lines().collect();
        lines.sort_unstable();
        assert_eq!(
            lines,
            ["after_refresh [perf-77.map] 7", "before [perf-77.map] 5"]
        );
    }

    #[test]
    fn abandoned_producer_is_not_successful_replay() {
        let directory = tempfile::tempdir().unwrap();
        let spool = std::fs::File::create(directory.path().join("capture.spool")).unwrap();
        let (producer, mut reader) = LiveSpoolFixture::new(spool, true).unwrap();
        drop(producer);
        let output = directory.path().join("profile.collapsed");
        let mut processes = FxHashSet::default();
        let running = AtomicBool::new(true);
        let complete = AtomicBool::new(true);
        let error = replay_tail(
            &mut reader,
            &mut processes,
            LiveTailContext {
                root_pid: 77,
                output: output.to_str().unwrap(),
                include_kernel: false,
                running: &running,
            },
            |_| Ok(StackCountCollector::collapsed(output.to_str().unwrap()).into()),
            &complete,
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(error.to_string().contains("abandoned"));
        assert!(!output.exists());
    }

    #[test]
    fn first_interrupt_stops_capture_without_canceling_live_replay() {
        let directory = tempfile::tempdir().unwrap();
        let spool = std::fs::File::create(directory.path().join("capture.spool")).unwrap();
        let (mut producer, mut reader) = LiveSpoolFixture::new(spool, true).unwrap();
        producer
            .append(&BenchSpoolSample {
                timestamp_ns: 1_000_000,
                process_id: 77,
                thread_id: 78,
                frames: vec![FrameRecord {
                    module_id: None,
                    file_relative_ip: 0x1500,
                    abs_ip: 0x1500,
                    mode: FrameMode::User,
                }],
            })
            .unwrap();
        producer.flush().unwrap();
        let output = directory.path().join("profile.collapsed");
        let mut processes = FxHashSet::default();
        let running = AtomicBool::new(false);
        let complete = AtomicBool::new(false);
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let producer = producer;
            scope.spawn(|| {
                let result = replay_tail(
                    &mut reader,
                    &mut processes,
                    LiveTailContext {
                        root_pid: 77,
                        output: output.to_str().unwrap(),
                        include_kernel: false,
                        running: &running,
                    },
                    |_| {
                        started_tx.send(()).unwrap();
                        Ok(StackCountCollector::collapsed(output.to_str().unwrap()).into())
                    },
                    &complete,
                    &AtomicBool::new(false),
                );
                result_tx.send(result).unwrap();
            });
            started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(matches!(
                result_rx.recv_timeout(Duration::from_millis(50)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ));
            assert!(take_recording_interrupt(&running));
            producer.finish().unwrap();
            complete.store(true, Ordering::SeqCst);
            let summary = result_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap();
            assert_eq!(summary.output_samples, 1);
        });
        assert!(output.exists());
    }

    #[test]
    fn interrupt_after_capture_cancels_replay_before_publishing_output() {
        let directory = tempfile::tempdir().unwrap();
        let spool = std::fs::File::create(directory.path().join("capture.spool")).unwrap();
        let (producer, mut reader) = LiveSpoolFixture::new(spool, true).unwrap();
        producer.finish().unwrap();
        let output = directory.path().join("profile.collapsed");
        let mut processes = FxHashSet::default();
        let running = AtomicBool::new(false);
        let complete = AtomicBool::new(true);
        let error = replay_tail(
            &mut reader,
            &mut processes,
            LiveTailContext {
                root_pid: 77,
                output: output.to_str().unwrap(),
                include_kernel: false,
                running: &running,
            },
            |_| Ok(StackCountCollector::collapsed(output.to_str().unwrap()).into()),
            &complete,
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(error.downcast_ref::<PerfReplayCancelled>().is_some());
        assert!(!output.exists());
    }

    #[test]
    fn worker_panic_signals_recording_and_drains_later_process_records() {
        let directory = tempfile::tempdir().unwrap();
        let spool = std::fs::File::create(directory.path().join("capture.spool")).unwrap();
        let (producer, reader) = LiveSpoolFixture::new(spool, true).unwrap();
        let output = directory.path().join("profile.collapsed");
        let mut processes = FxHashSet::default();
        let running = AtomicBool::new(true);
        let complete = AtomicBool::new(false);
        let failed = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let mut producer = producer;
            let worker = scope.spawn(|| {
                run_tail_worker(
                    reader,
                    &mut processes,
                    LiveTailContext {
                        root_pid: 77,
                        output: output.to_str().unwrap(),
                        include_kernel: false,
                        running: &running,
                    },
                    |_| panic!("collector construction failed"),
                    &complete,
                    &AtomicBool::new(false),
                    &failed,
                )
            });
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !failed.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
                std::thread::yield_now();
            }
            assert!(failed.load(Ordering::SeqCst));
            producer
                .append(&BenchSpoolSample {
                    timestamp_ns: 1_000_000,
                    process_id: 99,
                    thread_id: 99,
                    frames: vec![FrameRecord {
                        module_id: None,
                        file_relative_ip: 0x1500,
                        abs_ip: 0x1500,
                        mode: FrameMode::User,
                    }],
                })
                .unwrap();
            producer.finish().unwrap();
            complete.store(true, Ordering::SeqCst);
            let error = worker.join().unwrap().unwrap_err();
            assert!(error.to_string().contains("worker panicked"));
        });
        assert_eq!(processes, [99].into_iter().collect());
        assert!(!output.exists());
    }

    #[test]
    fn capture_unwind_aborts_the_reader_before_the_scope_joins() {
        let directory = tempfile::tempdir().unwrap();
        let spool = std::fs::File::create(directory.path().join("capture.spool")).unwrap();
        let (producer, reader) = LiveSpoolFixture::new(spool, true).unwrap();
        let output = directory.path().join("profile.collapsed");
        let mut processes = FxHashSet::default();
        let running = AtomicBool::new(true);
        let complete = AtomicBool::new(false);
        let failed = AtomicBool::new(false);
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            std::thread::scope(|scope| {
                let _producer = producer;
                scope.spawn(|| {
                    let error = run_tail_worker(
                        reader,
                        &mut processes,
                        LiveTailContext {
                            root_pid: 77,
                            output: output.to_str().unwrap(),
                            include_kernel: false,
                            running: &running,
                        },
                        |_| Ok(StackCountCollector::collapsed(output.to_str().unwrap()).into()),
                        &complete,
                        &AtomicBool::new(false),
                        &failed,
                    )
                    .unwrap_err();
                    assert!(error.to_string().contains("abandoned"));
                });
                panic!("capture callback failed");
            });
        }));
        assert!(outcome.is_err());
        assert!(failed.load(Ordering::SeqCst));
        assert!(!output.exists());
    }

    #[test]
    fn failed_capture_does_not_publish_output() {
        let directory = tempfile::tempdir().unwrap();
        let spool = std::fs::File::create(directory.path().join("capture.spool")).unwrap();
        let (producer, mut reader) = LiveSpoolFixture::new(spool, true).unwrap();
        producer.finish().unwrap();
        let output = directory.path().join("profile.collapsed");
        std::fs::write(&output, "existing profile\n").unwrap();
        let error = replay_tail(
            &mut reader,
            &mut FxHashSet::default(),
            LiveTailContext {
                root_pid: 77,
                output: output.to_str().unwrap(),
                include_kernel: false,
                running: &AtomicBool::new(true),
            },
            |_| Ok(StackCountCollector::collapsed(output.to_str().unwrap()).into()),
            &AtomicBool::new(false),
            &AtomicBool::new(true),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "perf recording aborted");
        assert_eq!(
            std::fs::read_to_string(output).unwrap(),
            "existing profile\n"
        );
    }

    #[test]
    fn capture_failure_preserves_output_and_primary_error() {
        for output_is_directory in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let output = directory.path().join("profile.collapsed");
            if output_is_directory {
                std::fs::create_dir(&output).unwrap();
            } else {
                std::fs::write(&output, "existing profile\n").unwrap();
            }
            let (_spool, spool) = temporary_spool().unwrap();
            let launch = Launch::new("/bin/sh").args(["-c", "i=0; while :; do i=$((i + 1)); done"]);
            let mut prepared = match PerfRecorder::builder(stackpulse::SampleRate::hz(100).unwrap())
                .include_kernel(false)
                .publish_interval(Duration::from_millis(500))
                .prepare(launch, spool)
            {
                Ok(prepared) => prepared,
                Err(error) if error.kind() == stackpulse::ErrorKind::Permission => {
                    eprintln!("skipping real perf capture: {error}");
                    return;
                }
                Err(error) => panic!("perf setup failed: {error}"),
            };
            let pid = prepared.pid().get();
            let reader = prepared.take_reader().unwrap();
            let (recorder, mut child) = prepared.start().unwrap();
            let mut processes = FxHashSet::default();
            let result: Result<((), _, _)> = record_with_live_tail(
                recorder,
                reader,
                &mut processes,
                LiveTailContext {
                    root_pid: pid,
                    output: output.to_str().unwrap(),
                    include_kernel: false,
                    running: &AtomicBool::new(true),
                },
                |_| Ok(StackCountCollector::collapsed(output.to_str().unwrap()).into()),
                |recorder, _| {
                    let deadline = Instant::now() + Duration::from_millis(300);
                    let mut polled = Ok(());
                    while Instant::now() < deadline {
                        if let Err(error) = recorder.poll(Duration::from_millis(20)) {
                            polled = Err(error);
                            break;
                        }
                    }
                    kill_process_tree(pid);
                    child.wait().unwrap();
                    polled.unwrap();
                    Err(io::Error::other("primary capture failure").into())
                },
            );
            assert_eq!(result.unwrap_err().to_string(), "primary capture failure");
            assert!(processes.contains(&pid));
            if !output_is_directory {
                assert_eq!(
                    std::fs::read_to_string(output).unwrap(),
                    "existing profile\n"
                );
            }
        }
    }
}
