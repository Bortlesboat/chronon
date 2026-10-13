//! Capture, collector ingestion, prepared replay, and output finalization.
//!
//! Each timed iteration owns a bounded batch. Divan creates its collector and
//! warms its intern tables outside the timer. Each case validates a preflight
//! output once. Cleanup finalizes outside the timer, except in `finish`.

use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use chronon::{FrameInfo, FrameList, LocationInfo, ThreadStatus};
use chronon_formats::collectors::{
    binary_format::ProfileReader, BinaryCollector, ChrometraceCollector, Collector, FrameFilters,
    GeckoCollector, GeckoOptions, PprofCollector, PprofProfileKind, PreparedReplay,
    PreparedStackId, SpeedscopeCollector, StackCountCollector,
};
use divan::{black_box, Bencher};

const CAPTURE_PASSES: u32 = 64;
const COLLECTOR_SAMPLES: u32 = 1_024;
const FINISH_SAMPLES: u32 = 4_096;
// The binary encoder flushes at 65,536 samples or its byte limit. Cross at
// least two block boundaries so these rows include compression and rotation.
const STREAMING_SAMPLES: u32 = 131_072;
// PreparedReplay automatically flushes a run at 4,096 samples.
const REPLAY_BATCH_SAMPLES: u32 = 8_192;
const START_US: u64 = 1_000_000;
const INTERVAL_US: u64 = 1_000;
const STACK_COUNT: usize = 64;
const STACK_FILENAME: &str = "/srv/benchmark/work.py";
// Synthetic stacks have no version-dependent opcodes. Live capture overrides
// this metadata with the fixture's interpreter version.
const SYNTHETIC_PYTHON_VERSION: (u32, u32, u32) = (3, 14, 0);

#[derive(Clone, Copy, Debug)]
enum Format {
    Binary,
    BinaryRaw,
    Gecko,
    Speedscope,
    Chrometrace,
    Collapsed,
    Pprof,
    Flamegraph,
}

const FORMATS: &[Format] = &[
    Format::Binary,
    Format::BinaryRaw,
    Format::Gecko,
    Format::Speedscope,
    Format::Chrometrace,
    Format::Collapsed,
    Format::Pprof,
];

impl Format {
    fn binary(self, path: &Path, version: (u32, u32, u32)) -> BinaryCollector {
        let (major, minor, patch) = version;
        BinaryCollector::new(
            path,
            (
                major.try_into().unwrap(),
                minor.try_into().unwrap(),
                patch.try_into().unwrap(),
            ),
            START_US,
            NonZeroU64::new(INTERVAL_US),
            matches!(self, Self::Binary),
        )
        .expect("create binary collector")
    }

    fn gecko(path: &Path) -> GeckoCollector {
        GeckoCollector::with_options(
            path,
            START_US,
            NonZeroU64::new(INTERVAL_US),
            GeckoOptions::default(),
        )
        .expect("create Gecko collector")
    }

    fn speedscope(path: &Path) -> SpeedscopeCollector {
        SpeedscopeCollector::new(path.to_str().unwrap(), NonZeroU64::new(INTERVAL_US))
            .expect("create Speedscope collector")
    }

    fn chrometrace(path: &Path) -> ChrometraceCollector {
        ChrometraceCollector::new(path, START_US, NonZeroU64::new(INTERVAL_US))
            .expect("create Chrometrace collector")
    }

    fn pprof(path: &Path) -> PprofCollector {
        PprofCollector::new(
            path.to_str().unwrap(),
            START_US,
            NonZeroU64::new(INTERVAL_US),
            PprofProfileKind::Wall,
        )
    }

    fn collector(self, path: &Path, version: (u32, u32, u32)) -> Box<dyn Collector> {
        match self {
            Self::Binary | Self::BinaryRaw => Box::new(self.binary(path, version)),
            Self::Gecko => Box::new(Self::gecko(path)),
            Self::Speedscope => Box::new(Self::speedscope(path)),
            Self::Chrometrace => Box::new(Self::chrometrace(path)),
            Self::Collapsed => Box::new(StackCountCollector::collapsed(path.to_str().unwrap())),
            Self::Pprof => Box::new(Self::pprof(path)),
            Self::Flamegraph => {
                Box::new(StackCountCollector::flamegraph(path.to_str().unwrap(), 1))
            }
        }
    }

