//! Replay command - convert a binary profile into different output formats.
//!
//! Reads a chronon binary profile file and replays samples through the same
//! collectors used by live profiling.

use std::rc::Rc;
use std::time::Instant;

use colored::Colorize;
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};

use chronon_formats::collectors::binary_format::{
    Error as BinaryProfileError, FrameKind, LendingIterator, ProfileReader, StatusFlags,
};
use chronon_formats::collectors::Collector;
use chronon_unwind::native::{HybridFrame, HybridStack, NativeFrame, NativeSymbol};
use chronon_unwind::python::stack::ThreadStatus;
use chronon_unwind::types::{FrameInfo, FrameList, LocationInfo};

use crate::cli::collector_factory;
use crate::cli::output::{fatal_with, symbols, warn_with, CliDiagnostic};
use crate::cli::ReplayOutputFormat;

pub fn run(
    input: String,
    format: Option<ReplayOutputFormat>,
    output: Option<String>,
    opcodes: bool,
) {
    let format = format
        .unwrap_or(ReplayOutputFormat::Flamegraph)
        .as_output_format();

    let reader = ProfileReader::open(&input)
        .unwrap_or_else(|e| fatal_with(replay_open_diagnostic(&input, e)));

    print_metadata(&input, &reader);

    let output = output.as_deref().unwrap_or(format.default_filename());

    println!(
        "\n{} Replaying {} -> {} ({})",
        symbols::BULLET.blue(),
        input.yellow().bold(),
        output.cyan().bold(),
        format.label().bright_black()
    );
    let python_version = reader.python_version().into();
    let opcode_plan = collector_factory::plan_opcode_labels(format, python_version, opcodes);
    if let Some(message) = opcode_plan.warning.as_deref() {
        warn_with(CliDiagnostic::warning(message));
    }

    let mut collector = match collector_factory::build_replay_collector(
        format,
        output,
        reader.start_timestamp(),
        reader.sample_interval(),
        opcode_plan.labels,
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

    let spinner = ProgressBar::with_draw_target(None, ProgressDrawTarget::stdout());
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
    println!(
        "{} {} written successfully! ({:.2?})",
        symbols::BULLET.green(),
        output.cyan().bold(),
        elapsed
    );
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
            let basename_start =
                file_name.rfind('/').map_or(0, |i| u16::try_from(i + 1).unwrap_or(0));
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
    let total = reader.stats().sample_count as u64;
    let pb = ProgressBar::with_draw_target(Some(total), ProgressDrawTarget::stdout());
    pb.set_style(
        ProgressStyle::with_template(
            "  {bar:40.cyan/bright.black} {percent:>3}% \u{2502} {human_pos}/{human_len} samples \u{2502} {per_sec:.dim} \u{2502} eta {eta}",
        )
        .unwrap()
        .progress_chars("\u{2588}\u{2592}\u{2591}"),
    );
    pb.enable_steady_tick(std::time::Duration::from_millis(100));

    let mut cursor = reader.samples();
    while let Some(result) = cursor.next() {
        let sample = result.map_err(|e| format!("Failed to read sample: {e}"))?;
        let frame_list = sample_to_frame_list(frame_table, sample.frames);
        // process_id == 0 means the spool was written without an explicit PID;
        // use the caller-supplied one (the subprocess replay path).
        let effective_pid = if sample.process_id == 0 {
            process_id
        } else {
            sample.process_id as i32
        };
        collector
            .collect(
                effective_pid,
                sample.thread_id,
                sample.timestamp_us,
                &frame_list,
                statusflags_to_threadstatus(sample.status),
            )
            .map_err(|e| format!("Failed to collect replay sample: {e}"))?;
        pb.inc(1);
    }

    pb.finish_and_clear();
    Ok(())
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
                    ReplayFrame::Native(frame) => HybridFrame::Native(NativeFrame {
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
                            offset: 0,
                            is_eval_frame: false,
                            should_ignore: false,
                        }),
                        is_python_runtime: false,
                    }),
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

fn print_metadata(input: &str, reader: &ProfileReader) {
    let (major, minor, micro) = reader.python_version();
    let stats = reader.stats();

    let field = |label: &str, value: &dyn std::fmt::Display| {
        println!("  {} {}", label.bright_black(), value.to_string().cyan());
    };

    println!(
        "\n{} {}",
        symbols::BULLET.cyan(),
        "Profile metadata".cyan().bold()
    );
    println!("  {} {}", "File:".bright_black(), input.yellow().bold());
    println!(
        "  {} Python {major}.{minor}.{micro}",
        "Version:".bright_black(),
    );
    field("Samples:", &stats.sample_count);
    field("Threads:", &stats.thread_count);
    field("Strings:", &stats.string_count);
    field("Frames:", &stats.frame_count);
    field(
        "Sample data:",
        &format_args!("{} bytes", stats.sample_data_size),
    );
    field("File size:", &format_args!("{} bytes", stats.file_size));
    field("Compression:", &stats.compression);
    field(
        "Sample interval:",
        &format_args!("{} \u{03bc}s", reader.sample_interval()),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use std::rc::Rc;

    use chronon_formats::collectors::{BinaryCollector, Collector};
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
        replay_with_collector_opts(&reader, &frame_table, &mut replay_collector, 0, false)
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
        replay_with_collector_opts(&reader, &frame_table, &mut replay_collector, 999, false)
            .expect("replay binary");

        assert_eq!(
            replay_collector.process_ids,
            vec![999],
            "samples with process_id=0 should receive the caller-supplied PID"
        );
    }
}
