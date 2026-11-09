use std::num::{NonZeroU64, NonZeroUsize};
use std::path::Path;

use chronon_formats::collectors::binary_format::ProfileReader;
use chronon_formats::collectors::{
    BinaryCollector, CaptureMetadata, PreparedReplay, ProcessCaptureInfo,
};
use chronon_unwind::ThreadStatus;
use tempfile::TempDir;

use super::super::discovery::{discover_merge_sources, MergeSourceInput};
use super::super::single::{
    finish_replay_output, replay_with_collector_hidden,
    tests::{write_binary_spool, write_binary_spool_with_metadata},
};
use super::{
    merge_capture_metadata, merge_replay_core, replay_merged_sources, replay_output_diagnostic,
    run_merge_from_bundle, summarize_merged_sources, MergeBundleOutcome, MergeIdentityNamespaces,
    MergeSource,
};
use crate::profiler::replay::{validate_replay_output_path, MergeReplayOptions};
use crate::profiler::replay::{FrameTableBuilder, IdentityGroup};

#[test]
fn merged_summary_rejects_empty_sources() {
    assert!(summarize_merged_sources(&[], OutputFormat::Gecko).is_err());
}

#[test]
fn replay_rejects_an_aliased_input() {
    let temp_dir = TempDir::new().expect("tempdir");
    let input = temp_dir.path().join("profile.bin");
    let alias = temp_dir.path().join("alias.bin");
    std::fs::write(&input, b"profile contents").expect("write input");
    std::fs::hard_link(&input, &alias).expect("create hard link");

    let error = validate_replay_output_path(&alias, std::iter::once(input.as_path()))
        .map_err(|error| replay_output_diagnostic(&error))
        .expect_err("replay must not overwrite an aliased input");
    assert_eq!(error.to_string(), "Chronon won't overwrite a replay input.");
}

#[cfg(unix)]
#[test]
fn replay_preserves_output_identity_errors() {
    use std::os::unix::fs::symlink;

    let temp_dir = TempDir::new().expect("tempdir");
    let output = temp_dir.path().join("loop");
    symlink(&output, &output).expect("create symlink loop");
    let expected_error = output.metadata().expect_err("symlink loop must fail");

    let error = validate_replay_output_path(&output, std::iter::empty())
        .map_err(|error| replay_output_diagnostic(&error))
        .expect_err("identity errors must not be treated as absent paths");
    assert_eq!(error.to_string(), "Chronon couldn't inspect a replay path.");
    let expected_cause = format!("{}: {expected_error}", output.display());
    assert!(miette::Diagnostic::related(&error)
        .expect("identity error must be retained as a related diagnostic")
        .any(|related| related.to_string() == expected_cause));
}
use crate::cli::{OutputFormat, PythonVersion};
use crate::profiler::bundle as merge_bundle;

/// Replay into a binary collector whose samples can be read back.
fn binary_replay(path: &Path) -> PreparedReplay {
    PreparedReplay::from(
        BinaryCollector::new(path, (3, 14, 0), 0, NonZeroU64::new(1_000), false)
            .expect("binary collector"),
    )
}

fn merge_source_from_spool(
    path: &Path,
    pid_fallback: i32,
    process_name: Option<&str>,
) -> MergeSource {
    let reader = ProfileReader::open(path).expect("open spool");
    let frame_table = FrameTableBuilder::default()
        .build(&reader)
        .expect("build frame table");
    let sample_count = reader.sample_count();
    let start_timestamp = reader.start_timestamp();
    let sample_interval = reader.sample_interval();
    let python_version = reader.python_version().into();
    let capture_metadata = reader.capture_metadata().cloned();
    let cursor = reader.replay_records().expect("open replay stream");
    drop(reader);
    MergeSource {
        path: path.to_path_buf(),
        sample_count,
        start_timestamp,
        sample_interval,
        python_version,
        frame_table,
        cursor,
        identity_group: IdentityGroup(0),
        process_name: process_name.map(ToOwned::to_owned),
        pid_fallback,
        opcode_labels: None,
        capture_metadata,
    }
}

fn create_merge_bundle() -> (TempDir, std::path::PathBuf) {
    let temp_dir = TempDir::new().expect("tempdir");
    let bundle_dir = temp_dir.path().join("merged.gecko.json.chronon.d");
    std::fs::create_dir_all(&bundle_dir).expect("create bundle");
    (temp_dir, bundle_dir)
}

