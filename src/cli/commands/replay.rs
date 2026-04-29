//! Replay command - convert a binary profile into different output formats.
//!
//! Reads a chronon binary profile file and replays samples through the same
//! collectors used by live profiling.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use colored::Colorize;
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use rustc_hash::FxHashMap;

use chronon_formats::collectors::binary_format::{
    encoding::DecodedSample, Error as BinaryProfileError, FrameKind, LendingIterator,
    ProfileReader, ReplayCursor, ReplayRecordRef, StatusFlags,
};
use chronon_formats::collectors::{Collector, OpcodeLabels, ReplaySampleInfo};
use chronon_unwind::native::{HybridFrame, HybridStack, NativeFrame, NativeSymbol};
use chronon_unwind::python::stack::ThreadStatus;
use chronon_unwind::types::{FrameInfo, FrameList, LocationInfo};

use crate::cli::collector_factory;
use crate::cli::merge_bundle::{
    self, build_manifest_from_bundle, read_manifest, read_process_metadata, sanitize_manifest,
    MergeManifestProcess,
};
use crate::cli::output::{
    fatal_with, progress_ui_enabled, symbols, warn_with, with_buffered_stdout, write_status_line,
    write_summary_line, CliDiagnostic,
};
use crate::cli::{OutputFormat, ReplayArgs, ReplayOutputFormat};

const REPLAY_PREPARED_BATCH_LIMIT: usize = 4_096;
const REPLAY_PROGRESS_FLUSH_INTERVAL: u64 = 4_096;

#[derive(Default)]
pub(crate) struct MergeReplayOptions {
    pub gecko_skip_idle: bool,
    pub full_filenames: bool,
}

struct MergeSource {
    path: PathBuf,
    sample_count: u32,
    start_timestamp: u64,
    sample_interval: u64,
    frame_table: Vec<ReplayFrame>,
    cursor: ReplayCursor,
    next_record: Option<OwnedReplayRecord>,
    cached_frame_list: Option<CachedReplayFrameList>,
    process_rank: usize,
    identity_group: usize,
    process_name: Option<String>,
    pid_fallback: i32,
    opcode_labels: Option<OpcodeLabels>,
}

struct OwnedSampleRecord {
    thread_id: u64,
    process_id: u32,
    timestamp_us: u64,
    status: StatusFlags,
    frames: Arc<[u32]>,
}

struct OwnedRepeatRecord {
    thread_id: u64,
    process_id: u32,
    frames: Arc<[u32]>,
    entries: Box<[DecodedSample]>,
    next_entry: usize,
}

enum OwnedReplayRecord {
    Sample(OwnedSampleRecord),
    Repeat(OwnedRepeatRecord),
}

impl OwnedReplayRecord {
    #[inline]
    fn next_timestamp(&self) -> u64 {
        match self {
            Self::Sample(sample) => sample.timestamp_us,
            Self::Repeat(run) => run.entries[run.next_entry].timestamp_us,
        }
    }
}

struct CachedReplayFrameList {
    frames: Arc<[u32]>,
    data: CachedReplayFrameData,
}

enum CachedReplayFrameData {
    Python(Rc<Vec<FrameInfo>>),
    Hybrid(HybridStack),
}

impl CachedReplayFrameList {
    fn to_frame_list(&self) -> FrameList {
        match &self.data {
            CachedReplayFrameData::Python(frames) => FrameList::from_cache(frames.clone()),
            CachedReplayFrameData::Hybrid(stack) => FrameList::from_hybrid(stack.clone()),
        }
    }
}

#[derive(Debug)]
struct MergeReplaySummary {
    total_samples: u64,
    start_timestamp: u64,
    sample_interval: u64,
}

struct MergeIdentityNamespaces {
    enabled: bool,
    next_synthetic_pid: i32,
    mapped_pids: FxHashMap<(usize, i32), i32>,
}

impl MergeIdentityNamespaces {
    fn new(sources: &[MergeSource]) -> Self {
        let mut groups = FxHashMap::<usize, ()>::default();
        for source in sources {
            groups.insert(source.identity_group, ());
        }
        Self {
            enabled: groups.len() > 1,
            next_synthetic_pid: i32::MAX,
            mapped_pids: FxHashMap::default(),
        }
    }

    fn maybe_map_pid(&mut self, group: usize, raw_pid: i32) -> Result<i32, &'static str> {
        if !self.enabled {
            return Ok(raw_pid);
        }

        if let Some(pid) = self.mapped_pids.get(&(group, raw_pid)) {
            return Ok(*pid);
        }

        let synthetic_pid = self.next_synthetic_pid;
        self.next_synthetic_pid = self
            .next_synthetic_pid
            .checked_sub(1)
            .ok_or("ran out of synthetic process ids for merged replay")?;
        self.mapped_pids.insert((group, raw_pid), synthetic_pid);
        Ok(synthetic_pid)
    }
}

pub fn run(args: ReplayArgs) -> io::Result<()> {
    with_buffered_stdout(|out| run_inner(out, args))
}

fn run_inner(out: &mut impl Write, args: ReplayArgs) -> io::Result<()> {
    let ReplayArgs {
        inputs,
        format,
        output,
        opcodes,
        merge,
        full_filenames,
    } = args;
    if merge {
        run_merged_cli(inputs, format, output, opcodes, full_filenames);
        Ok(())
    } else {
        let [input] = inputs.as_slice() else {
            fatal_with(
                CliDiagnostic::error("`chronon replay` expects exactly one input unless `--merge` is set.")
                    .fix("Pass a single `.bin` or `.chronon` file, or add `--merge` to replay multiple files/directories."),
            );
        };
        run_single(out, input, format, output, opcodes, full_filenames)
    }
}

