//! Single-source replay: read one binary profile and stream its samples
//! through a collector.

use colored::Colorize;
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use std::io::{self, Write};

use chronon_formats::collectors::binary_format::{Error as BinaryProfileError, ProfileReader};
use chronon_formats::collectors::{Collector, FrameFilters};

use crate::cli::output::{
    fatal_with, progress_ui_enabled, symbols, warn_with, write_profile_summary, CliDiagnostic,
};
use crate::cli::{OutputFormat, ReplayOutputFormat};
use crate::profiler::collector;

use super::merge::replay_output_diagnostic;
use super::progress::new_replay_progress_bar;
#[cfg(test)]
use crate::profiler::replay::{
    IdentityReplayPolicy, ReplayDriver, ReplayError, REPLAY_PREPARED_BATCH_LIMIT,
};
use crate::profiler::replay::{SingleReplay, SingleReplayError};

pub(super) fn run_single(
    out: &mut impl Write,
    input: &str,
    format: Option<ReplayOutputFormat>,
    output: Option<String>,
    opcodes: bool,
    full_filenames: bool,
    hide_importlib: bool,
) -> io::Result<()> {
    let format = format
        .unwrap_or(ReplayOutputFormat::Flamegraph)
        .as_output_format();
    let output = output.as_deref().unwrap_or(format.default_filename());
    let replay = SingleReplay::open(input)
        .unwrap_or_else(|error| fatal_with(single_replay_diagnostic(input, error)));
    print_metadata(out, input, replay.reader())?;
    SingleReplay::validate_output(input, output)
        .unwrap_or_else(|error| fatal_with(single_replay_diagnostic(input, error)));

    writeln!(
        out,
        "\n{} Replaying {} -> {} ({})",
        symbols::BULLET.blue(),
        input.yellow().bold(),
        output.cyan().bold(),
        format.label().bright_black()
    )?;

    let options = collector::CollectorOptions {
        full_filenames,
        filters: FrameFilters {
            importlib: hide_importlib,
            ..Default::default()
        },
        ..Default::default()
    };
    let prepared = replay
        .prepare(format, output, opcodes, &options, &mut |message| {
            warn_with(CliDiagnostic::warning(message));
        })
        .unwrap_or_else(|error| fatal_with(single_replay_diagnostic(input, error)));

    let progress = new_replay_progress_bar(u64::from(replay.reader().stats().sample_count));
    let replay_result = replay.replay(prepared, &mut |count| progress.inc(count));
    progress.finish_and_clear();
    let collector =
        replay_result.unwrap_or_else(|error| fatal_with(single_replay_diagnostic(input, error)));
    finish_replay_output(collector, output, format);
    Ok(())
}

fn single_replay_diagnostic(input: &str, error: SingleReplayError) -> CliDiagnostic {
    match error {
        SingleReplayError::Open(error) => replay_open_diagnostic(input, &error),
        SingleReplayError::Output(error) => replay_output_diagnostic(&error),
        SingleReplayError::Collector(error) => {
            CliDiagnostic::error("Chronon couldn't create the requested replay output collector.")
                .cause(error.to_string())
                .fix("Check the requested format and output path, then retry.")
        }
        SingleReplayError::FrameTable(error) => {
            CliDiagnostic::error("Chronon couldn't read the profile frame table.")
                .cause(error.to_string())
                .fix("The profile may be truncated or corrupted.")
        }
        SingleReplayError::Replay(error) => CliDiagnostic::error(
            "Chronon couldn't replay the profile into the requested output format.",
        )
        .cause(error.to_string())
        .fix("The profile may be truncated or incompatible with the selected output format."),
    }
}

#[cfg(test)]
pub(super) fn replay_with_collector_hidden(
    reader: &ProfileReader,
    frame_table: &[chronon_unwind::HybridFrame],
    collector: &mut dyn Collector,
) -> Result<(), ReplayError> {
    replay_with_collector_progress(
        reader,
        frame_table,
        collector,
        None,
        REPLAY_PREPARED_BATCH_LIMIT,
    )
}