fn write_bundle_process(
    bundle_dir: &Path,
    pid: i32,
    display_name: &str,
    samples: &[(u64, ThreadStatus, &str)],
) {
    let owned_samples: Vec<_> = samples
        .iter()
        .map(|&(timestamp_us, status, func_name)| {
            (pid, pid as u64, timestamp_us, status, func_name)
        })
        .collect();
    write_bundle_spool(bundle_dir, pid, display_name, &owned_samples);
}

fn write_bundle_spool(
    bundle_dir: &Path,
    pid: i32,
    display_name: &str,
    samples: &[(i32, u64, u64, ThreadStatus, &str)],
) {
    let spool_path = merge_bundle::spool_path_for_process(bundle_dir, pid);
    write_binary_spool(&spool_path, samples).expect("write spool");
    merge_bundle::write_process_metadata(
        &spool_path,
        &merge_bundle::ProcessMetadata {
            pid,
            display_name: Some(display_name.to_string()),
        },
    )
    .expect("write process metadata");
}

fn finalize_bundle(bundle_dir: &Path) -> merge_bundle::MergeBundle {
    let manifest =
        merge_bundle::build_manifest_from_bundle(bundle_dir, None).expect("build manifest");
    merge_bundle::write_manifest(bundle_dir, &manifest).expect("write manifest");
    merge_bundle::MergeBundle {
        dir: bundle_dir.to_path_buf(),
        manifest,
    }
}

#[test]
fn merged_replay_concatenates_sources_preserving_per_thread_order() {
    let temp_dir = TempDir::new().expect("tempdir");
    let spool_a = temp_dir.path().join("a.bin");
    let spool_b = temp_dir.path().join("b.bin");
    write_binary_spool(
        &spool_a,
        &[
            (101, 101, 1_001_000, ThreadStatus::HAS_GIL, "parent"),
            (101, 101, 1_001_100, ThreadStatus::HAS_GIL, "parent"),
            (101, 101, 1_003_000, ThreadStatus::HAS_GIL, "parent"),
        ],
    )
    .expect("write spool a");
    write_binary_spool(
        &spool_b,
        &[(202, 202, 1_002_000, ThreadStatus::ON_CPU, "child")],
    )
    .expect("write spool b");

    let mut sources = vec![
        merge_source_from_spool(&spool_a, 101, Some("parent")),
        merge_source_from_spool(&spool_b, 202, Some("child")),
    ];
    let output = temp_dir.path().join("merged.bin");

    let mut namespaces = MergeIdentityNamespaces::new(&sources);
    replay_merged_sources(
        &mut sources,
        binary_replay(&output),
        &MergeReplayOptions::default(),
        4,
        &mut namespaces,
    )
    .expect("merged replay")
    .finish()
    .expect("finish merged replay");

    assert_eq!(
        binary_output_samples(&output),
        vec![
            (101, 101, 1_001_000),
            (101, 101, 1_001_100),
            (101, 101, 1_003_000),
            (202, 202, 1_002_000),
        ]
    );
}

#[test]
fn single_and_merged_replay_share_record_ingestion() {
    let temp_dir = TempDir::new().expect("tempdir");
    let spool = temp_dir.path().join("shared.bin");
    write_binary_spool(
        &spool,
        &[
            (101, 101, 1_001_000, ThreadStatus::HAS_GIL, "shared"),
            (101, 101, 1_002_000, ThreadStatus::empty(), "shared"),
            (101, 101, 1_003_000, ThreadStatus::ON_CPU, "shared"),
        ],
    )
    .expect("write spool");

    let reader = ProfileReader::open(&spool).expect("open spool");
    let frame_table = FrameTableBuilder::default()
        .build(&reader)
        .expect("build frame table");
    let single_output = temp_dir.path().join("single.bin");
    replay_with_collector_hidden(&reader, &frame_table, binary_replay(&single_output))
        .expect("single replay")
        .finish()
        .expect("finish single replay");

    let mut sources = vec![merge_source_from_spool(&spool, 101, None)];
    let merged_output = temp_dir.path().join("merged.bin");
    let mut namespaces = MergeIdentityNamespaces::new(&sources);
    replay_merged_sources(
        &mut sources,
        binary_replay(&merged_output),
        &MergeReplayOptions::default(),
        3,
        &mut namespaces,
    )
    .expect("merged replay")
    .finish()
    .expect("finish merged replay");

    let single = binary_output_samples(&single_output);
    assert_eq!(
        single,
        vec![
            (101, 101, 1_001_000),
            (101, 101, 1_002_000),
            (101, 101, 1_003_000),
        ]
    );
    assert_eq!(single, binary_output_samples(&merged_output));
}