fn run_single(
    out: &mut impl Write,
    input: &str,
    format: Option<ReplayOutputFormat>,
    output: Option<String>,
    opcodes: bool,
    full_filenames: bool,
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

    finish_replay_output(collector, output, start);
    Ok(())
}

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
pub(crate) fn build_frame_table(reader: &ProfileReader) -> Vec<ReplayFrame> {
    let mut strings = FxHashMap::default();
    build_frame_table_with_interner(reader, &mut strings)
}

fn build_frame_table_with_interner(
    reader: &ProfileReader,
    interner: &mut FxHashMap<String, Rc<str>>,
) -> Vec<ReplayFrame> {
    let stats = reader.stats();

    let strings: Vec<Rc<str>> = (0..stats.string_count)
        .map(|i| intern_shared_string(interner, reader.get_string(i).unwrap_or("<?>")))
        .collect();

    let unknown = intern_shared_string(interner, "<?>");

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

fn intern_shared_string(interner: &mut FxHashMap<String, Rc<str>>, value: &str) -> Rc<str> {
    if let Some(existing) = interner.get(value) {
        return existing.clone();
    }

    let shared: Rc<str> = Rc::from(value);
    interner.insert(value.to_string(), shared.clone());
    shared
}

pub(crate) fn replay_with_collector(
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
fn replay_with_collector_hidden(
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

struct ReplayProgress<'a> {
    pb: Option<&'a ProgressBar>,
    pending: u64,
}

impl<'a> ReplayProgress<'a> {
    fn new(pb: Option<&'a ProgressBar>) -> Self {
        Self { pb, pending: 0 }
    }

    fn inc(&mut self, count: u64) {
        self.pending = self.pending.saturating_add(count);
        if self.pending >= REPLAY_PROGRESS_FLUSH_INTERVAL {
            self.flush();
        }
    }

    fn flush(&mut self) {
        if self.pending == 0 {
            return;
        }
        if let Some(pb) = self.pb {
            pb.inc(self.pending);
        }
        self.pending = 0;
    }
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
                progress.inc(1);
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
                progress.inc(run.entries.len() as u64);
            }
        }
    }
    progress.flush();
    Ok(())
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
                    ReplayFrame::Native(frame) => replay_native_frame_to_hybrid(frame),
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

fn finish_replay_output(collector: Box<dyn Collector>, output: &str, start: Instant) {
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

    let elapsed = start.elapsed();
    write_summary_line(format_args!(
        "{} {} written successfully! ({:.2?})",
        symbols::BULLET.green(),
        output.cyan().bold(),
        elapsed
    ));
}

fn run_merged_cli(
    inputs: Vec<String>,
    format: Option<ReplayOutputFormat>,
    output: Option<String>,
    opcodes: bool,
    full_filenames: bool,
) {
    let format = format.expect("clap enforces --merge requires --format");
    let format = if format.supports_merge() {
        format.as_output_format()
    } else {
        fatal_with(
            CliDiagnostic::error("This replay format does not support `--merge`.")
                .detail(format!(
                    "`{}` merged replay currently supports only `gecko`, `speedscope`, and `chrometrace`.",
                    format.as_output_format().cli_name()
                ))
                .fix("Pick `-f gecko`, `-f speedscope`, or `-f chrometrace`."),
        )
    };

    let output = output.unwrap_or_else(|| format.default_filename().to_string());
    let sources =
        discover_merge_sources(&inputs, format, opcodes).unwrap_or_else(|err| fatal_with(err));
    let options = MergeReplayOptions {
        gecko_skip_idle: false,
        full_filenames,
    };

    run_merged_sources(sources, format, &output, &options, "merged replay");
}

pub(crate) fn run_merge_from_bundle_dir(
    bundle_dir: &Path,
    format: OutputFormat,
    output: &str,
    opcodes: bool,
    options: &MergeReplayOptions,
) {
    let input = bundle_dir.to_string_lossy().into_owned();
    let sources =
        discover_merge_sources(&[input], format, opcodes).unwrap_or_else(|err| fatal_with(err));
    run_merged_sources(sources, format, output, options, "merged subprocess replay");
}

fn load_or_build_manifest(bundle_dir: &Path) -> Result<merge_bundle::MergeManifest, CliDiagnostic> {
    match read_manifest(bundle_dir).map_err(|err| {
        CliDiagnostic::error("Chronon couldn't read a merge bundle manifest.")
            .cause(err.to_string())
            .fix("Check the bundle directory and retry.")
    })? {
        Some(manifest) => Ok(sanitize_manifest(manifest)),
        None => build_manifest_from_bundle(bundle_dir, None).map_err(|err| {
            CliDiagnostic::error("Chronon couldn't assemble merge bundle metadata.")
                .cause(err.to_string())
                .fix("Check the bundle directory contents and retry.")
        }),
    }
}

