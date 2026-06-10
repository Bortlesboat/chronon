//! Single-source replay: read one binary profile and stream its samples
//! through a collector.

use std::io::{self, Write};

use colored::Colorize;
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};

use chronon_formats::collectors::binary_format::{
    Error as BinaryProfileError, LendingIterator, ProfileReader, ReplayRecordRef,
};
use chronon_formats::collectors::{Collector, ReplaySampleInfo};
use chronon_unwind::native::{HybridFrame, HybridStack};
use chronon_unwind::types::{FrameInfo, FrameList};

use crate::cli::collector_factory;
use crate::cli::output::{
    fatal_with, progress_ui_enabled, symbols, warn_with, write_profile_summary, CliDiagnostic,
};
use crate::cli::{OutputFormat, ReplayOutputFormat};

use super::frame_table::build_frame_table;
use super::types::{
    new_replay_progress_bar, replay_effective_pid, statusflags_to_threadstatus, ReplayFrame,
    ReplayProgress, REPLAY_PREPARED_BATCH_LIMIT,
};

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

    let reader =
        ProfileReader::open(input).unwrap_or_else(|e| fatal_with(replay_open_diagnostic(input, e)));

    print_metadata(out, input, &reader)?;

    let output = output.as_deref().unwrap_or(format.default_filename());

    writeln!(
        out,
        "\n{} Replaying {} -> {} ({})",
        symbols::BULLET.blue(),
        input.yellow().bold(),
        output.cyan().bold(),
        format.label().bright_black()
    )?;
    let python_version = reader.python_version().into();
    let opcode_plan = collector_factory::plan_opcode_labels(format, python_version, opcodes);
    if let Some(message) = opcode_plan.warning.as_deref() {
        warn_with(CliDiagnostic::warning(message));
    }

    let replay_options = collector_factory::ReplayOptions {
        full_filenames,
        hide_importlib,
        ..Default::default()
    };
    let mut collector = match collector_factory::build_replay_collector_with_options(
        format,
        output,
        reader.start_timestamp(),
        reader.sample_interval(),
        opcode_plan.labels,
        &replay_options,
    ) {
        Ok(collector) => collector,
        Err(err) => fatal_with(
            CliDiagnostic::error("Chronon couldn't create the requested replay output collector.")
                .cause(err)
                .fix("Check the requested format and output path, then retry."),
        ),
    };

    let frame_table = build_frame_table(&reader);

    replay_with_collector(&reader, &frame_table, collector.as_mut(), 0).unwrap_or_else(|e| {
        fatal_with(
            CliDiagnostic::error(
                "Chronon couldn't replay the profile into the requested output format.",
            )
            .cause(e)
            .fix("The profile may be truncated or incompatible with the selected output format."),
        )
    });

    finish_replay_output(collector, output, format);
    Ok(())
}

fn replay_with_collector(
    reader: &ProfileReader,
    frame_table: &[ReplayFrame],
    collector: &mut dyn Collector,
    process_id: i32,
) -> Result<(), String> {
    let pb = new_replay_progress_bar(reader.stats().sample_count as u64);
    let result = replay_with_collector_progress_bounded(
        reader,
        frame_table,
        collector,
        process_id,
        Some(&pb),
        REPLAY_PREPARED_BATCH_LIMIT,
    );
    pb.finish_and_clear();
    result
}

#[cfg(test)]
pub(super) fn replay_with_collector_hidden(
    reader: &ProfileReader,
    frame_table: &[ReplayFrame],
    collector: &mut dyn Collector,
    process_id: i32,
) -> Result<(), String> {
    replay_with_collector_progress_bounded(
        reader,
        frame_table,
        collector,
        process_id,
        None,
        REPLAY_PREPARED_BATCH_LIMIT,
    )
}

fn flush_prepared_samples(
    collector: &mut dyn Collector,
    process_id: i32,
    thread_id: u64,
    frame_list: &FrameList,
    prepared: &mut Vec<ReplaySampleInfo>,
) -> Result<(), String> {
    if prepared.is_empty() {
        return Ok(());
    }

    collector
        .replay_collect_prepared(process_id, thread_id, frame_list, prepared)
        .map_err(|e| format!("Failed to collect replay sample: {e}"))?;
    prepared.clear();
    Ok(())
}