#[test]
fn merged_replay_downsamples_per_process_with_stride() {
    let temp_dir = TempDir::new().expect("tempdir");
    let spool_a = temp_dir.path().join("a.bin");
    let spool_b = temp_dir.path().join("b.bin");
    write_binary_spool(
        &spool_a,
        &[
            (101, 101, 1_001_000, ThreadStatus::HAS_GIL, "parent"),
            (101, 101, 1_001_500, ThreadStatus::HAS_GIL, "parent"),
            (101, 101, 1_002_000, ThreadStatus::HAS_GIL, "parent"),
            (101, 101, 1_002_500, ThreadStatus::HAS_GIL, "parent"),
        ],
    )
    .expect("write spool a");
    write_binary_spool(
        &spool_b,
        &[
            (202, 202, 1_001_100, ThreadStatus::ON_CPU, "child"),
            (202, 202, 1_001_600, ThreadStatus::ON_CPU, "child"),
            (202, 202, 1_002_100, ThreadStatus::ON_CPU, "child"),
        ],
    )
    .expect("write spool b");

    let mut sources = vec![
        merge_source_from_spool(&spool_a, 101, Some("parent")),
        merge_source_from_spool(&spool_b, 202, Some("child")),
    ];
    let output = temp_dir.path().join("merged.bin");

    let mut namespaces = MergeIdentityNamespaces::new(&sources);
    replay_merged_sources(
        &mut sources,
        binary_replay(&output),
        &MergeReplayOptions {
            downsample_stride: NonZeroUsize::new(2),
            ..Default::default()
        },
        7,
        &mut namespaces,
    )
    .expect("merged replay")
    .finish()
    .expect("finish merged replay");

    let collected: Vec<_> = binary_output_samples(&output)
        .into_iter()
        .map(|(pid, _, timestamp)| (pid, timestamp))
        .collect();
    assert_eq!(
        collected,
        vec![
            (101, 1_001_000),
            (101, 1_002_000),
            (202, 1_001_100),
            (202, 1_002_100),
        ]
    );
}

#[test]
fn merged_gecko_threads_include_process_identity() {
    let (_temp_dir, bundle_dir) = create_merge_bundle();
    write_bundle_process(
        &bundle_dir,
        101,
        "parent",
        &[(1_000, ThreadStatus::HAS_GIL, "parent")],
    );
    write_bundle_process(
        &bundle_dir,
        202,
        "child",
        &[(1_500, ThreadStatus::ON_CPU, "child")],
    );
    let bundle = finalize_bundle(&bundle_dir);

    let output_path = bundle_dir
        .parent()
        .expect("bundle parent")
        .join("merged.gecko.json");
    assert_eq!(
        run_merge_from_bundle(
            &bundle,
            OutputFormat::Gecko,
            &output_path.to_string_lossy(),
            false,
            &MergeReplayOptions::default(),
        ),
        MergeBundleOutcome::Written
    );

    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&output_path).expect("read output"))
            .expect("parse output");
    let threads = json["threads"].as_array().expect("threads");
    let mut identities = threads
        .iter()
        .map(|thread| {
            (
                thread["pid"].as_str().expect("pid").to_string(),
                thread["processName"]
                    .as_str()
                    .expect("process name")
                    .to_string(),
                thread["isMainThread"].as_bool().expect("main thread"),
            )
        })
        .collect::<Vec<_>>();
    identities.sort();
    assert_eq!(
        identities,
        [
            ("101".to_string(), "parent (101)".to_string(), true),
            ("202".to_string(), "child (202)".to_string(), true),
        ]
    );
}