fn run_merged_sources(
    mut sources: Vec<MergeSource>,
    format: OutputFormat,
    output: &str,
    options: &MergeReplayOptions,
    label: &str,
) {
    if sources.is_empty() {
        fatal_with(
            CliDiagnostic::error("Chronon couldn't find any replayable binary inputs to merge.")
                .fix("Pass one or more `.bin`/`.chronon` files, or a directory containing Chronon binary spools."),
        );
    }

    let replay_summary = summarize_merged_sources(&sources).unwrap_or_else(|err| fatal_with(err));

    write_status_line(format_args!(
        "\n{} Replaying {} input(s) -> {} ({})",
        symbols::BULLET.blue(),
        sources.len().to_string().yellow().bold(),
        output.cyan().bold(),
        format.label().bright_black()
    ));
    write_status_line(format_args!(
        "  {} {}",
        "Mode:".bright_black(),
        label.cyan()
    ));
    for source in &sources {
        write_status_line(format_args!(
            "  {} {} ({} samples{})",
            symbols::BULLET.magenta(),
            source.path.display().to_string().yellow().bold(),
            source.sample_count.to_string().cyan(),
            source
                .process_name
                .as_deref()
                .map(|name| format!(", {}", name.bright_black()))
                .unwrap_or_default(),
        ));
    }

    let mut collector = match collector_factory::build_replay_collector_with_options(
        format,
        output,
        replay_summary.start_timestamp,
        replay_summary.sample_interval,
        sources
            .first()
            .and_then(|source| source.opcode_labels.clone()),
        &collector_factory::ReplayOptions {
            filter_python_runtime: false,
            gecko_skip_idle: options.gecko_skip_idle,
            full_filenames: options.full_filenames,
        },
    ) {
        Ok(collector) => collector,
        Err(err) => fatal_with(
            CliDiagnostic::error("Chronon couldn't create the requested replay output collector.")
                .cause(err)
                .fix("Check the requested format and output path, then retry."),
        ),
    };

    let mut identity_namespaces = MergeIdentityNamespaces::new(&sources);
    let mut seen_names = FxHashMap::<i32, String>::default();
    for source in &sources {
        if let Some(name) = source.process_name.as_deref() {
            let raw_pid = source.pid_fallback;
            let output_pid = identity_namespaces
                .maybe_map_pid(source.identity_group, raw_pid)
                .unwrap_or_else(|err| {
                    fatal_with(
                        CliDiagnostic::error(
                            "Chronon couldn't assign merged replay process ids safely.",
                        )
                        .cause(err)
                        .fix("Reduce the number of merged sessions and retry."),
                    )
                });
            seen_names
                .entry(output_pid)
                .or_insert_with(|| name.to_string());
        }
    }
    for (pid, name) in seen_names {
        collector.set_process_name(pid, &name);
    }

    let start = Instant::now();
    replay_merged_sources(
        &mut sources,
        collector.as_mut(),
        replay_summary.total_samples,
        &mut identity_namespaces,
        matches!(format, OutputFormat::Gecko),
    )
    .unwrap_or_else(
        |err| {
            fatal_with(
                CliDiagnostic::error(
                    "Chronon couldn't replay the merged profile into the requested output format.",
                )
                .cause(err)
                .fix("The input profiles may be truncated, corrupted, or incompatible with the selected output format."),
            )
        },
    );

    finish_replay_output(collector, output, start);
}

fn replay_merged_sources(
    sources: &mut [MergeSource],
    collector: &mut dyn Collector,
    total_samples: u64,
    identity_namespaces: &mut MergeIdentityNamespaces,
    flush_between_records: bool,
) -> Result<(), String> {
    let pb = new_replay_progress_bar(total_samples);
    let mut progress = ReplayProgress::new(Some(&pb));
    let mut current_opcode_source = None::<usize>;
    let mut batch = MergeBatchState::new();
    let mut state = MergeReplayState {
        collector,
        batch: &mut batch,
        flush_between_records,
        progress: &mut progress,
        identity_namespaces,
    };

    while let Some((source_idx, competing_min_timestamp)) =
        select_next_source_with_competing(sources)
    {
        if current_opcode_source != Some(source_idx) {
            state
                .collector
                .set_opcode_labels(sources[source_idx].opcode_labels.clone());
            current_opcode_source = Some(source_idx);
        }

        replay_merged_source_burst(
            &mut sources[source_idx],
            &mut state,
            competing_min_timestamp,
        )?;
    }

    progress.flush();
    pb.finish_and_clear();
    Ok(())
}

struct MergeBatchState {
    pid: i32,
    thread: u64,
    frames: Option<Arc<[u32]>>,
    samples: Vec<ReplaySampleInfo>,
}

impl MergeBatchState {
    fn new() -> Self {
        Self {
            pid: 0,
            thread: 0,
            frames: None,
            samples: Vec::with_capacity(REPLAY_PREPARED_BATCH_LIMIT.min(8)),
        }
    }

    fn mismatch(&self, process_id: i32, thread_id: u64, frames: &Arc<[u32]>) -> bool {
        let Some(existing) = self.frames.as_ref() else {
            return false;
        };
        self.pid != process_id
            || self.thread != thread_id
            || !(Arc::ptr_eq(existing, frames) || existing.as_ref() == frames.as_ref())
    }

