//! Replay command - convert a binary profile into different output formats.
//!
//! Reads a chronon binary profile file and replays samples through the same
//! collectors used by live profiling.

use std::io::{self, Write};
use std::rc::Rc;
use std::time::Instant;

use colored::Colorize;
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};

use chronon_formats::collectors::binary_format::{
    Error as BinaryProfileError, FrameKind, LendingIterator, ProfileReader, ReplayRecordRef,
    StatusFlags,
};
use chronon_formats::collectors::{Collector, ReplaySampleInfo};
use chronon_unwind::native::{HybridFrame, HybridStack, NativeFrame, NativeSymbol};
use chronon_unwind::python::stack::ThreadStatus;
use chronon_unwind::types::{FrameInfo, FrameList, LocationInfo};

use crate::cli::collector_factory;
use crate::cli::output::{fatal_with, symbols, warn_with, with_buffered_stdout, CliDiagnostic};
use crate::cli::{ReplayArgs, ReplayOutputFormat};

const REPLAY_PREPARED_BATCH_LIMIT: usize = 4_096;

pub fn run(args: ReplayArgs) -> io::Result<()> {
    with_buffered_stdout(|out| run_inner(out, args))
}

fn run_inner(out: &mut impl Write, args: ReplayArgs) -> io::Result<()> {
    let ReplayArgs {
        input,
        format,
        output,
        opcodes,
        full_filenames,
    } = args;
    let format = format
        .unwrap_or(ReplayOutputFormat::Flamegraph)
        .as_output_format();

    let reader = ProfileReader::open(&input)
        .unwrap_or_else(|e| fatal_with(replay_open_diagnostic(&input, e)));

    print_metadata(out, &input, &reader)?;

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

    let start = Instant::now();
    replay_with_collector(&reader, &frame_table, collector.as_mut(), 0).unwrap_or_else(|e| {
        fatal_with(
            CliDiagnostic::error(
                "Chronon couldn't replay the profile into the requested output format.",
            )
            .cause(e)
            .fix("The profile may be truncated or incompatible with the selected output format."),
        )
    });

    let spinner = ProgressBar::with_draw_target(None, ProgressDrawTarget::stderr());
    spinner.set_style(
        ProgressStyle::with_template("  {spinner:.cyan} Writing {msg}...")
            .unwrap()
            .tick_chars("\u{28fe}\u{28fd}\u{28fb}\u{28f7}\u{28ef}\u{28df}\u{28bf}\u{287f} "),
    );
    spinner.set_message(output.to_string());
    spinner.enable_steady_tick(std::time::Duration::from_millis(80));

    collector
        .finish(output)
        .unwrap_or_else(|e| {
            fatal_with(
                CliDiagnostic::error("Chronon couldn't write the replay output.")
                    .cause(e.to_string())
                    .fix("Check the destination path and make sure Chronon can create or overwrite the file."),
            )
        });

    spinner.finish_and_clear();

    let elapsed = start.elapsed();
    writeln!(
        out,
        "{} {} written successfully! ({:.2?})",
        symbols::BULLET.green(),
        output.cyan().bold(),
        elapsed
    )
}

/// Pre-build a table of [`FrameInfo`] with interned `Rc<str>` strings.
///
/// During live profiling the frame cache naturally shares `Rc<str>` pointers
/// across samples, so the pointer-hash deduplication in collectors like
/// [`FlamegraphCollector`] works out of the box.  During replay, however,
/// each call to `FrameInfo::new` would allocate a fresh `Rc<str>`, giving
/// every sample a unique pointer — defeating the dedup and causing O(samples)
/// memory growth instead of O(unique stacks).
///
/// By building the frame table once up front and cloning from it (cheap
/// `Rc` refcount bump), all samples that reference the same frame share the
/// same `Rc<str>` pointers, and the pointer-hash dedup works correctly.
#[derive(Clone)]
pub(crate) enum ReplayFrame {
    Python(FrameInfo),
    Native(ReplayNativeFrame),
}

#[derive(Clone)]
pub(crate) struct ReplayNativeFrame {
    func_name: Rc<str>,
    file_or_module: Rc<str>,
    line: Option<u32>,
    column: Option<u32>,
}