#[test]
fn in_memory_bundle_skips_merge_when_every_spool_is_empty() {
    let (_temp_dir, bundle_dir) = create_merge_bundle();
    write_bundle_process(&bundle_dir, 101, "parent", &[]);
    let bundle = finalize_bundle(&bundle_dir);
    let output_path = bundle_dir
        .parent()
        .expect("bundle parent")
        .join("merged.gecko.json");

    assert_eq!(
        run_merge_from_bundle(
            &bundle,
            OutputFormat::Gecko,
            &output_path.to_string_lossy(),
            false,
            &MergeReplayOptions::default(),
        ),
        MergeBundleOutcome::Empty
    );
    assert!(!output_path.exists());
}

fn binary_output_samples(path: &Path) -> Vec<(u32, u64, u64)> {
    let reader = ProfileReader::open(path).expect("open merged binary");
    let mut cursor = reader.samples().expect("open sample stream");
    let mut samples = Vec::new();
    while let Some(sample) = cursor.next_sample() {
        let sample = sample.expect("read sample");
        samples.push((
            sample.process_id.as_u32(),
            sample.thread_id.as_u64(),
            sample.timestamp_us,
        ));
    }
    samples
}

#[test]
fn merged_binary_output_roundtrips_all_processes() {
    let (_temp_dir, bundle_dir) = create_merge_bundle();
    write_bundle_process(
        &bundle_dir,
        101,
        "parent",
        &[
            (1_000, ThreadStatus::HAS_GIL, "parent"),
            (2_000, ThreadStatus::HAS_GIL, "parent"),
        ],
    );
    write_bundle_process(
        &bundle_dir,
        202,
        "child",
        &[(1_500, ThreadStatus::ON_CPU, "child")],
    );
    let bundle = finalize_bundle(&bundle_dir);

    let output_path = bundle_dir
        .parent()
        .expect("bundle parent")
        .join("merged.bin");
    assert_eq!(
        run_merge_from_bundle(
            &bundle,
            OutputFormat::Binary,
            &output_path.to_string_lossy(),
            false,
            &MergeReplayOptions::default(),
        ),
        MergeBundleOutcome::Written
    );

    let reader = ProfileReader::open(&output_path).expect("open merged binary");
    assert_eq!(reader.sample_count(), 3);
    let identities: Vec<_> = binary_output_samples(&output_path)
        .into_iter()
        .map(|(pid, thread_id, _)| (pid, thread_id))
        .collect();
    assert_eq!(identities, vec![(101, 101), (101, 101), (202, 202)]);
}

#[test]
fn merged_binary_downsample_scales_header_interval() {
    let (_temp_dir, bundle_dir) = create_merge_bundle();
    write_bundle_process(
        &bundle_dir,
        101,
        "parent",
        &[
            (1_001_000, ThreadStatus::HAS_GIL, "parent"),
            (1_002_000, ThreadStatus::HAS_GIL, "parent"),
            (1_003_000, ThreadStatus::HAS_GIL, "parent"),
        ],
    );
    let bundle = finalize_bundle(&bundle_dir);

    let output_path = bundle_dir
        .parent()
        .expect("bundle parent")
        .join("downsampled.bin");
    assert_eq!(
        run_merge_from_bundle(
            &bundle,
            OutputFormat::Binary,
            &output_path.to_string_lossy(),
            false,
            &MergeReplayOptions {
                downsample_stride: NonZeroUsize::new(2),
                ..MergeReplayOptions::default()
            },
        ),
        MergeBundleOutcome::Written
    );

    let reader = ProfileReader::open(output_path).expect("open downsampled binary");
    assert_eq!(reader.sample_interval().map(NonZeroU64::get), Some(2_000));
}