    fn replay(self, path: &Path) -> PreparedReplay {
        match self {
            Self::Binary | Self::BinaryRaw => self.binary(path, SYNTHETIC_PYTHON_VERSION).into(),
            Self::Gecko => Self::gecko(path).into(),
            Self::Speedscope => Self::speedscope(path).into(),
            Self::Chrometrace => Self::chrometrace(path).into(),
            Self::Collapsed => StackCountCollector::collapsed(path.to_str().unwrap()).into(),
            Self::Pprof => Self::pprof(path).into(),
            Self::Flamegraph => StackCountCollector::flamegraph(path.to_str().unwrap(), 1).into(),
        }
    }
}

struct Artifact {
    path: PathBuf,
    format: Format,
    expected_threads: Option<u32>,
    _directory: tempfile::TempDir,
}

impl Artifact {
    fn new(format: Format) -> Self {
        let directory = tempfile::tempdir().expect("profile output directory");
        Self {
            path: directory.path().join("profile"),
            format,
            expected_threads: None,
            _directory: directory,
        }
    }

    fn validate(&self, samples: u64) {
        assert!(samples > 0, "{:?}: collected no samples", self.format);
        assert!(
            self.path.metadata().expect("finalized profile").len() > 0,
            "{:?}: empty output",
            self.format
        );
        match self.format {
            Format::Binary | Format::BinaryRaw => {
                use chronon_formats::collectors::binary_format::ReplayRecordRef;

                let reader =
                    ProfileReader::open(&self.path).expect("read finalized binary profile");
                assert_eq!(u64::from(reader.sample_count()), samples);
                let mut cursor = reader.replay_records().expect("read binary records");
                let mut decoded = 0;
                while let Some(record) = cursor.next_record() {
                    let (frames, count) = match record.expect("decode binary record") {
                        ReplayRecordRef::Sample(sample) => (sample.frames, 1),
                        ReplayRecordRef::Repeat(run) => (run.frames, run.entries.len() as u64),
                    };
                    assert!(!frames.is_empty(), "binary record has no frames");
                    decoded += count;
                }
                assert_eq!(decoded, samples, "binary output lost samples");
            }
            Format::Gecko | Format::Speedscope => self.validate_json(samples),
            Format::Collapsed => {
                let text = std::fs::read_to_string(&self.path).expect("read collapsed output");
                let recorded: u64 = text
                    .lines()
                    .map(|line| {
                        let (stack, count) = line.rsplit_once(' ').expect("collapsed sample");
                        assert!(!stack.is_empty(), "collapsed sample has no frames");
                        count.parse::<u64>().expect("collapsed sample count")
                    })
                    .sum();
                assert_eq!(recorded, samples, "collapsed output lost samples");
            }
            Format::Chrometrace => self.validate_trace(samples),
            Format::Flamegraph => self.validate_flamegraph(samples),
            // The format's unit tests decode pprof; the benchmark only checks
            // its collector count and nonempty output, not serialized contents.
            Format::Pprof => {}
        }
    }

    fn validate_trace(&self, samples: u64) {
        use perfetto_protos::trace_packet::trace_packet::Data;
        use perfetto_protos::track_event::track_event::Type;

        let trace = chronon_test_support::read_chrometrace_trace(&self.path)
            .expect("read finalized Perfetto trace");
        let mut tracks = std::collections::BTreeMap::<u64, Vec<u64>>::new();
        let mut duration_ns = 0;
        for packet in &trace.packet {
            let Some(Data::TrackEvent(event)) = &packet.data else {
                continue;
            };
            let stack = tracks.entry(event.track_uuid()).or_default();
            let timestamp = packet.timestamp();
            match event.type_() {
                Type::TYPE_SLICE_BEGIN => stack.push(timestamp),
                Type::TYPE_SLICE_END => {
                    let start = stack.pop().expect("trace ended an unopened slice");
                    let duration = timestamp.checked_sub(start).expect("trace time regressed");
                    if stack.is_empty() {
                        duration_ns += duration;
                    }
                }
                _ => {}
            }
        }
        assert!(
            tracks.values().all(Vec::is_empty),
            "trace has unclosed slices"
        );
        // Every fixture record represents one interval. Count only outermost
        // slices so nested frames do not multiply the recorded sample time.
        assert_eq!(
            duration_ns,
            samples * INTERVAL_US * 1_000,
            "trace lost sample time"
        );
    }