#[cfg(test)]
fn replay_with_collector_progress(
    reader: &ProfileReader,
    frame_table: &[chronon_unwind::HybridFrame],
    collector: &mut dyn Collector,
    pb: Option<&ProgressBar>,
    prepared_batch_limit: usize,
) -> Result<(), ReplayError> {
    let mut cursor = reader.replay_records()?;
    let mut policy = IdentityReplayPolicy;
    let mut advance_progress = |count| pb.expect("progress callback requires a bar").inc(count);
    let progress = pb.map(|_| &mut advance_progress);
    let mut driver = ReplayDriver::new(collector, progress, prepared_batch_limit);
    let result = driver.run(&mut cursor, frame_table, &mut policy);
    driver.flush_progress();
    result
}

fn truncated_profile_diagnostic(input: &str) -> CliDiagnostic {
    CliDiagnostic::error("The replay input is truncated or is not a Chronon binary profile.")
        .detail(format!(
            "`{input}` ended before Chronon could read a complete profile."
        ))
        .fix("Retry with a complete `.bin` or `.chronon` file produced by Chronon.")
}

pub(super) fn replay_open_diagnostic(input: &str, err: &BinaryProfileError) -> CliDiagnostic {
    match err {
        BinaryProfileError::Io(io_err) if io_err.kind() == std::io::ErrorKind::NotFound => {
            CliDiagnostic::error("Chronon couldn't open the binary profile for replay.")
                .cause(io_err.to_string())
                .fix("Check that the input path exists and points to a valid `.bin` or `.chronon` profile.")
        }
        BinaryProfileError::Io(io_err)
            if io_err.kind() == std::io::ErrorKind::UnexpectedEof =>
        {
            truncated_profile_diagnostic(input)
        }
        BinaryProfileError::UnexpectedEof => truncated_profile_diagnostic(input),
        err @ BinaryProfileError::InvalidMagic { .. } => {
            CliDiagnostic::error("The replay input is not a Chronon binary profile.")
                .cause(err.to_string())
                .fix("Retry with a `.bin` or `.chronon` file produced by Chronon.")
        }
        err @ BinaryProfileError::UnsupportedVersion { .. } => {
            CliDiagnostic::error("The replay input uses a profile format this build of Chronon cannot read.")
                .cause(err.to_string())
                .fix("Use a newer Chronon build, or replay the file with the Chronon version that created it.")
        }
        other => CliDiagnostic::error("Chronon couldn't read the binary profile for replay.")
            .cause(other.to_string())
            .fix("The file may be truncated, corrupted, or incompatible with this Chronon build."),
    }
}

fn print_metadata(out: &mut impl Write, input: &str, reader: &ProfileReader) -> io::Result<()> {
    let (major, minor, micro) = reader.python_version();
    let stats = reader.stats();

    writeln!(
        out,
        "\n{} {}",
        symbols::BULLET.cyan(),
        "Profile metadata".cyan().bold()
    )?;
    writeln!(
        out,
        "  {} {}",
        "File:".bright_black(),
        input.yellow().bold()
    )?;
    let mut field = |label: &str, value: &dyn std::fmt::Display| -> io::Result<()> {
        writeln!(
            out,
            "  {} {}",
            label.bright_black(),
            value.to_string().cyan()
        )
    };
    field("Version:", &format_args!("Python {major}.{minor}.{micro}"))?;
    field("Samples:", &stats.sample_count)?;
    field("Threads:", &stats.thread_count)?;
    field("Strings:", &stats.string_count)?;
    field("Frames:", &stats.frame_count)?;
    field(
        "Sample data:",
        &format_args!("{} bytes", stats.sample_data_size),
    )?;
    field("File size:", &format_args!("{} bytes", stats.file_size))?;
    field("Compression:", &stats.compression)?;
    let sample_interval = reader.sample_interval().map_or_else(
        || "unspecified".to_string(),
        |value| format!("{value} \u{03bc}s"),
    );
    field("Sample interval:", &sample_interval)?;

    if let Some(metadata) = reader.capture_metadata() {
        if let Some(version) = &metadata.profiler_version {
            field("Profiler:", &format_args!("chronon {version}"))?;
        }
        for process in &metadata.processes {
            field("Process:", &process.pid)?;
            if let Some(host) = &process.host {
                field("  Host:", host)?;
            }
            if let Some(user) = &process.user {
                field("  User:", user)?;
            }
            if let Some(command_line) = &process.command_line {
                field("  Command line:", command_line)?;
            }
            for (key, value) in &process.labels {
                field(&format!("  Label {key}:"), value)?;
            }
        }
    }
    Ok(())
}

