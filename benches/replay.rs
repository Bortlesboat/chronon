//! Complete file replay through the production driver, without process startup.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};

use chronon::capture::collector::{CollectorOptions, OutputFormat};
use chronon::capture::replay::{
    build_merged_replay, discover_merge_sources, MergeReplayOptions, MergeReplayProgress,
    MergeSourceInput, SingleReplay,
};
use chronon::ThreadStatus;
use chronon_formats::collectors::{BinaryCollector, Collector};
use divan::{counter::ItemsCount, Bencher};

const RECORDS: u64 = 16_384;
const INTERVAL_US: u64 = 1_000;

#[derive(Clone, Copy, Debug)]
enum Format {
    Gecko,
    Speedscope,
    Collapsed,
}

impl Format {
    fn output_format(self) -> OutputFormat {
        match self {
            Self::Gecko => OutputFormat::Gecko,
            Self::Speedscope => OutputFormat::Speedscope,
            Self::Collapsed => OutputFormat::Stackcollapse,
        }
    }
}

struct NoProgress;

impl MergeReplayProgress for NoProgress {
    fn begin(&mut self, _: u64) {}
    fn advance(&mut self, _: u64) {}
}

fn replay(paths: &[PathBuf], output: &Path, format: Format) {
    let output = output.to_str().expect("UTF-8 output path");
    let format = format.output_format();
    let replay = if paths.len() == 1 {
        let input = SingleReplay::open(paths[0].to_str().expect("UTF-8 input path"))
            .expect("open replay input");
        let prepared = input
            .prepare(
                format,
                output,
                false,
                &CollectorOptions::default(),
                &mut |_| {},
            )
            .expect("prepare replay");
        input.replay(prepared, &mut |_| {}).expect("replay samples")
    } else {
        let mut sources =
            discover_merge_sources(MergeSourceInput::Paths(paths), format, false, &mut |_| {})
                .expect("open merge inputs");
        build_merged_replay(
            &mut sources,
            format,
            output,
            &MergeReplayOptions::default(),
            &mut NoProgress,
        )
        .expect("merge samples")
    };
    replay.finish().expect("finish replay output");
}

fn corpus(directory: &Path, processes: u64, repeated: bool) -> Vec<PathBuf> {
    let stacks = super::pipeline::stacks();
    (101..101 + processes)
        .map(|pid| {
            let path = directory.join(format!("{pid}.bin"));
            let mut collector = BinaryCollector::new(
                &path,
                (3, 14, 0),
                1_000_000,
                NonZeroU64::new(INTERVAL_US),
                true,
            )
            .expect("corpus collector");
            collector
                .set_thread_name(pid as i32, 1, &format!("fixture-{pid}"))
                .expect("name corpus thread");
            for sample in 0..RECORDS {
                collector
                    .collect(
                        pid as i32,
                        1,
                        1_000_000 + sample * INTERVAL_US,
                        &stacks[if repeated {
                            0
                        } else {
                            sample as usize % stacks.len()
                        }],
                        ThreadStatus::ON_CPU,
                    )
                    .expect("write corpus sample");
            }
            Box::new(collector).finish().expect("finish corpus");
            path
        })
        .collect()
}

fn run(bencher: Bencher, format: Format, processes: u64, repeated: bool) {
    let directory = tempfile::tempdir().expect("replay corpus directory");
    let paths = corpus(directory.path(), processes, repeated);
    let preflight = directory.path().join("preflight");
    replay(&paths, &preflight, format);
    validate(&preflight, format, processes, repeated);

    // The preflight warms the OS file cache. Each iteration still opens fresh
    // readers and collectors, prepares frames, decodes every record, and finishes.
    bencher
        .counter(ItemsCount::new(RECORDS * processes))
        .with_inputs(|| {
            let directory = tempfile::tempdir().expect("replay output directory");
            let path = directory.path().join("profile");
            (directory, path)
        })
        .bench_local_refs(|(_, path)| replay(&paths, path, format));
}

#[divan::bench(args = [Format::Gecko, Format::Speedscope, Format::Collapsed], sample_size = 1)]
fn one_process(bencher: Bencher, format: Format) {
    run(bencher, format, 1, false);
}

#[divan::bench(args = [Format::Gecko, Format::Speedscope, Format::Collapsed], sample_size = 1)]
fn one_process_repeated(bencher: Bencher, format: Format) {
    run(bencher, format, 1, true);
}

#[divan::bench(args = [Format::Gecko, Format::Speedscope], sample_size = 1)]
fn two_processes(bencher: Bencher, format: Format) {
    run(bencher, format, 2, false);
}