    fn validate_flamegraph(&self, samples: u64) {
        let svg = std::fs::read_to_string(&self.path).expect("read flamegraph SVG");
        assert!(svg.contains("<svg ") && svg.trim_end().ends_with("</svg>"));
        // Inferno stores exact sample widths separately from pixel rounding.
        // The root spans all samples; no child can be wider than the root.
        let total = svg
            .split("fg:w=\"")
            .skip(1)
            .map(|attribute| {
                attribute
                    .split_once('"')
                    .expect("flamegraph sample width")
                    .0
                    .parse::<u64>()
                    .expect("numeric flamegraph sample width")
            })
            .max();
        assert_eq!(total, Some(samples), "flamegraph sample count differs");
        let stacks = stacks();
        let names: std::collections::BTreeSet<_> = stacks
            .iter()
            .flat_map(|stack| stack.iter().map(|frame| &frame.func_name))
            .collect();
        for name in names {
            assert!(
                svg.contains(&format!("{name} (")),
                "flamegraph lost fixture frame {name}"
            );
        }
    }

    fn validate_json(&self, samples: u64) {
        let json = chronon_test_support::read_json_file(self.path.to_str().unwrap())
            .expect("read finalized JSON profile");
        let gecko = matches!(self.format, Format::Gecko);
        let threads = json[if gecko { "threads" } else { "profiles" }]
            .as_array()
            .expect("profile threads");
        if let Some(expected) = self.expected_threads {
            assert_eq!(threads.len(), expected as usize, "output lost threads");
        }
        let recorded: u64 = threads
            .iter()
            .map(|thread| {
                let (stacks, weights) = if gecko {
                    (&thread["samples"]["stack"], &thread["samples"]["weight"])
                } else {
                    (&thread["samples"], &thread["weights"])
                };
                let stacks = stacks.as_array().expect("profile samples");
                assert!(stacks.iter().all(|stack| if gecko {
                    stack.is_u64()
                } else {
                    stack.as_array().is_some_and(|frames| !frames.is_empty())
                }));
                let records = match weights.as_array() {
                    Some(weights) => {
                        assert_eq!(weights.len(), stacks.len(), "sample weights length");
                        let weight: u64 = weights
                            .iter()
                            .map(|weight| weight.as_u64().expect("sample weight"))
                            .sum();
                        if gecko {
                            weight
                        } else {
                            assert_eq!(weight % INTERVAL_US, 0, "partial sample weight");
                            weight / INTERVAL_US
                        }
                    }
                    None => {
                        assert!(gecko, "Speedscope output has no sample weights");
                        stacks.len() as u64
                    }
                };
                if let Some(expected) = self.expected_threads {
                    assert_eq!(
                        records * u64::from(expected),
                        samples,
                        "thread lost samples"
                    );
                }
                records
            })
            .sum();
        assert_eq!(recorded, samples, "JSON output lost samples");
    }
}

/// Divan drops generated inputs after timing, including this finalization.
struct Output {
    collector: Option<Box<dyn Collector>>,
    artifact: Artifact,
}

impl Output {
    fn new(format: Format) -> Self {
        Self::for_python(format, SYNTHETIC_PYTHON_VERSION)
    }

    fn threaded(format: Format, threads: u32) -> Self {
        let mut output = Self::new(format);
        output.artifact.expected_threads = Some(threads);
        output
    }

    fn for_python(format: Format, version: (u32, u32, u32)) -> Self {
        let artifact = Artifact::new(format);
        Self {
            collector: Some(format.collector(&artifact.path, version)),
            artifact,
        }
    }