#[test]
fn merged_binary_preserves_per_thread_timestamps_when_sources_interleave() {
    let (_temp_dir, bundle_dir) = create_merge_bundle();
    write_bundle_spool(
        &bundle_dir,
        101,
        "parent",
        &[
            (101, 101, 1_001_000, ThreadStatus::HAS_GIL, "parent-a"),
            (101, 111, 1_001_250, ThreadStatus::ON_CPU, "parent-b"),
            (101, 101, 1_002_000, ThreadStatus::HAS_GIL, "parent-a"),
            (101, 111, 1_002_250, ThreadStatus::ON_CPU, "parent-b"),
        ],
    );
    write_bundle_process(
        &bundle_dir,
        202,
        "child",
        &[
            (1_001_500, ThreadStatus::ON_CPU, "child"),
            (1_002_500, ThreadStatus::ON_CPU, "child"),
        ],
    );
    let bundle = finalize_bundle(&bundle_dir);

    let output_path = bundle_dir.parent().expect("bundle parent").join("iv.bin");
    assert_eq!(
        run_merge_from_bundle(
            &bundle,
            OutputFormat::Binary,
            &output_path.to_string_lossy(),
            false,
            &MergeReplayOptions::default(),
        ),
        MergeBundleOutcome::Written
    );

    let mut by_thread: std::collections::BTreeMap<(u32, u64), Vec<u64>> =
        std::collections::BTreeMap::new();
    for (pid, thread, ts) in binary_output_samples(&output_path) {
        by_thread.entry((pid, thread)).or_default().push(ts);
    }
    assert_eq!(
        by_thread,
        std::collections::BTreeMap::from([
            ((101, 101), vec![1_001_000, 1_002_000]),
            ((101, 111), vec![1_001_250, 1_002_250]),
            ((202, 202), vec![1_001_500, 1_002_500]),
        ])
    );
}

#[test]
fn merged_binary_refuses_mixed_python_versions() {
    let temp_dir = TempDir::new().expect("tempdir");
    let spool_a = temp_dir.path().join("a.bin");
    let spool_b = temp_dir.path().join("b.bin");
    write_binary_spool(&spool_a, &[(101, 101, 1_000, ThreadStatus::HAS_GIL, "a")])
        .expect("write spool a");
    write_binary_spool(&spool_b, &[(202, 202, 1_000, ThreadStatus::ON_CPU, "b")])
        .expect("write spool b");

    let mut sources = vec![
        merge_source_from_spool(&spool_a, 101, Some("a")),
        merge_source_from_spool(&spool_b, 202, Some("b")),
    ];
    sources[1].python_version = PythonVersion::from((3, 12, 0));

    let error = summarize_merged_sources(&sources, OutputFormat::Binary)
        .expect_err("mixed Python versions must be rejected for binary output");
    assert_eq!(
            error.to_string(),
            "Chronon can't merge profiles from different Python versions into a single `-f binary` output."
        );
}

fn metadata_with(pid: u32, labels: &[(&str, &str)]) -> CaptureMetadata {
    CaptureMetadata {
        profiler_version: Some("9.9.9".to_string()),
        processes: vec![ProcessCaptureInfo {
            pid,
            host: Some("host".to_string()),
            user: Some("user".to_string()),
            command_line: Some(format!("python3 rank{pid}.py")),
            name: Some("python3".to_string()),
            labels: labels
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            thread_names: Default::default(),
        }],
    }
}

#[test]
fn merge_keeps_each_process_metadata_on_remapped_pids() {
    let temp_dir = TempDir::new().expect("tempdir");
    let spool_a = temp_dir.path().join("a.bin");
    let spool_b = temp_dir.path().join("b.bin");
    write_binary_spool(&spool_a, &[(101, 101, 1_000, ThreadStatus::HAS_GIL, "a")])
        .expect("write spool a");
    write_binary_spool(&spool_b, &[(101, 101, 1_000, ThreadStatus::ON_CPU, "b")])
        .expect("write spool b");

    let mut source_a = merge_source_from_spool(&spool_a, 101, Some("a"));
    source_a.identity_group = IdentityGroup(0);
    let mut metadata_a = metadata_with(101, &[("rank", "0")]);
    metadata_a.set_thread_name(101, 101, "main-0");
    metadata_a.set_thread_name(101, 102, "worker");
    source_a.capture_metadata = Some(metadata_a);
    let mut source_b = merge_source_from_spool(&spool_b, 101, Some("b"));
    source_b.identity_group = IdentityGroup(1);
    let mut metadata_b = metadata_with(101, &[("rank", "1")]);
    metadata_b.set_thread_name(101, 101, "main-1");
    metadata_b.set_thread_name(101, 102, "worker");
    source_b.capture_metadata = Some(metadata_b);
    let sources = vec![source_a, source_b];

    let mut namespaces = MergeIdentityNamespaces::new(&sources);
    let merged = merge_capture_metadata(&sources, &mut namespaces);
    let out_a = namespaces.maybe_map_pid(IdentityGroup(0), 101).unwrap();
    let out_b = namespaces.maybe_map_pid(IdentityGroup(1), 101).unwrap();

    assert_ne!(out_a, out_b);
    let mut expected = metadata_with(101, &[("rank", "0")]);
    expected.processes[0].pid = u32::try_from(out_a.0).unwrap();
    let mut process_b = metadata_with(101, &[("rank", "1")])
        .processes
        .pop()
        .unwrap();
    process_b.pid = u32::try_from(out_b.0).unwrap();
    expected.processes.push(process_b);
    expected.set_thread_name(out_a.0, out_a.0 as u64, "main-0");
    expected.set_thread_name(out_a.0, 102, "worker");
    expected.set_thread_name(out_b.0, out_b.0 as u64, "main-1");
    expected.set_thread_name(out_b.0, 102, "worker");
    assert_eq!(merged, expected);
}