pub(crate) fn build_frame_table(reader: &ProfileReader) -> Vec<ReplayFrame> {
    let stats = reader.stats();

    let strings: Vec<Rc<str>> = (0..stats.string_count)
        .map(|i| Rc::from(reader.get_string(i).unwrap_or("<?>")))
        .collect();

    let unknown: Rc<str> = Rc::from("<?>");

    (0..stats.frame_count)
        .map(|i| {
            let frame = reader
                .get_frame(i)
                .expect("frame index within stats.frame_count");
            let file_name = strings
                .get(frame.file_name_idx as usize)
                .cloned()
                .unwrap_or_else(|| unknown.clone());
            let func_name = strings
                .get(frame.func_name_idx as usize)
                .cloned()
                .unwrap_or_else(|| unknown.clone());
            let basename_start = file_name
                .rfind('/')
                .map_or(0, |i| u16::try_from(i + 1).unwrap_or(0));
            match frame.kind {
                FrameKind::Python => ReplayFrame::Python(FrameInfo {
                    file_name,
                    location: LocationInfo {
                        lineno: frame.position.lineno,
                        end_lineno: frame.position.end_lineno,
                        column: frame.position.column,
                        end_column: frame.position.end_column,
                    },
                    func_name,
                    opcode: frame.position.opcode,
                    is_entry: false,
                    basename_start,
                }),
                FrameKind::Native => ReplayFrame::Native(ReplayNativeFrame {
                    func_name,
                    file_or_module: file_name,
                    line: u32::try_from(frame.position.lineno).ok(),
                    column: u32::try_from(frame.position.column).ok(),
                }),
            }
        })
        .collect()
}

pub(crate) fn replay_with_collector(
    reader: &ProfileReader,
    frame_table: &[ReplayFrame],
    collector: &mut dyn Collector,
    process_id: i32,
) -> Result<(), String> {
    let pb = new_replay_progress_bar(reader.stats().sample_count as u64);
    let result =
        replay_with_collector_progress(reader, frame_table, collector, process_id, Some(&pb));
    pb.finish_and_clear();
    result
}

fn new_replay_progress_bar(total: u64) -> ProgressBar {
    let pb = ProgressBar::with_draw_target(Some(total), ProgressDrawTarget::stderr());
    pb.set_style(
        ProgressStyle::with_template(
            "  {bar:40.cyan/bright.black} {percent:>3}% \u{2502} {human_pos}/{human_len} samples \u{2502} {per_sec:.dim} \u{2502} eta {eta}",
        )
        .unwrap()
        .progress_chars("\u{2588}\u{2592}\u{2591}"),
    );
    pb.enable_steady_tick(std::time::Duration::from_millis(100));
    pb
}

#[cfg(test)]
fn replay_with_collector_hidden(
    reader: &ProfileReader,
    frame_table: &[ReplayFrame],
    collector: &mut dyn Collector,
    process_id: i32,
) -> Result<(), String> {
    replay_with_collector_progress(reader, frame_table, collector, process_id, None)
}