    fn filtered_binary(format: Format) -> Self {
        let artifact = Artifact::new(format);
        let collector = format
            .binary(&artifact.path, SYNTHETIC_PYTHON_VERSION)
            .with_filters(FrameFilters {
                importlib: true,
                ..Default::default()
            });
        Self {
            collector: Some(Box::new(collector)),
            artifact,
        }
    }

    fn sink(&mut self) -> &mut dyn Collector {
        self.collector.as_deref_mut().expect("unfinished output")
    }

    fn finish(&mut self) -> u64 {
        let collector = self.collector.take().expect("unfinished output");
        let samples = collector.sample_count();
        collector.finish().expect("finalize profile");
        samples
    }

    fn validate(mut self) {
        let samples = self.finish();
        self.artifact.validate(samples);
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        if std::thread::panicking() {
            return;
        }
        if self.collector.is_some() {
            self.finish();
        }
    }
}

/// Ingestion through the same dynamic Collector call as the sampling loop.
mod capture {
    use super::*;
    use crate::{
        complete_attempt, hybrid, python, CapturePass, Health, DEEP_STATIC, NATIVE_NESTED, NESTED,
        SHALLOW, THREADS,
    };

    macro_rules! capture_bench {
        ($name:ident, $constructor:ident, $workload:ident, $formats:expr, native = $native:literal) => {
            #[divan::bench(args = $formats, sample_size = 1, min_time = 0.2)]
            fn $name(bencher: Bencher, format: Format) {
                let label = format!("pipeline::capture::{}::{format:?}", stringify!($name));
                let mut fixture = $constructor(&label, &$workload);
                let pid = fixture.unwinder.pid();
                let python_version = fixture.unwinder.python_version();
                let mut warm_stacks = Vec::new();
                let warmed = (0..crate::SHAPE_CHECK_SAMPLES).any(|_| {
                    let warmup = complete_attempt(&label, &mut Health::default(), $native, || {
                        warm_stacks.clear();
                        let mut captured = CapturePass::default();
                        captured.error = fixture
                            .unwinder
                            .for_each_thread_sample(|sample| {
                                if captured.observe(&sample) {
                                    warm_stacks.push((
                                        sample.thread_id.as_u64(),
                                        sample.frames.clone(),
                                        sample.status,
                                    ));
                                }
                                Ok(())
                            })
                            .err();
                        captured.require_threads($workload.shape.threads);
                        captured
                    });
                    if warmup.is_useful($native) {
                        true
                    } else {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                        false
                    }
                });
                assert!(
                    warmed,
                    "{label}: collector warmup did not capture the expected frame kinds"
                );
                let create_output = || {
                    let mut output = Output::for_python(format, python_version);
                    for (thread_id, stack, status) in &warm_stacks {
                        output
                            .sink()
                            .collect(pid, *thread_id, START_US, stack, *status)
                            .expect("warm collector");
                    }
                    output
                };
                let mut capture_batch = |output: &mut Output, health: &mut Health| {
                    for pass in 1..=CAPTURE_PASSES {
                        let before = output.sink().sample_count();
                        let captured = complete_attempt(&label, health, $native, || {
                            let mut captured = CapturePass::default();
                            let result = fixture.unwinder.for_each_thread_sample(|sample| {
                                if captured.observe(&sample) {
                                    output
                                        .sink()
                                        .collect(
                                            pid,
                                            sample.thread_id.as_u64(),
                                            START_US + u64::from(pass) * INTERVAL_US,
                                            sample.frames,
                                            sample.status,
                                        )
                                        .expect("collect captured sample");
                                }
                                Ok(())
                            });
                            captured.error = result.err();
                            captured.require_threads($workload.shape.threads);
                            captured
                        });
                        if captured.is_useful($native) {
                            assert!(
                                output.sink().sample_count() > before,
                                "{label}: collector lost a completed capture"
                            );
                        }
                    }
                };
                let mut preflight = create_output();
                let mut preflight_health = Health::default();
                capture_batch(&mut preflight, &mut preflight_health);
                assert!(
                    preflight_health.ok > 0,
                    "{label}: preflight produced no useful captures"
                );
                preflight.validate();
                bencher
                    .counter(divan::counter::ItemsCount::new(CAPTURE_PASSES))
                    .with_inputs(create_output)
                    .bench_local_refs(|output| capture_batch(output, &mut fixture.health));
                fixture.health.assert_healthy(&label);
            }
        };
    }