fn replay_with_collector_progress_bounded(
    reader: &ProfileReader,
    frame_table: &[ReplayFrame],
    collector: &mut dyn Collector,
    process_id: i32,
    pb: Option<&ProgressBar>,
    prepared_batch_limit: usize,
) -> Result<(), String> {
    let prepared_batch_limit = prepared_batch_limit.max(1);
    let mut prepared = Vec::with_capacity(prepared_batch_limit.min(8));
    let mut cursor = reader.replay_records();
    let mut progress = ReplayProgress::new(pb);
    while let Some(result) = cursor.next() {
        let record = result.map_err(|e| format!("Failed to read sample: {e}"))?;
        match record {
            ReplayRecordRef::Sample(sample) => {
                let status = statusflags_to_threadstatus(sample.status);
                let effective_pid = replay_effective_pid(sample.process_id, process_id);
                if collector
                    .replay_prepare_sample(
                        effective_pid,
                        sample.thread_id,
                        sample.timestamp_us,
                        status,
                    )
                    .map_err(|e| format!("Failed to prepare replay sample: {e}"))?
                {
                    let frame_list = sample_to_frame_list(frame_table, sample.frames);
                    let info = [ReplaySampleInfo {
                        timestamp_us: sample.timestamp_us,
                        status,
                    }];
                    collector
                        .replay_collect_prepared(
                            effective_pid,
                            sample.thread_id,
                            &frame_list,
                            &info,
                        )
                        .map_err(|e| format!("Failed to collect replay sample: {e}"))?;
                }
                progress.inc(1);
            }
            ReplayRecordRef::Repeat(run) => {
                prepared.clear();
                let effective_pid = replay_effective_pid(run.process_id, process_id);
                let mut frame_list: Option<FrameList> = None;
                for entry in run.entries {
                    let status = statusflags_to_threadstatus(entry.status);
                    if collector
                        .replay_prepare_sample(
                            effective_pid,
                            run.thread_id,
                            entry.timestamp_us,
                            status,
                        )
                        .map_err(|e| format!("Failed to prepare replay sample: {e}"))?
                    {
                        let fl = frame_list
                            .get_or_insert_with(|| sample_to_frame_list(frame_table, run.frames));
                        prepared.push(ReplaySampleInfo {
                            timestamp_us: entry.timestamp_us,
                            status,
                        });
                        if prepared.len() >= prepared_batch_limit {
                            flush_prepared_samples(
                                collector,
                                effective_pid,
                                run.thread_id,
                                fl,
                                &mut prepared,
                            )?;
                        }
                    }
                }
                if let Some(fl) = frame_list.as_ref() {
                    flush_prepared_samples(
                        collector,
                        effective_pid,
                        run.thread_id,
                        fl,
                        &mut prepared,
                    )?;
                }
                progress.inc(run.entries.len() as u64);
            }
        }
    }
    progress.flush();
    Ok(())
}

pub(super) fn sample_to_frame_list(
    frame_table: &[ReplayFrame],
    frame_indices: &[u32],
) -> FrameList {
    // The binary format stores frames in root→leaf (flamegraph) order,
    // but FrameList::owned expects leaf→root (stack) order because
    // iter_all_flamegraph_order() reverses with .iter().rev().
    let frames: Vec<HybridFrame> = frame_indices
        .iter()
        .rev()
        .map(|&idx| {
            frame_table.get(idx as usize).cloned().map_or_else(
                || HybridFrame::Python(FrameInfo::synthetic("<?>")),
                |frame| match frame {
                    ReplayFrame::Python(frame) => HybridFrame::Python(frame),
                    ReplayFrame::Native(frame) => {
                        super::merge::replay_native_frame_to_hybrid(frame)
                    }
                },
            )
        })
        .collect();
    FrameList::from_hybrid(HybridStack::with_frames(frames))
}

fn truncated_profile_diagnostic(input: &str) -> CliDiagnostic {
    CliDiagnostic::error("The replay input is truncated or is not a Chronon binary profile.")
        .detail(format!(
            "`{input}` ended before Chronon could read a complete profile."
        ))
        .fix("Retry with a complete `.bin` or `.chronon` file produced by Chronon.")
}