fn replay_with_collector_progress(
    reader: &ProfileReader,
    frame_table: &[ReplayFrame],
    collector: &mut dyn Collector,
    process_id: i32,
    pb: Option<&ProgressBar>,
) -> Result<(), String> {
    replay_with_collector_progress_bounded(
        reader,
        frame_table,
        collector,
        process_id,
        pb,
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
    while let Some(result) = cursor.next() {
        let record = result.map_err(|e| format!("Failed to read sample: {e}"))?;
        match record {
            ReplayRecordRef::Sample(sample) => {
                prepared.clear();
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
                    prepared.push(ReplaySampleInfo {
                        timestamp_us: sample.timestamp_us,
                        status,
                    });
                    let frame_list = sample_to_frame_list(frame_table, sample.frames);
                    flush_prepared_samples(
                        collector,
                        effective_pid,
                        sample.thread_id,
                        &frame_list,
                        &mut prepared,
                    )?;
                }
                if let Some(pb) = pb {
                    pb.inc(1);
                }
            }
            ReplayRecordRef::Repeat(run) => {
                prepared.clear();
                let effective_pid = replay_effective_pid(run.process_id, process_id);
                let mut frame_list = None;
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
                        prepared.push(ReplaySampleInfo {
                            timestamp_us: entry.timestamp_us,
                            status,
                        });
                        if frame_list.is_none() {
                            frame_list = Some(sample_to_frame_list(frame_table, run.frames));
                        }
                        if prepared.len() >= prepared_batch_limit {
                            flush_prepared_samples(
                                collector,
                                effective_pid,
                                run.thread_id,
                                frame_list.as_ref().expect("frame list initialized"),
                                &mut prepared,
                            )?;
                        }
                    }
                }
                if let Some(frame_list) = frame_list.as_ref() {
                    flush_prepared_samples(
                        collector,
                        effective_pid,
                        run.thread_id,
                        frame_list,
                        &mut prepared,
                    )?;
                }
                if let Some(pb) = pb {
                    pb.inc(run.entries.len() as u64);
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
fn replay_with_collector_hidden_bounded(
    reader: &ProfileReader,
    frame_table: &[ReplayFrame],
    collector: &mut dyn Collector,
    process_id: i32,
    prepared_batch_limit: usize,
) -> Result<(), String> {
    replay_with_collector_progress_bounded(
        reader,
        frame_table,
        collector,
        process_id,
        None,
        prepared_batch_limit,
    )
}

#[inline]
fn replay_effective_pid(sample_process_id: u32, fallback_process_id: i32) -> i32 {
    if sample_process_id == 0 {
        fallback_process_id
    } else {
        sample_process_id as i32
    }
}

fn sample_to_frame_list(frame_table: &[ReplayFrame], frame_indices: &[u32]) -> FrameList {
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
                        let basename_start =
                            chronon_unwind::native::basename_start(&frame.file_or_module);
                        HybridFrame::Native(NativeFrame {
                            pc: 0,
                            sp: 0,
                            symbol: Some(NativeSymbol {
                                name: frame.func_name,
                                // The binary format merges file and module into a single
                                // field, so we use it for both. The original distinction
                                // is not preserved.
                                module: frame.file_or_module.clone(),
                                file: Some(frame.file_or_module),
                                line: frame.line,
                                column: frame.column,
                                function_start_line: None,
                                function_start_column: None,
                                module_basename_start: basename_start,
                                file_basename_start: basename_start,
                                offset: 0,
                                is_eval_frame: false,
                                should_ignore: false,
                            }),
                            is_python_runtime: false,
                        })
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

fn replay_open_diagnostic(input: &str, err: BinaryProfileError) -> CliDiagnostic {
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

fn statusflags_to_threadstatus(flags: StatusFlags) -> ThreadStatus {
    ThreadStatus::from_bits_truncate(flags.bits() as u32)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use std::rc::Rc;

    use chronon_formats::collectors::{BinaryCollector, Collector, GeckoCollector, GeckoOptions};
    use chronon_unwind::native::{NativeFrame, NativeSymbol};
    use chronon_unwind::types::FrameRef;
    use tempfile::NamedTempFile;

    #[derive(Default)]
    struct RecordingCollector {
        process_ids: Vec<i32>,
    }

    impl Collector for RecordingCollector {
        fn collect(
            &mut self,
            process_id: i32,
            _thread_id: u64,
            _timestamp_us: u64,
            _frame_list: &FrameList,
            _status: ThreadStatus,
        ) -> io::Result<()> {
            self.process_ids.push(process_id);
            Ok(())
        }

        fn snapshot(&mut self, _output: &str) -> io::Result<()> {
            Ok(())
        }

        fn finish(self: Box<Self>, _output: &str) -> io::Result<()> {
            Ok(())
        }

        fn sample_count(&self) -> u64 {
            self.process_ids.len() as u64
        }
    }

    #[derive(Default)]
    struct ReplayAwareCollector {
        prepare_calls: Vec<(u64, ThreadStatus)>,
        batch_sizes: Vec<usize>,
        collected_timestamps: Vec<u64>,
        skip_idle: bool,
    }

    impl Collector for ReplayAwareCollector {
        fn collect(
            &mut self,
            _process_id: i32,
            _thread_id: u64,
            _timestamp_us: u64,
            _frame_list: &FrameList,
            _status: ThreadStatus,
        ) -> io::Result<()> {
            Ok(())
        }

        fn snapshot(&mut self, _output: &str) -> io::Result<()> {
            Ok(())
        }

        fn finish(self: Box<Self>, _output: &str) -> io::Result<()> {
            Ok(())
        }

        fn replay_prepare_sample(
            &mut self,
            _process_id: i32,
            _thread_id: u64,
            timestamp_us: u64,
            status: ThreadStatus,
        ) -> io::Result<bool> {
            self.prepare_calls.push((timestamp_us, status));
            Ok(!self.skip_idle
                || status.contains(ThreadStatus::HAS_GIL)
                || status.contains(ThreadStatus::ON_CPU))
        }

        fn replay_collect_prepared(
            &mut self,
            _process_id: i32,
            _thread_id: u64,
            _frame_list: &FrameList,
            samples: &[ReplaySampleInfo],
        ) -> io::Result<()> {
            self.batch_sizes.push(samples.len());
            self.collected_timestamps
                .extend(samples.iter().map(|sample| sample.timestamp_us));
            Ok(())
        }

        fn sample_count(&self) -> u64 {
            self.collected_timestamps.len() as u64
        }
    }

    fn simple_frame_list(func: &str) -> FrameList {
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
            symbol: Some(NativeSymbol {
                name: Rc::from("native_func"),
                module: Rc::from("libnative.so"),
                file: Some(Rc::from("/src/native.c")),
                line: Some(77),
                column: Some(3),
                function_start_line: None,
                function_start_column: None,
                module_basename_start: 0,
                file_basename_start: 5,
                offset: 0,
                is_eval_frame: false,
                should_ignore: false,
            }),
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
    fn replay_uses_recorded_process_identity_from_binary_samples() {
        let temp = NamedTempFile::new().expect("temp file");
        let output = temp.path().to_string_lossy().into_owned();

        let mut collector = BinaryCollector::new(&output, (3, 14, 0), 1_000_000, 1_000, false)
            .expect("binary collector");
        let frame_list = FrameList::owned(vec![FrameInfo::new(
            "test.py",
            LocationInfo {
                lineno: 12,
                end_lineno: 12,
                column: 0,
                end_column: 0,
            },
            "python_func",
            None,
            false,
        )]);

        collector
            .collect(4242, 7, 1_001_000, &frame_list, ThreadStatus::HAS_GIL)
            .expect("collect first sample");
        collector
            .collect(4343, 8, 1_002_000, &frame_list, ThreadStatus::ON_CPU)
            .expect("collect second sample");
        Box::new(collector).finish(&output).expect("finish binary");

        let reader = ProfileReader::open(&output).expect("open binary");
        let frame_table = build_frame_table(&reader);
        let mut replay_collector = RecordingCollector::default();
        replay_with_collector_hidden(&reader, &frame_table, &mut replay_collector, 0)
            .expect("replay binary");

        assert_eq!(replay_collector.process_ids, vec![4242, 4343]);
    }

    #[test]
    fn replay_injects_caller_pid_when_sample_has_zero_process_id() {
        let temp = NamedTempFile::new().expect("temp file");
        let output = temp.path().to_string_lossy().into_owned();

        // Write samples with process_id=0 (the single-process default).
        let mut collector = BinaryCollector::new(&output, (3, 14, 0), 1_000_000, 1_000, false)
            .expect("binary collector");
        let frame_list = FrameList::owned(vec![FrameInfo::new(
            "test.py",
            LocationInfo {
                lineno: 1,
                end_lineno: 1,
                column: 0,
                end_column: 0,
            },
            "func",
            None,
            false,
        )]);
        // process_id 0 in the Collector trait maps to process_id 0 in the binary spool.
        collector
            .collect(0, 7, 1_001_000, &frame_list, ThreadStatus::HAS_GIL)
            .expect("collect");
        Box::new(collector).finish(&output).expect("finish binary");

        let reader = ProfileReader::open(&output).expect("open binary");
        let frame_table = build_frame_table(&reader);
        let mut replay_collector = RecordingCollector::default();

        // Replay with a non-zero caller PID — the fallback path used during
        // subprocess spool replay.
        replay_with_collector_hidden(&reader, &frame_table, &mut replay_collector, 999)
            .expect("replay binary");

        assert_eq!(
            replay_collector.process_ids,
            vec![999],
            "samples with process_id=0 should receive the caller-supplied PID"
        );
    }

    #[test]
    fn replay_batches_repeat_runs_once_per_shared_stack() {
        let temp = NamedTempFile::new().expect("temp file");
        let output = temp.path().to_string_lossy().into_owned();

        let mut collector = BinaryCollector::new(&output, (3, 14, 0), 1_000_000, 1_000, false)
            .expect("binary collector");
        let frame_list = simple_frame_list("func");

        collector
            .collect(0, 7, 1_001_000, &frame_list, ThreadStatus::HAS_GIL)
            .expect("collect first sample");
        collector
            .collect(0, 7, 1_002_000, &frame_list, ThreadStatus::HAS_GIL)
            .expect("collect repeated sample 1");
        collector
            .collect(0, 7, 1_003_000, &frame_list, ThreadStatus::ON_CPU)
            .expect("collect repeated sample 2");
        collector
            .collect(0, 7, 1_004_000, &frame_list, ThreadStatus::HAS_EXCEPTION)
            .expect("collect repeated sample 3");
        Box::new(collector).finish(&output).expect("finish binary");

        let reader = ProfileReader::open(&output).expect("open binary");
        let frame_table = build_frame_table(&reader);
        let mut replay_collector = ReplayAwareCollector::default();

        replay_with_collector_hidden(&reader, &frame_table, &mut replay_collector, 0)
            .expect("replay binary");

        assert_eq!(replay_collector.prepare_calls.len(), 4);
        assert_eq!(replay_collector.batch_sizes, vec![1, 3]);
        assert_eq!(
            replay_collector.collected_timestamps,
            vec![1_001_000, 1_002_000, 1_003_000, 1_004_000]
        );
    }

    #[test]
    fn replay_can_skip_idle_samples_before_batch_collection() {
        let temp = NamedTempFile::new().expect("temp file");
        let output = temp.path().to_string_lossy().into_owned();

        let mut collector = BinaryCollector::new(&output, (3, 14, 0), 1_000_000, 1_000, false)
            .expect("binary collector");
        let frame_list = simple_frame_list("func");

        collector
            .collect(0, 7, 1_001_000, &frame_list, ThreadStatus::empty())
            .expect("collect first sample");
        collector
            .collect(0, 7, 1_002_000, &frame_list, ThreadStatus::empty())
            .expect("collect repeated idle sample");
        collector
            .collect(0, 7, 1_003_000, &frame_list, ThreadStatus::HAS_GIL)
            .expect("collect repeated active sample");
        Box::new(collector).finish(&output).expect("finish binary");

        let reader = ProfileReader::open(&output).expect("open binary");
        let frame_table = build_frame_table(&reader);
        let mut replay_collector = ReplayAwareCollector {
            skip_idle: true,
            ..Default::default()
        };

        replay_with_collector_hidden(&reader, &frame_table, &mut replay_collector, 0)
            .expect("replay binary");

        assert_eq!(replay_collector.prepare_calls.len(), 3);
        assert_eq!(replay_collector.batch_sizes, vec![1]);
        assert_eq!(replay_collector.collected_timestamps, vec![1_003_000]);
    }

    #[test]
    fn replay_chunks_large_repeat_runs_to_bound_memory() {
        let temp = NamedTempFile::new().expect("temp file");
        let output = temp.path().to_string_lossy().into_owned();

        let mut collector = BinaryCollector::new(&output, (3, 14, 0), 1_000_000, 1_000, false)
            .expect("binary collector");
        let frame_list = simple_frame_list("func");

        for i in 0..8 {
            collector
                .collect(
                    0,
                    7,
                    1_001_000 + i * 1_000,
                    &frame_list,
                    ThreadStatus::HAS_GIL,
                )
                .expect("collect repeated sample");
        }
        Box::new(collector).finish(&output).expect("finish binary");

        let reader = ProfileReader::open(&output).expect("open binary");
        let frame_table = build_frame_table(&reader);
        let mut replay_collector = ReplayAwareCollector::default();

        replay_with_collector_hidden_bounded(&reader, &frame_table, &mut replay_collector, 0, 3)
            .expect("replay binary");

        assert_eq!(replay_collector.batch_sizes, vec![1, 3, 3, 1]);
        assert!(
            replay_collector.batch_sizes.iter().all(|&size| size <= 3),
            "repeat-run replay should flush bounded chunks instead of buffering the full run"
        );
        assert_eq!(
            replay_collector.collected_timestamps,
            vec![
                1_001_000, 1_002_000, 1_003_000, 1_004_000, 1_005_000, 1_006_000, 1_007_000,
                1_008_000
            ]
        );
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