    capture_bench!(shallow, python, SHALLOW, [Format::Binary], native = false);
    capture_bench!(nested, python, NESTED, FORMATS, native = false);
    capture_bench!(
        deep_static,
        python,
        DEEP_STATIC,
        [Format::Binary],
        native = false
    );
    capture_bench!(threads, python, THREADS, [Format::Binary], native = false);
    capture_bench!(
        native_parked,
        hybrid,
        NATIVE_NESTED,
        [Format::Binary],
        native = true
    );
}

fn stack_frames(stack: usize, filename: &Rc<str>) -> Vec<FrameInfo> {
    (0..32)
        .map(|depth| FrameInfo {
            file_name: filename.clone(),
            func_name: format!("function_{}", stack + depth).into(),
            location: LocationInfo {
                lineno: (stack + depth + 1) as i32,
                end_lineno: (stack + depth + 1) as i32,
                column: 0,
                end_column: 0,
            },
            opcode: None,
            entry_frame: Default::default(),
            basename_start: chronon_process::basename_start(filename) as u32,
        })
        .collect()
}

/// Stable, owned inputs make collector regressions independent of Python and
/// scheduler noise. Different stacks share filenames and most function names.
pub(super) fn stacks() -> Vec<FrameList> {
    let filename = Rc::<str>::from(STACK_FILENAME);
    (0..STACK_COUNT)
        .map(|stack| FrameList::owned(stack_frames(stack, &filename)))
        .collect()
}

/// Rebuild only the leaf while keeping the other 31 frames' metadata shared.
fn changing_leaf_stacks() -> Vec<FrameList> {
    let base = stack_frames(0, &Rc::from(STACK_FILENAME));
    (0..STACK_COUNT)
        .map(|leaf| {
            let mut frames = base.clone();
            frames[0].func_name = format!("leaf_{leaf}").into();
            frames[0].location.lineno = leaf as i32 + 1;
            frames[0].location.end_lineno = leaf as i32 + 1;
            FrameList::owned(frames)
        })
        .collect()
}

/// Importlib filtering repeatedly sees the same filename allocations in live
/// captures. Long application paths make uncached path scans visible.
fn filtered_stacks() -> Vec<FrameList> {
    let application: Rc<str> =
        "/srv/application/releases/2026/production/services/analytics/workloads/processor.py"
            .into();
    let importlib: Rc<str> = "<frozen importlib._bootstrap>".into();
    stacks()
        .into_iter()
        .map(|stack| {
            let mut frames = stack.into_vec();
            for (depth, frame) in frames.iter_mut().enumerate() {
                frame.file_name = if depth % 8 == 7 {
                    importlib.clone()
                } else {
                    application.clone()
                };
                frame.basename_start = chronon_process::basename_start(&frame.file_name) as u32;
            }
            FrameList::owned(frames)
        })
        .collect()
}

fn collect_batch(collector: &mut dyn Collector, stacks: &[FrameList], count: u32, repeated: bool) {
    let first = collector.sample_count();
    for sample in 0..count {
        let index = if repeated {
            0
        } else {
            sample as usize % stacks.len()
        };
        collector
            .collect(
                1,
                1,
                START_US + (first + u64::from(sample)) * INTERVAL_US,
                black_box(&stacks[index]),
                ThreadStatus::ON_CPU,
            )
            .expect("collect synthetic stack");
    }
    assert_eq!(collector.sample_count(), first + u64::from(count));
}

/// Change each thread's stack between visits so consecutive samples cannot coalesce.
fn collect_thread_batch(
    collector: &mut dyn Collector,
    stacks: &[FrameList],
    count: u32,
    thread_count: u32,
) {
    for sample in 0..count {
        let thread = sample % thread_count;
        let tick = sample / thread_count;
        collector
            .collect(
                1,
                u64::from(thread) + 1,
                START_US + u64::from(tick) * INTERVAL_US,
                &stacks[(thread + tick) as usize % stacks.len()],
                ThreadStatus::ON_CPU,
            )
            .expect("collect thread spool sample");
    }
    assert_eq!(collector.sample_count(), u64::from(count));
}