    fn flush(
        &mut self,
        collector: &mut dyn Collector,
        frame_table: &[ReplayFrame],
        cached_frame_list: &mut Option<CachedReplayFrameList>,
    ) -> Result<(), String> {
        if self.samples.is_empty() {
            return Ok(());
        }
        let frame_list = merged_frame_list(
            frame_table,
            cached_frame_list,
            self.frames
                .as_ref()
                .expect("batch frames initialized when samples are pending"),
        );
        collector
            .replay_collect_prepared(self.pid, self.thread, &frame_list, &self.samples)
            .map_err(|e| format!("Failed to collect merged replay sample: {e}"))?;
        self.samples.clear();
        self.frames = None;
        self.pid = 0;
        self.thread = 0;
        Ok(())
    }
}

struct MergeReplayState<'a, 'p> {
    collector: &'a mut dyn Collector,
    batch: &'a mut MergeBatchState,
    flush_between_records: bool,
    progress: &'a mut ReplayProgress<'p>,
    identity_namespaces: &'a mut MergeIdentityNamespaces,
}

fn replay_merged_source_burst(
    source: &mut MergeSource,
    state: &mut MergeReplayState<'_, '_>,
    competing_min_timestamp: Option<u64>,
) -> Result<(), String> {
    let pid_fallback = source.pid_fallback;
    let identity_group = source.identity_group;

    loop {
        let exhausted = {
            let Some(record) = source.next_record.as_mut() else {
                break;
            };
            let mut ctx = MergeDrainCtx {
                collector: &mut *state.collector,
                frame_table: &source.frame_table,
                cached_frame_list: &mut source.cached_frame_list,
                batch: &mut *state.batch,
                progress: &mut *state.progress,
                identity_namespaces: &mut *state.identity_namespaces,
            };
            drain_merged_record(
                &mut ctx,
                record,
                pid_fallback,
                identity_group,
                competing_min_timestamp,
            )?
        };

        if exhausted {
            if state.flush_between_records {
                state.batch.flush(
                    &mut *state.collector,
                    &source.frame_table,
                    &mut source.cached_frame_list,
                )?;
            }
            source.next_record = next_owned_record(&mut source.cursor)?;
            let should_continue = source.next_record.as_ref().is_some_and(|record| {
                competing_min_timestamp.is_none_or(|other| record.next_timestamp() <= other)
            });
            if should_continue {
                continue;
            }
        }

        break;
    }

    state.batch.flush(
        &mut *state.collector,
        &source.frame_table,
        &mut source.cached_frame_list,
    )
}

struct MergeDrainCtx<'a, 'p> {
    collector: &'a mut dyn Collector,
    frame_table: &'a [ReplayFrame],
    cached_frame_list: &'a mut Option<CachedReplayFrameList>,
    batch: &'a mut MergeBatchState,
    progress: &'a mut ReplayProgress<'p>,
    identity_namespaces: &'a mut MergeIdentityNamespaces,
}

fn drain_merged_record(
    ctx: &mut MergeDrainCtx<'_, '_>,
    record: &mut OwnedReplayRecord,
    pid_fallback: i32,
    identity_group: usize,
    competing_min_timestamp: Option<u64>,
) -> Result<bool, String> {
    match record {
        OwnedReplayRecord::Sample(sample) => {
            let raw_pid = replay_effective_pid(sample.process_id, pid_fallback);
            let process_id = ctx
                .identity_namespaces
                .maybe_map_pid(identity_group, raw_pid)
                .map_err(str::to_string)?;
            let thread_id = merged_effective_thread_id(raw_pid, sample.thread_id, process_id);
            prepare_merged_sample(
                ctx,
                process_id,
                thread_id,
                &sample.frames,
                sample.timestamp_us,
                sample.status,
            )?;
            ctx.progress.inc(1);
            Ok(true)
        }
        OwnedReplayRecord::Repeat(run) => {
            let raw_pid = replay_effective_pid(run.process_id, pid_fallback);
            let effective_pid = ctx
                .identity_namespaces
                .maybe_map_pid(identity_group, raw_pid)
                .map_err(str::to_string)?;
            let effective_thread =
                merged_effective_thread_id(raw_pid, run.thread_id, effective_pid);
            while let Some(entry) = run.entries.get(run.next_entry).copied() {
                if competing_min_timestamp.is_some_and(|other| entry.timestamp_us > other) {
                    return Ok(false);
                }
                prepare_merged_sample(
                    ctx,
                    effective_pid,
                    effective_thread,
                    &run.frames,
                    entry.timestamp_us,
                    entry.status,
                )?;
                run.next_entry += 1;
                ctx.progress.inc(1);
            }
            Ok(true)
        }
    }
}

fn prepare_merged_sample(
    ctx: &mut MergeDrainCtx<'_, '_>,
    process_id: i32,
    thread_id: u64,
    frames: &Arc<[u32]>,
    timestamp_us: u64,
    status_flags: StatusFlags,
) -> Result<(), String> {
    let status = statusflags_to_threadstatus(status_flags);
    let needs_frames = ctx
        .collector
        .replay_prepare_sample(process_id, thread_id, timestamp_us, status)
        .map_err(|e| format!("Failed to prepare merged replay sample: {e}"))?;

    if !needs_frames {
        return Ok(());
    }

    if ctx.batch.mismatch(process_id, thread_id, frames) {
        ctx.batch
            .flush(ctx.collector, ctx.frame_table, ctx.cached_frame_list)?;
    }

    if ctx.batch.samples.is_empty() {
        ctx.batch.pid = process_id;
        ctx.batch.thread = thread_id;
        ctx.batch.frames = Some(frames.clone());
    }

    ctx.batch.samples.push(ReplaySampleInfo {
        timestamp_us,
        status,
    });
    if ctx.batch.samples.len() >= REPLAY_PREPARED_BATCH_LIMIT {
        ctx.batch
            .flush(ctx.collector, ctx.frame_table, ctx.cached_frame_list)?;
    }

    Ok(())
}