pub(super) fn finish_replay_output(
    collector: Box<dyn Collector>,
    output: &str,
    format: OutputFormat,
) {
    let draw_target = if progress_ui_enabled() {
        ProgressDrawTarget::stderr()
    } else {
        ProgressDrawTarget::hidden()
    };
    let spinner = ProgressBar::with_draw_target(None, draw_target);
    if let Ok(style) = ProgressStyle::with_template("  {spinner:.cyan} Writing {msg}...") {
        spinner.set_style(
            style.tick_chars("\u{28fe}\u{28fd}\u{28fb}\u{28f7}\u{28ef}\u{28df}\u{28bf}\u{287f} "),
        );
    }
    spinner.set_message(output.to_string());
    spinner.enable_steady_tick(std::time::Duration::from_millis(80));

    collector.finish().unwrap_or_else(|error| {
        fatal_with(
            CliDiagnostic::error("Chronon couldn't write the replay output.")
                .cause(error.to_string())
                .fix("Check the destination path and make sure Chronon can create or overwrite the file."),
        )
    });
    spinner.finish_and_clear();
    write_profile_summary(output, format);
}

#[cfg(test)]
pub(super) mod tests {
    use std::io;
    use std::rc::Rc;

    use chronon_formats::collectors::binary_format::ProfileReader;
    use chronon_formats::collectors::{BinaryCollector, Collector, GeckoCollector, GeckoOptions};
    use chronon_unwind::ThreadStatus;
    use chronon_unwind::{FrameInfo, FrameList, FrameRef, LocationInfo};
    use chronon_unwind::{HybridFrame, NativeFrame, NativeSymbol, SourceLocation};
    use tempfile::{NamedTempFile, TempDir};

    use super::{replay_with_collector_hidden, run_single};
    use crate::cli::ReplayOutputFormat;
    use crate::profiler::replay::driver::materialize_frame_list;
    use crate::profiler::replay::FrameTableBuilder;

    pub(in super::super) fn simple_frame_list(func: &str) -> FrameList {
        FrameList::owned(vec![FrameInfo {
            file_name: "test.py".into(),
            location: LocationInfo {
                lineno: 1,
                end_lineno: 1,
                column: 0,
                end_column: 0,
            },
            func_name: func.into(),
            opcode: None,
            entry_frame: Default::default(),
            basename_start: 0,
        }])
    }

    pub(in super::super) fn write_binary_spool(
        path: &std::path::Path,
        samples: &[(i32, u64, u64, ThreadStatus, &str)],
    ) -> io::Result<()> {
        write_binary_spool_with_metadata(path, samples, None)
    }

    pub(in super::super) fn write_binary_spool_with_metadata(
        path: &std::path::Path,
        samples: &[(i32, u64, u64, ThreadStatus, &str)],
        metadata: Option<&chronon_formats::collectors::CaptureMetadata>,
    ) -> io::Result<()> {
        let output = path.to_string_lossy().into_owned();
        let mut collector = BinaryCollector::new(
            &output,
            (3, 14, 0),
            1_000_000,
            std::num::NonZeroU64::new(1_000),
            false,
        )?;
        if let Some(metadata) = metadata {
            collector.set_capture_metadata(metadata);
        }
        for &(process_id, thread_id, timestamp_us, status, func_name) in samples {
            let frame_list = simple_frame_list(func_name);
            collector.collect(process_id, thread_id, timestamp_us, &frame_list, status)?;
        }
        Box::new(collector).finish()
    }