fn measure_ingestion(
    bencher: Bencher,
    mut create_output: impl FnMut() -> Output,
    stacks: Vec<FrameList>,
    count: u32,
    repeated: bool,
) {
    let mut warmed_output = || {
        let mut output = create_output();
        collect_batch(output.sink(), &stacks, STACK_COUNT as u32, false);
        output
    };
    let mut preflight = warmed_output();
    collect_batch(preflight.sink(), &stacks, count, repeated);
    preflight.validate();
    bencher
        .counter(divan::counter::ItemsCount::new(count))
        .with_inputs(warmed_output)
        .bench_local_refs(|output| {
            collect_batch(output.sink(), &stacks, count, repeated);
        });
}

mod ingestion {
    use super::*;

    #[divan::bench(args = FORMATS, sample_size = 1)]
    fn repeated(bencher: Bencher, format: Format) {
        measure_ingestion(
            bencher,
            || Output::new(format),
            stacks(),
            COLLECTOR_SAMPLES,
            true,
        );
    }

    #[divan::bench(args = FORMATS, sample_size = 1)]
    fn changing(bencher: Bencher, format: Format) {
        measure_ingestion(
            bencher,
            || Output::new(format),
            stacks(),
            COLLECTOR_SAMPLES,
            false,
        );
    }

    #[divan::bench(args = [Format::Binary, Format::BinaryRaw, Format::Chrometrace], sample_size = 1)]
    fn changing_leaf(bencher: Bencher, format: Format) {
        measure_ingestion(
            bencher,
            || Output::new(format),
            changing_leaf_stacks(),
            COLLECTOR_SAMPLES,
            false,
        );
    }

    #[divan::bench(args = [Format::Binary, Format::BinaryRaw], sample_size = 1)]
    fn filtered_changing(bencher: Bencher, format: Format) {
        let stacks = filtered_stacks();
        let mut preflight = Output::filtered_binary(format);
        collect_batch(preflight.sink(), &stacks, STACK_COUNT as u32, false);
        preflight.finish();
        let reader = ProfileReader::open(&preflight.artifact.path).expect("read filtered profile");
        let mut samples = reader.samples().expect("read filtered samples");
        let mut checked = 0;
        while let Some(sample) = samples.next_sample() {
            assert_eq!(sample.expect("decode filtered sample").frames.len(), 28);
            checked += 1;
        }
        assert_eq!(checked, STACK_COUNT);

        measure_ingestion(
            bencher,
            || Output::filtered_binary(format),
            stacks,
            COLLECTOR_SAMPLES,
            false,
        );
    }

    #[divan::bench(args = FORMATS, sample_size = 1)]
    fn first_seen(bencher: Bencher, format: Format) {
        let stacks = stacks();
        let mut preflight = Output::new(format);
        collect_batch(preflight.sink(), &stacks, STACK_COUNT as u32, false);
        preflight.validate();
        bencher
            .counter(divan::counter::ItemsCount::new(STACK_COUNT))
            .with_inputs(|| Output::new(format))
            .bench_local_refs(|output| {
                collect_batch(output.sink(), &stacks, STACK_COUNT as u32, false);
            });
    }

    // Beyond the 64 cached writers, each changed run must open and append its
    // thread's spool. Fresh outputs keep every batch bounded at 4,096 records.
    #[divan::bench(args = [Format::Gecko, Format::Speedscope], sample_size = 1)]
    fn threads_128_samples_4096(bencher: Bencher, format: Format) {
        let stacks = stacks();
        let mut preflight = Output::threaded(format, 128);
        collect_thread_batch(preflight.sink(), &stacks, FINISH_SAMPLES, 128);
        preflight.validate();
        bencher
            .counter(divan::counter::ItemsCount::new(FINISH_SAMPLES))
            .with_inputs(|| Output::threaded(format, 128))
            .bench_local_refs(|output| {
                collect_thread_batch(output.sink(), &stacks, FINISH_SAMPLES, 128);
            });
    }
}