fn validate(path: &Path, format: Format, processes: u64, repeated: bool) {
    let text = std::fs::read_to_string(path).expect("replay output");
    if matches!(format, Format::Collapsed) {
        validate_stacks(
            text.lines().map(|line| {
                let (stack, count) = line.rsplit_once(' ').expect("collapsed count");
                let names = stack
                    .split(';')
                    .rev()
                    .map(|frame| {
                        frame
                            .split_once(" (")
                            .expect("collapsed frame")
                            .0
                            .to_owned()
                    })
                    .collect();
                (names, count.parse().expect("sample count"))
            }),
            processes,
            repeated,
        );
        return;
    }

    let json: serde_json::Value = serde_json::from_str(&text).expect("replay JSON");
    let mut names = BTreeSet::new();
    match format {
        Format::Gecko => {
            let threads = json["threads"].as_array().expect("Gecko threads");
            assert_eq!(threads.len() as u64, processes);
            let mut pids = BTreeSet::new();
            for thread in threads {
                pids.insert(thread["pid"].as_str().expect("Gecko PID"));
                names.insert(
                    thread["name"]
                        .as_str()
                        .expect("Gecko thread name")
                        .to_owned(),
                );
                assert_eq!(thread["tid"].as_u64(), Some(1));
                let samples = &thread["samples"];
                let stacks = samples["stack"].as_array().expect("Gecko samples");
                let weights = samples["weight"].as_array();
                if let Some(weights) = weights {
                    assert_eq!(weights.len(), stacks.len());
                }
                let mut counts = BTreeMap::<usize, u64>::new();
                for (index, stack) in stacks.iter().enumerate() {
                    let weight = weights
                        .map_or(1, |weights| weights[index].as_u64().expect("sample weight"));
                    *counts
                        .entry(stack.as_u64().expect("sample stack") as usize)
                        .or_default() += weight;
                }
                validate_stacks(
                    counts.into_iter().map(|(mut stack, count)| {
                        let mut names = Vec::new();
                        loop {
                            assert!(names.len() < 32, "replay stack is too deep or cyclic");
                            let frame = thread["stackTable"]["frame"][stack]
                                .as_u64()
                                .expect("stack frame")
                                as usize;
                            let function = thread["frameTable"]["func"][frame]
                                .as_u64()
                                .expect("frame function")
                                as usize;
                            let name = thread["funcTable"]["name"][function]
                                .as_u64()
                                .expect("function name")
                                as usize;
                            names.push(
                                json["shared"]["stringArray"][name]
                                    .as_str()
                                    .expect("frame name")
                                    .to_owned(),
                            );
                            let prefix = &thread["stackTable"]["prefix"][stack];
                            if prefix.is_null() {
                                break;
                            }
                            stack = prefix.as_u64().expect("stack prefix") as usize;
                        }
                        (names, count)
                    }),
                    1,
                    repeated,
                );
            }
            assert_eq!(
                pids.len() as u64,
                processes,
                "replay merged distinct processes"
            );
        }
        Format::Speedscope => {
            let profiles = json["profiles"].as_array().expect("Speedscope profiles");
            assert_eq!(profiles.len() as u64, processes);
            for profile in profiles {
                let name = profile["name"].as_str().expect("profile name");
                assert!(
                    name.contains(" / Thread-1 ("),
                    "replay changed the thread ID"
                );
                names.insert(
                    name.rsplit_once(" (")
                        .expect("fixture thread name")
                        .1
                        .strip_suffix(')')
                        .expect("thread name suffix")
                        .to_owned(),
                );
                let samples = profile["samples"].as_array().expect("Speedscope samples");
                let weights = profile["weights"].as_array().expect("Speedscope weights");
                assert_eq!(samples.len(), weights.len());
                let mut counts = BTreeMap::<Vec<usize>, u64>::new();
                for (sample, weight) in samples.iter().zip(weights) {
                    let stack = sample
                        .as_array()
                        .expect("sample stack")
                        .iter()
                        .map(|frame| frame.as_u64().expect("frame index") as usize)
                        .collect();
                    *counts.entry(stack).or_default() += weight.as_u64().expect("sample weight");
                }
                validate_stacks(
                    counts.into_iter().map(|(stack, weight)| {
                        let names = stack
                            .into_iter()
                            .rev()
                            .map(|frame| {
                                json["shared"]["frames"][frame]["name"]
                                    .as_str()
                                    .expect("frame name")
                                    .to_owned()
                            })
                            .collect();
                        (names, weight)
                    }),
                    INTERVAL_US,
                    repeated,
                );
            }
        }
        Format::Collapsed => unreachable!(),
    }
    let expected: BTreeSet<_> = (101..101 + processes)
        .map(|pid| format!("fixture-{pid}"))
        .collect();
    assert_eq!(names, expected, "replay lost a fixture identity");
}

fn validate_stacks(
    stacks: impl IntoIterator<Item = (Vec<String>, u64)>,
    weight_per_record: u64,
    repeated: bool,
) {
    let fixture = super::pipeline::stacks();
    let count = if repeated { 1 } else { fixture.len() };
    let expected: BTreeMap<_, _> = fixture
        .iter()
        .take(count)
        .map(|stack| {
            let names: Vec<_> = stack
                .iter_all()
                .map(|frame| frame.func_name().to_owned())
                .collect();
            (names, RECORDS / count as u64 * weight_per_record)
        })
        .collect();
    let mut actual = BTreeMap::<_, u64>::new();
    for (stack, weight) in stacks {
        *actual.entry(stack).or_default() += weight;
    }
    assert_eq!(actual, expected, "replay changed stacks or sample weights");
}