fn agreed_version(versions: &[Option<&str>]) -> Option<String> {
    super::agreed_profiler_version(versions.iter().copied())
}

#[test]
fn merged_profiler_version_kept_only_when_all_inputs_agree() {
    assert_eq!(
        agreed_version(&[Some("9.9.9"), Some("9.9.9")]).as_deref(),
        Some("9.9.9")
    );
    assert_eq!(agreed_version(&[Some("9.9.9"), Some("8.8.8")]), None);
    assert_eq!(agreed_version(&[Some("9.9.9"), None]), None);
    assert_eq!(agreed_version(&[None, None]), None);
    assert_eq!(agreed_version(&[]), None);
}

#[test]
fn merged_profiler_version_is_omitted_when_a_source_has_no_metadata() {
    let temp_dir = TempDir::new().expect("tempdir");
    let spool_a = temp_dir.path().join("with_metadata.bin");
    let spool_b = temp_dir.path().join("without_metadata.bin");
    write_binary_spool(&spool_a, &[(101, 101, 1_000, ThreadStatus::HAS_GIL, "a")])
        .expect("write spool a");
    write_binary_spool(&spool_b, &[(202, 202, 1_000, ThreadStatus::ON_CPU, "b")])
        .expect("write spool b");

    let mut source_a = merge_source_from_spool(&spool_a, 101, None);
    source_a.capture_metadata = Some(metadata_with(101, &[]));
    let source_b = merge_source_from_spool(&spool_b, 202, None);
    let sources = vec![source_a, source_b];
    let mut namespaces = MergeIdentityNamespaces::new(&sources);

    assert_eq!(
        merge_capture_metadata(&sources, &mut namespaces).profiler_version,
        None
    );
}

#[test]
fn merged_binary_output_carries_capture_metadata() {
    let temp_dir = TempDir::new().expect("tempdir");
    let spool_a = temp_dir.path().join("rank0.bin");
    let spool_b = temp_dir.path().join("rank1.bin");
    write_binary_spool_with_metadata(
        &spool_a,
        &[(101, 101, 1_000, ThreadStatus::HAS_GIL, "a")],
        Some(&metadata_with(101, &[("rank", "0")])),
    )
    .expect("write spool a");
    write_binary_spool_with_metadata(
        &spool_b,
        &[(202, 202, 1_000, ThreadStatus::ON_CPU, "b")],
        Some(&metadata_with(202, &[("rank", "1")])),
    )
    .expect("write spool b");

    let output = temp_dir.path().join("merged.bin");
    let inputs = vec![spool_a, spool_b];
    let mut sources = discover_merge_sources(
        MergeSourceInput::Paths(&inputs),
        OutputFormat::Binary,
        false,
    )
    .expect("discover sources");
    let options = MergeReplayOptions::default();
    let collector = merge_replay_core(
        &mut sources,
        OutputFormat::Binary,
        &output.to_string_lossy(),
        &options,
    )
    .expect("merge replay");
    finish_replay_output(collector, &output.to_string_lossy(), OutputFormat::Binary);

    let reader = ProfileReader::open(&output).expect("open merged binary");
    let metadata = reader.capture_metadata().expect("merged metadata present");
    let ranks: Vec<_> = metadata
        .processes
        .iter()
        .filter_map(|process| process.labels.get("rank").cloned())
        .collect();
    assert_eq!(ranks, ["0", "1"]);
}