fn merged_frame_list(
    frame_table: &[ReplayFrame],
    cached_frame_list: &mut Option<CachedReplayFrameList>,
    frames: &Arc<[u32]>,
) -> FrameList {
    if let Some(cached) = cached_frame_list.as_ref() {
        if Arc::ptr_eq(&cached.frames, frames) || cached.frames.as_ref() == frames.as_ref() {
            return cached.to_frame_list();
        }
    }

    let rebuilt = build_cached_replay_frame_list(frame_table, frames.clone());
    let frame_list = rebuilt.to_frame_list();
    *cached_frame_list = Some(rebuilt);
    frame_list
}

fn build_cached_replay_frame_list(
    frame_table: &[ReplayFrame],
    frame_indices: Arc<[u32]>,
) -> CachedReplayFrameList {
    let mut python_frames = Vec::with_capacity(frame_indices.len());
    let mut hybrid_frames: Option<Vec<HybridFrame>> = None;

    for &idx in frame_indices.iter().rev() {
        let replay_frame = frame_table
            .get(idx as usize)
            .cloned()
            .unwrap_or_else(|| ReplayFrame::Python(FrameInfo::synthetic("<?>")));
        match (&mut hybrid_frames, replay_frame) {
            (None, ReplayFrame::Python(frame)) => python_frames.push(frame),
            (None, ReplayFrame::Native(frame)) => {
                let mut frames = python_frames
                    .drain(..)
                    .map(HybridFrame::Python)
                    .collect::<Vec<_>>();
                frames.push(replay_native_frame_to_hybrid(frame));
                hybrid_frames = Some(frames);
            }
            (Some(frames), ReplayFrame::Python(frame)) => frames.push(HybridFrame::Python(frame)),
            (Some(frames), ReplayFrame::Native(frame)) => {
                frames.push(replay_native_frame_to_hybrid(frame));
            }
        }
    }

    let data = if let Some(frames) = hybrid_frames {
        CachedReplayFrameData::Hybrid(HybridStack::with_frames(frames))
    } else {
        CachedReplayFrameData::Python(Rc::new(python_frames))
    };

    CachedReplayFrameList {
        frames: frame_indices,
        data,
    }
}

