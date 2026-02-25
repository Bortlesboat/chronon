//! Replay command - convert a binary profile into different output formats.
//!
//! Reads a chronon binary profile file and replays samples through the same
//! collectors used by live profiling.

use std::time::Instant;

use colored::Colorize;

use chronon_formats::collectors::binary_format::{LendingIterator, ProfileReader, StatusFlags};
use chronon_formats::collectors::Collector;
use chronon_unwind::python::stack::ThreadStatus;
use chronon_unwind::types::{FrameInfo, FrameList, LocationInfo};

use crate::cli::collector_factory;
use crate::cli::output::{fatal, fatal_error, symbols};
use crate::cli::ReplayOutputFormat;

pub fn run(input: String, format: Option<ReplayOutputFormat>, output: Option<String>) {
    let format = format
        .unwrap_or(ReplayOutputFormat::Flamegraph)
        .as_output_format();

    let reader = ProfileReader::open(&input)
        .unwrap_or_else(|e| fatal_error("Failed to open binary profile", e));

    print_metadata(&input, &reader);

    let output = output.as_deref().unwrap_or(format.default_filename());

    println!(
        "\n{} Replaying {} -> {} ({})",
        symbols::BULLET.blue(),
        input.yellow().bold(),
        output.cyan().bold(),
        format.label().bright_black()
    );

    let mut collector = match collector_factory::build_replay_collector(
        format,
        output,
        reader.start_timestamp(),
        reader.sample_interval(),
    ) {
        Ok(collector) => collector,
        Err(err) => fatal(err),
    };

    let start = Instant::now();
    replay_with_collector(&reader, collector.as_mut())
        .unwrap_or_else(|e| fatal(format!("Replay failed: {e}")));

    collector
        .finish(output)
        .unwrap_or_else(|e| fatal_error("Failed to write replay output", e));

    let elapsed = start.elapsed();
    println!(
        "{} {} written successfully! ({:.2?})",
        symbols::BULLET.green(),
        output.cyan().bold(),
        elapsed
    );
}

fn replay_with_collector(
    reader: &ProfileReader,
    collector: &mut dyn Collector,
) -> Result<(), String> {
    let mut cursor = reader.samples();
    while let Some(result) = cursor.next() {
        let sample = result.map_err(|e| format!("Failed to read sample: {e}"))?;
        let frame_list = sample_to_frame_list(reader, sample.frames);
        collector
            .collect(
                sample.thread_id,
                sample.timestamp_us,
                &frame_list,
                statusflags_to_threadstatus(sample.status),
            )
            .map_err(|e| format!("Failed to collect replay sample: {e}"))?;
    }

    Ok(())
}

fn sample_to_frame_list(reader: &ProfileReader, frame_indices: &[u32]) -> FrameList {
    let mut frames = Vec::with_capacity(frame_indices.len());

    for &frame_idx in frame_indices {
        let Some(frame) = reader.get_frame(frame_idx) else {
            frames.push(FrameInfo::synthetic("<?>"));
            continue;
        };

        let file = reader.get_string(frame.file_name_idx).unwrap_or("<?>");
        let func = reader.get_string(frame.func_name_idx).unwrap_or("<?>");

        frames.push(FrameInfo::new(
            file,
            LocationInfo {
                lineno: frame.lineno,
                end_lineno: frame.end_lineno,
                column: frame.column,
                end_column: frame.end_column,
            },
            func,
            frame.opcode,
            false,
        ));
    }

    FrameList::owned(frames)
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

    #[test]
    fn statusflags_conversion_preserves_bits() {
        let flags = StatusFlags::HAS_GIL | StatusFlags::ON_CPU | StatusFlags::HAS_EXCEPTION;
        let status = statusflags_to_threadstatus(flags);
        assert!(status.contains(ThreadStatus::HAS_GIL));
        assert!(status.contains(ThreadStatus::ON_CPU));
        assert!(status.contains(ThreadStatus::HAS_EXCEPTION));
    }
}