/// Include complete binary block writes while retaining bounded collector state.
mod streaming {
    use super::*;

    #[divan::bench(args = [Format::Binary, Format::BinaryRaw], sample_size = 1)]
    fn repeated_131072(bencher: Bencher, format: Format) {
        measure_ingestion(
            bencher,
            || Output::new(format),
            stacks(),
            STREAMING_SAMPLES,
            true,
        );
    }

    #[divan::bench(args = [Format::Binary, Format::BinaryRaw], sample_size = 1)]
    fn changing_131072(bencher: Bencher, format: Format) {
        measure_ingestion(
            bencher,
            || Output::new(format),
            stacks(),
            STREAMING_SAMPLES,
            false,
        );
    }
}

struct ReplayOutput {
    replay: Option<PreparedReplay>,
    ids: Vec<PreparedStackId>,
    artifact: Artifact,
}

impl ReplayOutput {
    fn new(format: Format, stacks: &[FrameList]) -> Self {
        let artifact = Artifact::new(format);
        let mut replay = format.replay(&artifact.path);
        let ids = stacks
            .iter()
            .map(|stack| {
                replay
                    .prepare_stack(stack)
                    .expect("prepare stack")
                    .expect("nonempty stack")
            })
            .collect();
        let mut output = Self {
            replay: Some(replay),
            ids,
            artifact,
        };
        output.collect(STACK_COUNT as u32, false);
        output
    }

    fn collect(&mut self, count: u32, repeated: bool) {
        let replay = self.replay.as_mut().unwrap();
        let before = replay.sample_count();
        for sample in 0..count {
            let index = if repeated {
                0
            } else {
                sample as usize % self.ids.len()
            };
            let metadata = replay
                .prepare_sample(
                    1,
                    1,
                    START_US + (before + u64::from(sample)) * INTERVAL_US,
                    ThreadStatus::ON_CPU,
                )
                .expect("prepare sample")
                .expect("accepted sample");
            replay
                .collect_sample(black_box(self.ids[index]), metadata)
                .expect("replay sample");
        }
        // Include draining the final pending batch, which is required before
        // this replay has accepted all the samples the counter reports.
        replay.flush().expect("flush replay batch");
        assert_eq!(replay.sample_count(), before + u64::from(count));
    }

    fn finish(&mut self) -> u64 {
        let mut replay = self.replay.take().expect("unfinished replay output");
        replay.flush().expect("flush replay output");
        let samples = replay.sample_count();
        replay.finish().expect("finalize replay output");
        samples
    }

    fn validate(mut self) {
        let samples = self.finish();
        self.artifact.validate(samples);
    }
}

impl Drop for ReplayOutput {
    fn drop(&mut self) {
        if !std::thread::panicking() && self.replay.is_some() {
            self.finish();
        }
    }
}

mod replay {
    use super::*;

    fn run(bencher: Bencher, format: Format, repeated: bool, count: u32) {
        let stacks = stacks();
        let mut preflight = ReplayOutput::new(format, &stacks);
        preflight.collect(count, repeated);
        preflight.validate();
        bencher
            .counter(divan::counter::ItemsCount::new(count))
            .with_inputs(|| ReplayOutput::new(format, &stacks))
            .bench_local_refs(|output| output.collect(count, repeated));
    }

    #[divan::bench(args = FORMATS, sample_size = 1)]
    fn repeated(bencher: Bencher, format: Format) {
        run(bencher, format, true, COLLECTOR_SAMPLES);
    }

    #[divan::bench(args = FORMATS, sample_size = 1)]
    fn changing(bencher: Bencher, format: Format) {
        run(bencher, format, false, COLLECTOR_SAMPLES);
    }

    #[divan::bench(args = FORMATS, sample_size = 1)]
    fn repeated_8192(bencher: Bencher, format: Format) {
        run(bencher, format, true, REPLAY_BATCH_SAMPLES);
    }
}

mod finish {
    use super::*;