    #[test]
    fn binary_replay_preserves_python_version() {
        let temp_dir = TempDir::new().expect("tempdir");
        let input = temp_dir.path().join("input.bin");
        let output = temp_dir.path().join("output.bin");
        write_binary_spool(
            &input,
            &[(7, 7, 1_001_000, ThreadStatus::HAS_GIL, "target")],
        )
        .expect("write input");

        run_single(
            &mut Vec::new(),
            &input.to_string_lossy(),
            Some(ReplayOutputFormat::Binary),
            Some(output.to_string_lossy().into_owned()),
            false,
            false,
            false,
        )
        .expect("replay binary");

        let reader = ProfileReader::open(output).expect("open replay output");
        assert_eq!(reader.python_version(), (3, 14, 0));
    }

    #[test]
    fn binary_replay_preserves_capture_metadata() {
        use chronon_formats::collectors::{CaptureMetadata, ProcessCaptureInfo};

        let temp_dir = TempDir::new().expect("tempdir");
        let input = temp_dir.path().join("input.bin");
        let output = temp_dir.path().join("output.bin");

        let metadata = CaptureMetadata {
            profiler_version: Some("9.9.9".to_string()),
            processes: vec![ProcessCaptureInfo {
                pid: 7,
                host: Some("host-a".to_string()),
                user: Some("alice".to_string()),
                command_line: Some("python3 train.py".to_string()),
                name: Some("python3".to_string()),
                labels: std::collections::BTreeMap::from([
                    ("run".to_string(), "nightly".to_string()),
                    ("rank".to_string(), "0".to_string()),
                ]),
            }],
        };
        write_binary_spool_with_metadata(
            &input,
            &[(7, 7, 1_001_000, ThreadStatus::HAS_GIL, "target")],
            Some(&metadata),
        )
        .expect("write input");

        run_single(
            &mut Vec::new(),
            &input.to_string_lossy(),
            Some(ReplayOutputFormat::Binary),
            Some(output.to_string_lossy().into_owned()),
            false,
            false,
            false,
        )
        .expect("replay binary");

        let reader = ProfileReader::open(&output).expect("open replay output");
        assert_eq!(reader.capture_metadata(), Some(&metadata));
    }