#[test]
fn merged_durations_preserve_process_intervals() {
    use super::super::single::tests::simple_frame_list;
    use chronon_formats::collectors::{Collector, SampleRun};
    use perfetto_protos::track_event::track_event::Type;

    let dir = TempDir::new().unwrap();
    let mut inputs = Vec::new();
    for (index, interval) in [Some(2_000_000.0), Some(8_000_000.0), None]
        .into_iter()
        .enumerate()
    {
        let path = dir.path().join(format!("{index}.bin"));
        // Independent captures reuse a PID and omit the nominal interval.
        let mut collector = BinaryCollector::new(&path, (3, 14, 0), 0, None, false).unwrap();
        let mut metadata = metadata_with(101, &[]);
        if let Some(interval) = interval {
            metadata.set_sample_interval_ns(interval);
        }
        collector.set_capture_metadata(&metadata);
        let run = SampleRun {
            first_timestamp_us: 0,
            last_timestamp_us: interval.unwrap_or(1_000_000.0) as u64 / 1_000 * 3,
            count: 4,
            status: ThreadStatus::HAS_GIL,
        };
        collector
            .collect_run(101, 101, run, &simple_frame_list("work"))
            .unwrap();
        Box::new(collector).finish().unwrap();
        inputs.push(path);
    }
    let merge = |inputs: &[std::path::PathBuf], format, output: &Path, stride| {
        let mut sources =
            discover_merge_sources(MergeSourceInput::Paths(inputs), format, false).unwrap();
        let options = MergeReplayOptions {
            downsample_stride: NonZeroUsize::new(stride),
            ..Default::default()
        };
        let replay =
            merge_replay_core(&mut sources, format, output.to_str().unwrap(), &options).unwrap();
        finish_replay_output(replay, output.to_str().unwrap(), format);
    };
    for stride in [1, 2] {
        let binary = dir.path().join("merged.bin");
        merge(&inputs, OutputFormat::Binary, &binary, stride);
        for (paths, stride) in [(&inputs[..], stride), (std::slice::from_ref(&binary), 1)] {
            for format in [
                OutputFormat::Speedscope,
                OutputFormat::Gecko,
                OutputFormat::Chrometrace,
            ] {
                let output = dir.path().join("output");
                merge(paths, format, &output, stride);
                let mut durations: Vec<f64> = if format == OutputFormat::Chrometrace {
                    let trace = chronon_test_support::read_chrometrace_trace(&output).unwrap();
                    let events: Vec<_> = trace
                        .packet
                        .iter()
                        .filter(|p| p.has_track_event())
                        .collect();
                    assert_eq!(
                        events.len(),
                        12,
                        "one frame and state per process, without gaps"
                    );
                    events
                        .iter()
                        .filter_map(|p| match p.track_event().type_() {
                            Type::TYPE_SLICE_END => Some(p.timestamp() as f64 / 1_000.0),
                            _ => {
                                assert_eq!(p.timestamp(), 0);
                                None
                            }
                        })
                        .collect()
                } else {
                    let value: serde_json::Value =
                        serde_json::from_slice(&std::fs::read(&output).unwrap()).unwrap();
                    if format == OutputFormat::Speedscope {
                        value["profiles"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|p| p["endValue"].as_f64().unwrap())
                            .collect()
                    } else {
                        value["threads"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|t| {
                                let samples = &t["samples"];
                                let weight = samples["weight"]
                                    .as_array()
                                    .map_or(samples["length"].as_f64().unwrap(), |weights| {
                                        weights.iter().map(|w| w.as_f64().unwrap()).sum()
                                    });
                                weight * value["meta"]["interval"].as_f64().unwrap() * 1_000.0
                            })
                            .collect()
                    }
                };
                durations.sort_by(f64::total_cmp);
                let expected = if format == OutputFormat::Chrometrace {
                    vec![4_000.0, 4_000.0, 8_000.0, 8_000.0, 32_000.0, 32_000.0]
                } else {
                    vec![4_000.0, 8_000.0, 32_000.0]
                };
                assert_eq!(durations, expected, "{format:?}, stride={stride}");
            }
        }
    }
}