    #[divan::bench(
        args = [Format::Binary, Format::BinaryRaw, Format::Gecko, Format::Speedscope,
                Format::Chrometrace, Format::Collapsed, Format::Pprof, Format::Flamegraph],
        sample_size = 1,
        min_time = 0.05,
    )]
    fn samples_4096(bencher: Bencher, format: Format) {
        let stacks = stacks();
        let create_output = || {
            let mut output = Output::new(format);
            collect_batch(output.sink(), &stacks, FINISH_SAMPLES, false);
            output
        };
        create_output().validate();
        bencher
            .counter(divan::counter::ItemsCount::new(FINISH_SAMPLES))
            .with_inputs(create_output)
            .bench_local_refs(Output::finish);
    }

    fn thread_spools(bencher: Bencher, format: Format, thread_count: u32) {
        let stacks = stacks();
        let create_output = || {
            let mut output = Output::threaded(format, thread_count);
            collect_thread_batch(output.sink(), &stacks, FINISH_SAMPLES, thread_count);
            output
        };
        create_output().validate();
        bencher
            .counter(divan::counter::ItemsCount::new(FINISH_SAMPLES))
            .with_inputs(create_output)
            .bench_local_refs(Output::finish);
    }

    #[divan::bench(args = [Format::Gecko, Format::Speedscope], sample_size = 1, min_time = 0.05)]
    fn threads_64_samples_4096(bencher: Bencher, format: Format) {
        thread_spools(bencher, format, 64);
    }

    #[divan::bench(args = [Format::Gecko, Format::Speedscope], sample_size = 1, min_time = 0.05)]
    fn threads_128_samples_4096(bencher: Bencher, format: Format) {
        thread_spools(bencher, format, 128);
    }
}

mod decode {
    use super::*;
    use chronon_formats::collectors::binary_format::ReplayRecordRef;

    fn open_and_read(path: &Path, validate: bool) -> u32 {
        let reader = ProfileReader::open(path).expect("open binary profile");
        let mut cursor = reader.replay_records().expect("binary replay cursor");
        let mut count = 0;
        while let Some(record) = cursor.next_record() {
            let record = record.expect("decode binary replay record");
            let (frames, samples) = match record {
                ReplayRecordRef::Sample(sample) => (sample.frames, 1),
                ReplayRecordRef::Repeat(run) => (run.frames, run.entries.len() as u32),
            };
            if validate {
                assert_eq!(frames.len(), 32);
                assert!(samples > 0);
                for &frame in frames {
                    let resolved = reader.resolve(frame).expect("resolve decoded frame");
                    assert!(resolved.func_name.starts_with("function_"));
                }
            }
            black_box(record);
            count += samples;
        }
        count
    }

    /// Includes header/table loading and all sample blocks. The preflight read
    /// warms the OS file cache; this is not a storage-device throughput test.
    fn run(bencher: Bencher, format: Format, repeated: bool, count: u32) {
        let mut output = Output::new(format);
        collect_batch(output.sink(), &stacks(), count, repeated);
        output.finish();
        assert_eq!(open_and_read(&output.artifact.path, true), count);
        bencher
            .counter(divan::counter::ItemsCount::new(count))
            .bench_local(|| {
                assert_eq!(
                    open_and_read(black_box(&output.artifact.path), false),
                    count
                );
            });
    }

    #[divan::bench(args = [Format::Binary, Format::BinaryRaw], sample_size = 1)]
    fn open_and_read_changing_4096(bencher: Bencher, format: Format) {
        run(bencher, format, false, FINISH_SAMPLES);
    }

    #[divan::bench(args = [Format::Binary, Format::BinaryRaw], sample_size = 1)]
    fn open_and_read_repeated_4096(bencher: Bencher, format: Format) {
        run(bencher, format, true, FINISH_SAMPLES);
    }

    #[divan::bench(args = [Format::Binary, Format::BinaryRaw], sample_size = 1)]
    fn open_and_read_changing_131072(bencher: Bencher, format: Format) {
        run(bencher, format, false, STREAMING_SAMPLES);
    }

    #[divan::bench(args = [Format::Binary, Format::BinaryRaw], sample_size = 1)]
    fn open_and_read_repeated_131072(bencher: Bencher, format: Format) {
        run(bencher, format, true, STREAMING_SAMPLES);
    }
}