    #[test]
    fn replay_preserves_native_frames_from_binary_spool() {
        let temp = NamedTempFile::new().expect("temp file");
        let output = temp.path().to_string_lossy().into_owned();

        let mut collector = BinaryCollector::new(
            &output,
            (3, 14, 0),
            1_000_000,
            std::num::NonZeroU64::new(1_000),
            false,
        )
        .expect("binary collector");
        let python = FrameInfo {
            file_name: "test.py".into(),
            location: LocationInfo {
                lineno: 12,
                end_lineno: 12,
                column: 0,
                end_column: 0,
            },
            func_name: "python_func".into(),
            opcode: Some(42),
            entry_frame: Default::default(),
            basename_start: 0,
        };
        let native = NativeFrame {
            pc: 0x1234,
            resolution: chronon_unwind::NativeFrameResolution::Symbol(
                NativeSymbol::new(
                    "native_func",
                    SourceLocation {
                        file: Some(Rc::from("/src/native.c")),
                        line: Some(77),
                        column: Some(3),
                        ..Default::default()
                    },
                    "libnative.so",
                    0,
                )
                .into(),
            ),
            is_python_runtime: false,
            kind: Default::default(),
        };
        let frame_list = FrameList::from_hybrid(vec![
            HybridFrame::Python(python),
            HybridFrame::Native(native),
        ]);

        collector
            .collect(4242, 7, 1_001_000, &frame_list, ThreadStatus::HAS_GIL)
            .expect("collect sample");
        Box::new(collector).finish().expect("finish binary");

        let reader = ProfileReader::open(&output).expect("open binary");
        let frame_table = FrameTableBuilder::default()
            .build(&reader)
            .expect("build frame table");
        let mut samples = reader.samples().expect("open sample stream");
        let sample = samples
            .next_sample()
            .expect("sample result")
            .expect("decoded sample");
        let rebuilt = materialize_frame_list(&frame_table, sample.frames);
        let frames: Vec<_> = rebuilt.iter_all().collect();

        let [FrameRef::Python(python), FrameRef::Native(native)] = frames.as_slice() else {
            panic!("replay must preserve the Python/native stack order");
        };
        assert_eq!(
            (
                python.func_name.as_ref(),
                python.location.lineno,
                python.opcode
            ),
            ("python_func", 12, Some(42)),
        );
        let chronon_unwind::NativeFrameResolution::Symbol(symbol) = &native.resolution else {
            panic!("replayed native frame must retain its symbol");
        };
        assert_eq!(
            (
                symbol.name.as_ref(),
                symbol.file(),
                symbol.module(),
                symbol.line(),
                symbol.column()
            ),
            (
                "native_func",
                Some("/src/native.c"),
                "/src/native.c",
                Some(77),
                Some(3)
            ),
        );
        let native_only = materialize_frame_list(&frame_table, &sample.frames[..1]);
        let Some(FrameRef::Native(repeated)) = native_only.iter_all().next() else {
            panic!("the root frame must remain native");
        };
        let chronon_unwind::NativeFrameResolution::Symbol(repeated_symbol) = &repeated.resolution
        else {
            panic!("repeated native frame must retain its symbol");
        };
        assert!(Rc::ptr_eq(symbol, repeated_symbol));
    }

    #[test]
    fn gecko_replay_skip_idle_preserves_markers_and_keeps_active_samples() {
        let spool = NamedTempFile::new().expect("temp spool");
        let spool_path = spool.path().to_string_lossy().into_owned();

        let mut binary = BinaryCollector::new(
            &spool_path,
            (3, 14, 0),
            1_000_000,
            std::num::NonZeroU64::new(1_000),
            false,
        )
        .expect("binary collector");
        let frame_list = simple_frame_list("func");
        binary
            .collect(7, 7, 1_001_000, &frame_list, ThreadStatus::HAS_GIL)
            .expect("collect active sample");
        binary
            .collect(7, 7, 1_002_000, &frame_list, ThreadStatus::empty())
            .expect("collect idle sample");
        binary
            .collect(7, 7, 1_003_000, &frame_list, ThreadStatus::HAS_GIL)
            .expect("collect active sample");
        Box::new(binary).finish().expect("finish binary");

        let output = NamedTempFile::new().expect("temp output");
        let output_path = output.path().to_string_lossy().into_owned();
        let mut gecko = GeckoCollector::with_options(
            &output_path,
            1_000_000,
            std::num::NonZeroU64::new(1_000),
            GeckoOptions {
                skip_idle: true,
                ..Default::default()
            },
        )
        .expect("create gecko collector");

        let reader = ProfileReader::open(&spool_path).expect("open binary");
        let frame_table = FrameTableBuilder::default()
            .build(&reader)
            .expect("build frame table");
        replay_with_collector_hidden(&reader, &frame_table, &mut gecko).expect("replay binary");
        Box::new(gecko).finish().expect("finish gecko");

        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&output_path).expect("read output"))
                .expect("parse json");
        let thread = &json["threads"][0];
        let samples = &thread["samples"];
        assert_eq!(samples["length"].as_u64(), Some(2));
        assert_eq!(samples["timeDeltas"], serde_json::json!([1, 2]));
        assert!(samples["stack"].as_array().is_some_and(|stacks| {
            stacks.len() == 2 && stacks.iter().all(|stack| !stack.is_null())
        }));
        assert!(samples["weight"].is_null());

        let marker_names = thread["markers"]["name"].as_array().expect("marker names");
        assert!(
            !marker_names.is_empty(),
            "state transitions from skipped idle samples should still emit markers"
        );
    }
}