pub(super) fn replay_open_diagnostic(input: &str, err: BinaryProfileError) -> CliDiagnostic {
    match err {
        BinaryProfileError::Io(io_err) if io_err.kind() == std::io::ErrorKind::NotFound => {
            CliDiagnostic::error("Chronon couldn't open the binary profile for replay.")
                .cause(io_err.to_string())
                .fix("Check that the input path exists and points to a valid `.bin` or `.chronon` profile.")
        }
        BinaryProfileError::Io(ref io_err)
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
    field(
        "Sample interval:",
        &format_args!("{} \u{03bc}s", reader.sample_interval()),
    )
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
    spinner.set_style(
        ProgressStyle::with_template("  {spinner:.cyan} Writing {msg}...")
            .unwrap()
            .tick_chars("\u{28fe}\u{28fd}\u{28fb}\u{28f7}\u{28ef}\u{28df}\u{28bf}\u{287f} "),
    );
    spinner.set_message(output.to_string());
    spinner.enable_steady_tick(std::time::Duration::from_millis(80));

    collector.finish(output).unwrap_or_else(|e| {
        fatal_with(
            CliDiagnostic::error("Chronon couldn't write the replay output.")
                .cause(e.to_string())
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

    use chronon_formats::collectors::binary_format::{LendingIterator, ProfileReader, StatusFlags};
    use chronon_formats::collectors::{BinaryCollector, Collector, GeckoCollector, GeckoOptions};
    use chronon_unwind::native::{
        HybridFrame, HybridStack, NativeFrame, NativeSymbol, SourceLocation,
    };
    use chronon_unwind::python::stack::ThreadStatus;
    use chronon_unwind::types::{FrameInfo, FrameList, FrameRef, LocationInfo};
    use tempfile::NamedTempFile;

    use super::super::frame_table::build_frame_table;
    use super::{replay_with_collector_hidden, sample_to_frame_list, statusflags_to_threadstatus};

    pub(in super::super) fn simple_frame_list(func: &str) -> FrameList {
        FrameList::owned(vec![FrameInfo::new(
            "test.py",
            LocationInfo {
                lineno: 1,
                end_lineno: 1,
                column: 0,
                end_column: 0,
            },
            func,
            None,
            false,
        )])
    }

    pub(in super::super) fn write_binary_spool(
        path: &std::path::Path,
        samples: &[(i32, u64, u64, ThreadStatus, &str)],
    ) -> io::Result<()> {
        let output = path.to_string_lossy().into_owned();
        let mut collector = BinaryCollector::new(&output, (3, 14, 0), 1_000_000, 1_000, false)?;
        for &(process_id, thread_id, timestamp_us, status, func_name) in samples {
            let frame_list = simple_frame_list(func_name);
            collector.collect(process_id, thread_id, timestamp_us, &frame_list, status)?;
        }
        Box::new(collector).finish(&output)
    }

    #[test]
    fn statusflags_conversion_preserves_bits() {
        let flags = StatusFlags::HAS_GIL | StatusFlags::ON_CPU | StatusFlags::HAS_EXCEPTION;
        let status = statusflags_to_threadstatus(flags);
        assert!(status.contains(ThreadStatus::HAS_GIL));
        assert!(status.contains(ThreadStatus::ON_CPU));
        assert!(status.contains(ThreadStatus::HAS_EXCEPTION));
    }

    #[test]
    fn replay_preserves_native_frames_from_binary_spool() {
        let temp = NamedTempFile::new().expect("temp file");
        let output = temp.path().to_string_lossy().into_owned();

        let mut collector = BinaryCollector::new(&output, (3, 14, 0), 1_000_000, 1_000, false)
            .expect("binary collector");
        let python = FrameInfo::new(
            "test.py",
            LocationInfo {
                lineno: 12,
                end_lineno: 12,
                column: 0,
                end_column: 0,
            },
            "python_func",
            Some(42),
            false,
        );
        let native = NativeFrame {
            pc: 0x1234,
            sp: 0,
            symbol: Some(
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
                    false,
                    false,
                )
                .into(),
            ),
            is_python_runtime: false,
        };
        let frame_list = FrameList::from_hybrid(HybridStack::with_frames(vec![
            HybridFrame::Python(python.clone()),
            HybridFrame::Native(native),
        ]));

        collector
            .collect(4242, 7, 1_001_000, &frame_list, ThreadStatus::HAS_GIL)
            .expect("collect sample");
        Box::new(collector).finish(&output).expect("finish binary");

        let reader = ProfileReader::open(&output).expect("open binary");
        let frame_table = build_frame_table(&reader);
        let mut samples = reader.samples();
        let sample = samples
            .next()
            .expect("sample result")
            .expect("decoded sample");
        let rebuilt = sample_to_frame_list(&frame_table, sample.frames);
        let frames: Vec<_> = rebuilt.iter_all().collect();

        assert_eq!(frames.len(), 2);
        assert!(matches!(frames[0], FrameRef::Python(_)));
        assert!(matches!(frames[1], FrameRef::Native(_)));
    }

    #[test]
    fn gecko_replay_skip_idle_preserves_markers_and_keeps_active_samples() {
        let spool = NamedTempFile::new().expect("temp spool");
        let spool_path = spool.path().to_string_lossy().into_owned();

        let mut binary = BinaryCollector::new(&spool_path, (3, 14, 0), 1_000_000, 1_000, false)
            .expect("binary collector");
        let frame_list = simple_frame_list("func");
        binary
            .collect(0, 7, 1_001_000, &frame_list, ThreadStatus::HAS_GIL)
            .expect("collect active sample");
        binary
            .collect(0, 7, 1_002_000, &frame_list, ThreadStatus::empty())
            .expect("collect idle sample");
        binary
            .collect(0, 7, 1_003_000, &frame_list, ThreadStatus::HAS_GIL)
            .expect("collect active sample");
        Box::new(binary).finish(&spool_path).expect("finish binary");

        let output = NamedTempFile::new().expect("temp output");
        let output_path = output.path().to_string_lossy().into_owned();
        let mut gecko = GeckoCollector::with_options(
            &output_path,
            1_000_000,
            1_000,
            GeckoOptions {
                skip_idle: true,
                ..Default::default()
            },
        )
        .expect("create gecko collector");

        let reader = ProfileReader::open(&spool_path).expect("open binary");
        let frame_table = build_frame_table(&reader);
        replay_with_collector_hidden(&reader, &frame_table, &mut gecko, 0).expect("replay binary");
        Box::new(gecko).finish(&output_path).expect("finish gecko");

        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&output_path).expect("read output"))
                .expect("parse json");
        let thread = &json["threads"][0];
        assert_eq!(thread["samples"]["length"].as_u64(), Some(2));

        let marker_names = thread["markers"]["name"].as_array().expect("marker names");
        assert!(
            !marker_names.is_empty(),
            "state transitions from skipped idle samples should still emit markers"
        );
    }
}