fn replay_native_frame_to_hybrid(frame: ReplayNativeFrame) -> HybridFrame {
    let basename_start = chronon_unwind::native::basename_start(&frame.file_or_module);
    HybridFrame::Native(NativeFrame {
        pc: 0,
        sp: 0,
        symbol: Some(NativeSymbol {
            name: frame.func_name,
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

/// Returns `(best_source_idx, competing_min_timestamp)` in a single pass.
fn select_next_source_with_competing(sources: &[MergeSource]) -> Option<(usize, Option<u64>)> {
    #[inline]
    fn update_second_min(current: &mut Option<u64>, candidate: u64) {
        *current = Some(current.map_or(candidate, |prev| prev.min(candidate)));
    }

    let mut best: Option<(usize, usize, u64)> = None; // (idx, rank, timestamp)
    let mut second_min_ts: Option<u64> = None;

    for (idx, source) in sources.iter().enumerate() {
        let Some(record) = source.next_record.as_ref() else {
            continue;
        };
        let ts = record.next_timestamp();
        let key = (ts, source.process_rank, idx);

        match &best {
            Some((best_idx, best_rank, best_ts)) => {
                let best_key = (*best_ts, *best_rank, *best_idx);
                if key < best_key {
                    update_second_min(&mut second_min_ts, *best_ts);
                    best = Some((idx, source.process_rank, ts));
                } else {
                    update_second_min(&mut second_min_ts, ts);
                }
            }
            None => {
                best = Some((idx, source.process_rank, ts));
            }
        }
    }

    best.map(|(idx, _, _)| (idx, second_min_ts))
}

fn next_owned_record(cursor: &mut ReplayCursor) -> Result<Option<OwnedReplayRecord>, String> {
    match cursor.next() {
        Some(Ok(ReplayRecordRef::Sample(sample))) => {
            Ok(Some(OwnedReplayRecord::Sample(OwnedSampleRecord {
                thread_id: sample.thread_id,
                process_id: sample.process_id,
                timestamp_us: sample.timestamp_us,
                status: sample.status,
                frames: Arc::from(sample.frames),
            })))
        }
        Some(Ok(ReplayRecordRef::Repeat(run))) => {
            Ok(Some(OwnedReplayRecord::Repeat(OwnedRepeatRecord {
                thread_id: run.thread_id,
                process_id: run.process_id,
                frames: Arc::from(run.frames),
                entries: Box::from(run.entries),
                next_entry: 0,
            })))
        }
        Some(Err(err)) => Err(format!("Failed to read merged replay record: {err}")),
        None => Ok(None),
    }
}

fn merged_effective_thread_id(raw_pid: i32, thread_id: u64, output_pid: i32) -> u64 {
    if raw_pid > 0 && thread_id == u64::from(raw_pid as u32) && output_pid != raw_pid {
        return u64::from(output_pid as u32);
    }
    thread_id
}

fn summarize_merged_sources(sources: &[MergeSource]) -> Result<MergeReplaySummary, CliDiagnostic> {
    let mut total_samples = 0u64;
    let mut start_timestamp = u64::MAX;
    let mut distinct_intervals = Vec::<u64>::new();
    let mut interval_examples = Vec::<(PathBuf, u64)>::new();

    for source in sources {
        total_samples += u64::from(source.sample_count);
        start_timestamp = start_timestamp.min(source.start_timestamp);

        let sample_interval = source.sample_interval;
        if !distinct_intervals.contains(&sample_interval) {
            distinct_intervals.push(sample_interval);
            interval_examples.push((source.path.clone(), sample_interval));
        }
    }

    if distinct_intervals.len() > 1 {
        return Err(mixed_sample_interval_diagnostic(&interval_examples));
    }

    Ok(MergeReplaySummary {
        total_samples,
        start_timestamp: if start_timestamp == u64::MAX {
            0
        } else {
            start_timestamp
        },
        sample_interval: distinct_intervals.first().copied().unwrap_or(0),
    })
}

fn mixed_sample_interval_diagnostic(examples: &[(PathBuf, u64)]) -> CliDiagnostic {
    let preview = examples
        .iter()
        .take(4)
        .map(|(path, interval)| format!("{}: {interval} us", path.display()))
        .collect::<Vec<_>>()
        .join(", ");
    let remaining = examples.len().saturating_sub(4);
    let detail = if remaining > 0 {
        format!("{preview}, and {remaining} more")
    } else {
        preview
    };

    CliDiagnostic::error("Chronon can't merge profiles recorded with different sampling intervals.")
        .detail(format!(
            "Merged replay found incompatible intervals: {detail}"
        ))
        .fix("Replay inputs captured with the same `--rate`, or replay them separately.")
}

fn is_binary_profile_path(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|ext| ext.to_str()),
        Some("bin") | Some("chronon")
    )
}

fn discover_merge_sources(
    inputs: &[String],
    format: OutputFormat,
    opcodes: bool,
) -> Result<Vec<MergeSource>, CliDiagnostic> {
    let mut source_specs = Vec::new();
    let mut next_rank = 0usize;
    let mut next_identity_group = 0usize;

    for raw in inputs {
        let path = PathBuf::from(raw);
        let file_type = path.metadata().map(|m| m.file_type()).map_err(|_| {
            CliDiagnostic::error("Chronon couldn't find one of the requested merge inputs.")
                .detail(format!("Missing path: {}", path.display()))
                .fix("Check the input path and retry.")
        })?;

        if file_type.is_file() {
            if is_binary_profile_path(&path) {
                source_specs.push(load_source_spec(
                    path,
                    None,
                    next_rank,
                    next_identity_group,
                )?);
                next_rank += 1;
                next_identity_group += 1;
                continue;
            }
            return Err(CliDiagnostic::error(
                "Chronon expected a binary profile file for merged replay.",
            )
            .detail(format!(
                "`{}` is not a `.bin` or `.chronon` profile.",
                path.display()
            ))
            .fix("Pass `.bin`/`.chronon` files or a directory containing them."));
        }

        let bundle_dirs = find_bundle_dirs(&path).map_err(|err| {
            CliDiagnostic::error("Chronon couldn't inspect one of the merge input directories.")
                .cause(err.to_string())
                .fix("Check directory permissions and retry.")
        })?;
        if bundle_dirs.len() > 1 {
            return Err(CliDiagnostic::error(
                "Chronon found multiple unrelated merge bundles in one directory input.",
            )
            .detail(format!("Directory: {}", path.display()))
            .fix("Pass a narrower directory, or specify the exact `.bin` files to merge."));
        }

        if let Some(bundle_dir) = bundle_dirs.into_iter().next() {
            let bundle_specs = load_bundle_specs(&bundle_dir, next_rank, next_identity_group)?;
            next_rank += bundle_specs.len();
            next_identity_group += 1;
            source_specs.extend(bundle_specs);
            continue;
        }

        let loose_spools = find_binary_spools_recursive(&path).map_err(|err| {
            CliDiagnostic::error("Chronon couldn't scan one of the merge input directories.")
                .cause(err.to_string())
                .fix("Check directory permissions and retry.")
        })?;
        if loose_spools.is_empty() {
            return Err(
                CliDiagnostic::error("Chronon couldn't find any binary profiles to merge in one of the input directories.")
                    .detail(format!("Directory: {}", path.display()))
                    .fix("Pass a directory containing `.bin`/`.chronon` files, or specify them explicitly."),
            );
        }

        for spool in loose_spools {
            source_specs.push(load_source_spec(
                spool,
                None,
                next_rank,
                next_identity_group,
            )?);
            next_rank += 1;
            next_identity_group += 1;
        }
    }

    let mut shared_strings = FxHashMap::default();
    let mut sources = Vec::with_capacity(source_specs.len());
    let mut empty_spools = Vec::new();
    for spec in source_specs {
        let reader = ProfileReader::open(&spec.path)
            .map_err(|err| replay_open_diagnostic(&spec.path.display().to_string(), err))?;
        let frame_table = build_frame_table_with_interner(&reader, &mut shared_strings);
        let mut cursor = reader.replay_records();
        let next_record = next_owned_record(&mut cursor).map_err(|err| {
            CliDiagnostic::error("Chronon couldn't read one of the merged replay inputs.")
                .cause(err)
                .fix("The file may be truncated or corrupted.")
        })?;
        let python_version = reader.python_version().into();
        let opcode_plan = collector_factory::plan_opcode_labels(format, python_version, opcodes);
        if let Some(message) = opcode_plan.warning.as_deref() {
            warn_with(CliDiagnostic::warning(message));
        }
        let sample_count = reader.sample_count();
        let start_timestamp = reader.start_timestamp();
        let sample_interval = reader.sample_interval();
        drop(reader);
        let source = MergeSource {
            path: spec.path,
            sample_count,
            start_timestamp,
            sample_interval,
            frame_table,
            cursor,
            next_record,
            cached_frame_list: None,
            process_rank: spec.process_rank,
            identity_group: spec.identity_group,
            process_name: spec.display_name,
            pid_fallback: spec.pid_fallback,
            opcode_labels: opcode_plan.labels,
        };

        if source.next_record.is_some() || source.sample_count > 0 {
            sources.push(source);
        } else {
            empty_spools.push(source.path.clone());
        }
    }

    if sources.is_empty() && !empty_spools.is_empty() {
        return Err(empty_merge_spools_diagnostic(&empty_spools));
    }

    Ok(sources)
}

fn empty_merge_spools_diagnostic(paths: &[PathBuf]) -> CliDiagnostic {
    let preview = paths
        .iter()
        .take(3)
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let remaining = paths.len().saturating_sub(3);
    let preview = if remaining > 0 {
        format!("{preview}, and {remaining} more")
    } else {
        preview
    };

    CliDiagnostic::error("Chronon found merge inputs, but every binary spool was empty.")
        .detail(format!(
            "{} empty spool(s): {}",
            paths.len(),
            preview
        ))
        .fix("The original profiling run did not collect any samples. Re-run the workload, or inspect why sampling produced empty spools.")
}

struct SourceSpec {
    path: PathBuf,
    process_rank: usize,
    identity_group: usize,
    display_name: Option<String>,
    pid_fallback: i32,
}

fn bundle_spool_pid(path: &Path) -> Option<i32> {
    let name = path.file_name()?.to_str()?;
    let mut parts = name.split('.');
    if parts.next()? != "process" {
        return None;
    }
    let pid = parts.next()?.parse().ok()?;
    if !matches!(parts.next()?, "bin" | "chronon") {
        return None;
    }
    if parts.next().is_some() {
        return None;
    }
    Some(pid)
}

fn load_bundle_specs(
    bundle_dir: &Path,
    start_rank: usize,
    identity_group: usize,
) -> Result<Vec<SourceSpec>, CliDiagnostic> {
    let manifest = load_or_build_manifest(bundle_dir)?;

    manifest
        .processes
        .into_iter()
        .enumerate()
        .map(|(idx, process)| {
            load_source_spec(
                bundle_dir.join(&process.spool),
                Some(process),
                start_rank + idx,
                identity_group,
            )
        })
        .collect()
}

fn load_source_spec(
    path: PathBuf,
    process: Option<MergeManifestProcess>,
    process_rank: usize,
    identity_group: usize,
) -> Result<SourceSpec, CliDiagnostic> {
    let metadata = if let Some(process) = process {
        Some(process)
    } else {
        read_process_metadata(&path)
            .map_err(|err| {
                CliDiagnostic::error("Chronon couldn't read subprocess metadata for merged replay.")
                    .cause(err.to_string())
                    .fix("Check the spool directory and retry, or replay the `.bin` files explicitly.")
            })?
            .map(|meta| {
                let spool = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or_default()
                    .to_string();
                MergeManifestProcess::from_metadata(meta, spool)
            })
    };

    let pid_fallback = metadata.as_ref().map_or_else(
        || bundle_spool_pid(&path).unwrap_or_default(),
        |meta| meta.pid,
    );
    let display_name = metadata.and_then(|meta| meta.display_name);
    Ok(SourceSpec {
        path,
        process_rank,
        identity_group,
        display_name,
        pid_fallback,
    })
}

fn find_bundle_dirs(path: &Path) -> io::Result<Vec<PathBuf>> {
    if merge_bundle::is_bundle_dir(path) {
        return Ok(vec![path.to_path_buf()]);
    }

    let mut bundles = Vec::new();
    scan_dirs(path, &mut |dir| {
        if merge_bundle::is_bundle_dir(dir) {
            bundles.push(dir.to_path_buf());
        }
        Ok(())
    })?;
    bundles.sort();
    bundles.dedup();
    Ok(bundles)
}

fn find_binary_spools_recursive(path: &Path) -> io::Result<Vec<PathBuf>> {
    let mut spools = Vec::new();
    scan_dirs(path, &mut |dir| {
        if merge_bundle::is_bundle_dir(dir) {
            return Ok(());
        }
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_file() && is_binary_profile_path(&path) {
                spools.push(path);
            }
        }
        Ok(())
    })?;
    spools.sort();
    Ok(spools)
}

fn scan_dirs(path: &Path, f: &mut impl FnMut(&Path) -> io::Result<()>) -> io::Result<()> {
    f(path)?;
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            scan_dirs(&entry.path(), f)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use std::path::Path;
    use std::rc::Rc;

    use chronon_formats::collectors::{BinaryCollector, Collector, GeckoCollector, GeckoOptions};
    use chronon_unwind::native::{NativeFrame, NativeSymbol};
    use chronon_unwind::types::FrameRef;
    use tempfile::{NamedTempFile, TempDir};

    #[derive(Default)]
    struct MergeRecordingCollector {
        prepare_calls: Vec<(i32, u64, ThreadStatus)>,
        batches: Vec<(i32, u64, Vec<u64>)>,
    }

    impl Collector for MergeRecordingCollector {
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
            process_id: i32,
            _thread_id: u64,
            timestamp_us: u64,
            status: ThreadStatus,
        ) -> io::Result<bool> {
            self.prepare_calls.push((process_id, timestamp_us, status));
            Ok(true)
        }

        fn replay_collect_prepared(
            &mut self,
            process_id: i32,
            thread_id: u64,
            _frame_list: &FrameList,
            samples: &[ReplaySampleInfo],
        ) -> io::Result<()> {
            self.batches.push((
                process_id,
                thread_id,
                samples.iter().map(|sample| sample.timestamp_us).collect(),
            ));
            Ok(())
        }

        fn sample_count(&self) -> u64 {
            self.batches
                .iter()
                .map(|(_, _, timestamps)| timestamps.len() as u64)
                .sum()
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

    fn write_binary_spool(
        path: &Path,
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

    fn merge_source_from_spool(
        path: &Path,
        process_rank: usize,
        pid_fallback: i32,
        process_name: Option<&str>,
    ) -> MergeSource {
        let reader = ProfileReader::open(path).expect("open spool");
        let frame_table = build_frame_table(&reader);
        let sample_count = reader.sample_count();
        let start_timestamp = reader.start_timestamp();
        let sample_interval = reader.sample_interval();
        let mut cursor = reader.replay_records();
        let next_record = next_owned_record(&mut cursor)
            .expect("read record")
            .expect("record present");
        drop(reader);
        MergeSource {
            path: path.to_path_buf(),
            sample_count,
            start_timestamp,
            sample_interval,
            frame_table,
            cursor,
            next_record: Some(next_record),
            cached_frame_list: None,
            process_rank,
            identity_group: 0,
            process_name: process_name.map(ToOwned::to_owned),
            pid_fallback,
            opcode_labels: None,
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
        let spool_path = merge_bundle::spool_path_for_process(bundle_dir, pid);
        let owned_samples: Vec<_> = samples
            .iter()
            .map(|&(timestamp_us, status, func_name)| {
                (0, pid as u64, timestamp_us, status, func_name)
            })
            .collect();
        write_binary_spool(&spool_path, &owned_samples).expect("write spool");
        merge_bundle::write_process_metadata(
            &spool_path,
            &merge_bundle::ProcessMetadata {
                pid,
                display_name: Some(display_name.to_string()),
            },
        )
        .expect("write process metadata");
    }

    fn finalize_bundle(bundle_dir: &Path) {
        let manifest =
            merge_bundle::build_manifest_from_bundle(bundle_dir, None).expect("build manifest");
        merge_bundle::write_manifest(bundle_dir, &manifest).expect("write manifest");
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
    fn merged_replay_orders_samples_globally_and_splits_interleaved_repeat_runs() {
        let temp_dir = TempDir::new().expect("tempdir");
        let spool_a = temp_dir.path().join("a.bin");
        let spool_b = temp_dir.path().join("b.bin");
        write_binary_spool(
            &spool_a,
            &[
                (0, 101, 1_001_000, ThreadStatus::HAS_GIL, "parent"),
                (0, 101, 1_001_100, ThreadStatus::HAS_GIL, "parent"),
                (0, 101, 1_003_000, ThreadStatus::HAS_GIL, "parent"),
            ],
        )
        .expect("write spool a");
        write_binary_spool(
            &spool_b,
            &[(0, 202, 1_002_000, ThreadStatus::ON_CPU, "child")],
        )
        .expect("write spool b");

        let mut sources = vec![
            merge_source_from_spool(&spool_a, 0, 101, Some("parent")),
            merge_source_from_spool(&spool_b, 1, 202, Some("child")),
        ];
        let mut collector = MergeRecordingCollector::default();
        let mut identity_namespaces = MergeIdentityNamespaces::new(&sources);

        replay_merged_sources(&mut sources, &mut collector, 4, &mut identity_namespaces)
            .expect("merged replay");

        assert_eq!(
            collector
                .prepare_calls
                .iter()
                .map(|(pid, timestamp, _)| (*pid, *timestamp))
                .collect::<Vec<_>>(),
            vec![
                (101, 1_001_000),
                (101, 1_001_100),
                (202, 1_002_000),
                (101, 1_003_000),
            ]
        );
        assert_eq!(
            collector.batches,
            vec![
                (101, 101, vec![1_001_000, 1_001_100]),
                (202, 202, vec![1_002_000]),
                (101, 101, vec![1_003_000]),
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
        finalize_bundle(&bundle_dir);

        let output_path = bundle_dir
            .parent()
            .expect("bundle parent")
            .join("merged.gecko.json");
        run_merge_from_bundle_dir(
            &bundle_dir,
            OutputFormat::Gecko,
            &output_path.to_string_lossy(),
            false,
            &MergeReplayOptions::default(),
        );

        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&output_path).expect("read output"))
                .expect("parse output");
        let threads = json["threads"].as_array().expect("threads");
        let identities = threads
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

        assert!(identities.contains(&("101".to_string(), "parent (101)".to_string(), true)));
        assert!(identities.contains(&("202".to_string(), "child (202)".to_string(), true)));
    }
}
